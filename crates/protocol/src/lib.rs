//! 协议 v3 实现（详细设计第一章）：长度前缀帧编解码、控制消息、文件分片。
//! 帧格式：`魔数 2B "BL" | u32 小端长度 | 1 字节类型 | payload | CRC32 4B`，
//! 长度字段计类型+payload+CRC 本身，CRC32 覆盖类型+payload，payload 上限 16 MiB。
//!
//! v3 帧层加固（v2.6.2，故障隔离硬规）：魔数+帧校验让接收端在字节流
//! 失步（BLE 切片丢失/重复/污染）时只丢损坏帧、扫描魔数重新对齐到下一
//! 帧头——一帧损坏绝不许杀死整条连接。代价是与 v2.6.1 及更早版本的帧
//! 格式不兼容（对方旧帧无魔数、解码器只会丢弃并等不到完整帧，握手以
//! 超时干净失败，与 zstd 换装时的混版口径一致）。

use serde::{Deserialize, Serialize};
use thiserror::Error;
use tokio::io::{AsyncRead, AsyncReadExt, AsyncWrite, AsyncWriteExt};

/// 单帧 payload 上限（16 MiB）。
pub const MAX_PAYLOAD: u32 = 16 * 1024 * 1024;
/// 帧头魔数（"BL"）：解码器失步时扫描它重新对齐。
pub const FRAME_MAGIC: [u8; 2] = [0x42, 0x4C];
/// 长度字段上限：类型(1) + payload(MAX) + CRC(4)。
const MAX_LEN_FIELD: usize = MAX_PAYLOAD as usize + 5;

/// CRC32（IEEE 802.3，多项式 0xEDB88320）：手写查表实现，协议层不引新依赖。
const fn crc32_table() -> [u32; 256] {
    let mut table = [0u32; 256];
    let mut i = 0;
    while i < 256 {
        let mut c = i as u32;
        let mut k = 0;
        while k < 8 {
            c = if c & 1 != 0 {
                0xEDB88320 ^ (c >> 1)
            } else {
                c >> 1
            };
            k += 1;
        }
        table[i] = c;
        i += 1;
    }
    table
}
static CRC_TABLE: [u32; 256] = crc32_table();

const fn crc32_tables4() -> [[u32; 256]; 4] {
    let base = crc32_table();
    let mut tables = [[0u32; 256]; 4];
    let mut i = 0;
    while i < 256 {
        tables[0][i] = base[i];
        let mut k = 1;
        while k < 4 {
            let prev = tables[k - 1][i];
            tables[k][i] = base[(prev & 0xFF) as usize] ^ (prev >> 8);
            k += 1;
        }
        i += 1;
    }
    tables
}
static CRC_TABLES4: [[u32; 256]; 4] = crc32_tables4();

/// 计算一段字节的 CRC32（IEEE，与 crc32 标准向量一致）。
/// 四字节切片查表：逐字节版在大文件帧上要多花数倍时间，帧层校验
/// 不能成为吞吐瓶颈（v2.6.2 速度回归实测后优化）。
pub fn crc32(data: &[u8]) -> u32 {
    let mut c: u32 = 0xFFFF_FFFF;
    let (chunks, remainder) = data.as_chunks::<4>();
    for ch in chunks {
        let x = c ^ u32::from_le_bytes(*ch);
        c = CRC_TABLES4[3][(x & 0xFF) as usize]
            ^ CRC_TABLES4[2][((x >> 8) & 0xFF) as usize]
            ^ CRC_TABLES4[1][((x >> 16) & 0xFF) as usize]
            ^ CRC_TABLES4[0][((x >> 24) & 0xFF) as usize];
    }
    for &b in remainder {
        c = CRC_TABLE[((c ^ b as u32) & 0xFF) as usize] ^ (c >> 8);
    }
    c ^ 0xFFFF_FFFF
}
/// 文件分片大小（64 KiB）。v1.0.7 由 256 KiB 降到 64 KiB：出站是
/// 单条 FIFO 队列，256 KiB 大帧会把同向的控制帧（心跳/接收确认/
/// 反向要约）堵在后面数秒到数十秒——链路一慢，心跳回帧迟到就能
/// 把健康连接判死，收发也互相拖累。小帧把最坏阻塞压到四分之一。
/// 接收端按帧自带 offset/长度处理，任意分片大小都能收，与旧版本
/// 互通不受影响（旧端 256 KiB 分片照常接收，见服务层解压上限）。
pub const CHUNK_SIZE: usize = 64 * 1024;

/// 接收端单个分片解压后的安全上限：取所有已发布版本里最大的
/// 发送分片（256 KiB），与本机发送分片大小解耦——降发送分片
/// 不许误伤旧版本对端的大分片。
pub const MAX_CHUNK_PLAINTEXT: usize = 256 * 1024;

/// 分片/图片帧的压缩算法标志（帧内 1 字节）：
/// 0=无压缩，1=旧版 zlib（v2.5.2 起不再发送，收到即判旧版并干净失败），
/// 2=zstd（v2.5.2 起）。其余取值一律按未知算法处理。
/// FileVerify 的 reason 取值：字节完整、哈希相符，但对端落盘失败。
/// 发送方据此报「保存失败」而不是冒充「校验失败」（评审 #5：收发
/// 两端共用这一处定义，不许再各写一份字面量）。
pub const VERIFY_REASON_SAVE_FAILED: &str = "save_failed";

pub const COMP_NONE: u8 = 0;
pub const COMP_ZLIB_LEGACY: u8 = 1;
pub const COMP_ZSTD: u8 = 2;

#[derive(Debug, Error)]
pub enum ProtocolError {
    #[error("帧长度超限：{0}")]
    FrameTooLarge(u32),
    #[error("IO 错误：{0}")]
    Io(#[from] std::io::Error),
    #[error("JSON 解析失败：{0}")]
    Json(#[from] serde_json::Error),
    #[error("分片帧格式错误")]
    BadChunk,
}

/// 控制类消息（JSON 承载），与详细设计 1.2 的帧类型表一一对应。
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
#[serde(tag = "t", rename_all = "snake_case")]
pub enum Control {
    Hello {
        device_id: String,
        device_name: String,
        protocol: u32,
        code: String,
        /// 本机应用版本（中继更新功能起）：对端据此判断本机版本新旧。
        /// serde default：旧版本不发此字段、读旧帧得空串，混版不破。
        #[serde(default)]
        app_version: String,
        /// 本机是否支持「经对端中继更新」（内网机请外网机代下安装包）。
        /// 能力位而非版本号推断：同版本号的不同构建（如同号换包）靠它区分。
        #[serde(default)]
        relay_update: bool,
        /// 本机是否支持中继流水线（边下边传）：要约先行、校验和随
        /// FileDone 迟到。代下方的发送侧只对自报此位的接收方启用
        /// 流水线；旧接收方不见此位，代下方自动回退串行（先下完、
        /// 要约带真校验和），混版不破。
        #[serde(default)]
        relay_update_v2: bool,
    },
    HelloAck {
        device_id: String,
        device_name: String,
        accepted: bool,
        reason: Option<String>,
        /// 同 Hello：回执方的应用版本与中继更新能力位。
        #[serde(default)]
        app_version: String,
        #[serde(default)]
        relay_update: bool,
        #[serde(default)]
        relay_update_v2: bool,
    },
    ChatText {
        msg_id: String,
        text: String,
        reply_to: Option<String>,
        ts: i64,
    },
    Delivered {
        msg_id: String,
    },
    Typing {
        typing: bool,
    },
    FileOffer {
        transfer_id: String,
        msg_id: String,
        name: String,
        size: u64,
        /// 整包校验和。唯一例外：中继流水线（边下边传）开传时包还
        /// 在下载、校验和不存在，此处为空串表示「待定」，真值随
        /// FileDone.sha256 迟到交付；普通文件恒为真值。
        sha256: String,
        mime: Option<String>,
        /// 图片组归属（v2.6.0）：Some 时表示本文件是某图片组的一员。
        /// 老版本（≤v2.5.2）反序列化时按 serde 默认规则忽略这个未知
        /// 字段，照常把每张图当独立文件消息接收——即天然逐张降级；
        /// 新版本据此把成员收进同一条组消息而不是逐张建消息。
        #[serde(default, skip_serializing_if = "Option::is_none")]
        group: Option<GroupRef>,
        /// 中继更新的安装包（中继更新功能起）：true 时接收方不当聊天
        /// 文件处理——不建消息、不进接收目录，落到更新暂存目录后以
        /// 专用事件通知应用层验签安装。serde default：旧帧恒 false。
        #[serde(default, skip_serializing_if = "std::ops::Not::not")]
        update_pkg: bool,
    },
    FileAccept {
        transfer_id: String,
        received: Vec<(u64, u64)>,
    },
    FileDone {
        transfer_id: String,
        /// 中继流水线专用：要约时校验和尚未算出（包还在下载），随
        /// FileDone 迟到交付，接收方据此校验。普通文件恒 None（要约
        /// 已带校验和）；旧帧无此字段、按 None 解析，混版不破。
        #[serde(default, skip_serializing_if = "Option::is_none")]
        sha256: Option<String>,
    },
    FileVerify {
        transfer_id: String,
        ok: bool,
        /// 失败原因（可选）：见 VERIFY_REASON_SAVE_FAILED。旧帧无
        /// 此字段、按 None 解析，混版不破。
        #[serde(default, skip_serializing_if = "Option::is_none")]
        reason: Option<String>,
    },
    FileCancel {
        transfer_id: String,
    },
    AiProxyRequest {
        request_id: String,
        messages: Vec<serde_json::Value>,
        model: Option<String>,
        /// 思考模式开关（v2.6.1）：随请求带给对端，对端组装上游请求体时用。
        /// serde default：旧版对端忽略未知字段、新版读旧帧得 None，混版不破。
        #[serde(default)]
        thinking: Option<bool>,
        /// 请求级温度（本地 API 网关透传用），同上混版兼容。
        #[serde(default)]
        temperature: Option<f32>,
        /// 请求级最大回复长度（本地 API 网关透传用）。
        #[serde(default)]
        max_tokens: Option<u32>,
        /// 请求级 top_p（本地 API 网关透传用）。
        #[serde(default)]
        top_p: Option<f32>,
        /// 工具声明（QA 276）：网关透传的 tools 数组原样 JSON，让经对端
        /// 转发的请求也能发起工具调用。serde default + 跳过空序列化：
        /// 旧版对端忽略未知字段（退化为纯文本聊天、不报错）、新版读
        /// 旧帧得 None，混版不破。
        #[serde(default, skip_serializing_if = "Option::is_none")]
        tools: Option<serde_json::Value>,
        /// 工具选择策略（QA 276）：与 tools 配套，同上混版兼容。
        #[serde(default, skip_serializing_if = "Option::is_none")]
        tool_choice: Option<serde_json::Value>,
        /// 调用方原始参数底稿（QA 282，A1）：网关把调用方请求里除
        /// 托管键外的全部顶层字段原样打包（对象形态），宿主据此以
        /// 底稿组装上游请求体，长尾参数经转发也不丢。同上混版
        /// 兼容：旧宿主忽略（退化为已提取的四项参数）、新版读旧
        /// 请求帧得 None。
        #[serde(default, skip_serializing_if = "Option::is_none")]
        params: Option<serde_json::Value>,
    },
    AiProxyChunk {
        request_id: String,
        delta: String,
        /// 思考正文增量（QA 282，A2）：宿主把上游 reasoning_content
        /// 增量随分片带回（此时 delta 可为空串）；旧版请求方忽略
        /// 未知字段（思考不显示、聊天不受影响）、新版读旧宿主帧
        /// 得 None，混版不破。
        #[serde(default, skip_serializing_if = "Option::is_none")]
        reasoning: Option<String>,
        /// 响应元信息（QA 282，A7/A9）：上游响应 id / 实际执行模型 /
        /// system_fingerprint，仅由宿主在首个分片上附带（同一响应
        /// 内恒定）；旧版请求方忽略、新版读旧宿主帧得 None（出口
        /// 退回自生成 id 与网关模型名，不冒充上游真值）。
        #[serde(default, skip_serializing_if = "Option::is_none")]
        response_id: Option<String>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        model: Option<String>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        system_fingerprint: Option<String>,
    },
    AiProxyDone {
        request_id: String,
        error: Option<String>,
        /// 思考开关是否真被上游接受（v2.6.1）：请求带了 thinking 且对端
        /// 上游支持时为 Some(true)，带了但不支持为 Some(false)，没带为 None。
        /// 请求方据此如实提示用户，不许假装生效。
        #[serde(default)]
        thinking_applied: Option<bool>,
        /// 结构化工具调用（QA 276）：宿主侧上游返回时整段随 Done 回传
        /// （流式分片仍只走文本增量，工具调用不在蓝牙上逐片拆）。
        /// serde default：旧版请求方忽略未知字段（退化为纯文本）、
        /// 新版读旧宿主的帧得 None，混版不破。
        #[serde(default, skip_serializing_if = "Option::is_none")]
        tool_calls: Option<serde_json::Value>,
        /// 上游真实结束原因（QA 276）：同上混版兼容。
        #[serde(default, skip_serializing_if = "Option::is_none")]
        finish_reason: Option<String>,
        /// 上游真实用量（QA 280）：宿主把上游 usage 标准三项以 JSON
        /// 对象随 Done 回传（{"prompt_tokens":…} 形态）；同上混版
        /// 兼容——旧版请求方忽略、新版读旧宿主帧得 None（出口不回
        /// 用量，绝不编数）。
        #[serde(default, skip_serializing_if = "Option::is_none")]
        usage: Option<serde_json::Value>,
        /// 上游错误原样（QA 282，A3）：宿主侧上游以 HTTP 错误收尾时，
        /// 状态码/错误正文/Retry-After 随 Done 带回，请求方据此重建
        /// 上游错误原样回给本地 API 调用方；error 文案保留给旧版
        /// 请求方与日志。同上混版兼容：旧版请求方只读 error、新版
        /// 读旧宿主帧三项皆 None（退回文案口径）。
        #[serde(default, skip_serializing_if = "Option::is_none")]
        error_status: Option<u16>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        error_body: Option<String>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        error_retry_after: Option<String>,
        /// 响应元信息（QA 282，A7/A9）：上游响应 id / 实际执行模型 /
        /// system_fingerprint 的最终值（与首分片附带同值，Done 再
        /// 带一次作准）；同上混版兼容。
        #[serde(default, skip_serializing_if = "Option::is_none")]
        response_id: Option<String>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        model: Option<String>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        system_fingerprint: Option<String>,
    },
    /// 转发取消（QA 277）：请求方停止等待时发给宿主，请它中止这次
    /// 生成（不再白烧宿主的上游额度）。旧版宿主不认识此变体：serde
    /// 解码失败 → 帧层按坏帧丢弃并重对齐，生成照常跑完、无害（与
    /// Goodbye 同一混版口径）；旧版请求方永不发此帧，新版宿主在
    /// 没收到取消时行为与现版完全一致。
    AiProxyCancel {
        request_id: String,
    },
    /// 中继更新·查版本请求（内网机→外网机）：请对端代取更新信息
    /// （latest.json），platform 是请求方需要的安装包平台键
    /// （如 windows-x86_64-nsis），对端按此键取对应的下载地址与签名。
    UpdateCheckRequest {
        req_id: String,
        platform: String,
    },
    /// 中继更新·查版本应答（外网机→内网机）：ok 时带最新版本、更新
    /// 说明与该平台安装包的签名（请求方收包后据此验签）；失败带原因。
    UpdateCheckResult {
        req_id: String,
        ok: bool,
        version: Option<String>,
        notes: Option<String>,
        signature: Option<String>,
        error: Option<String>,
    },
    /// 中继更新·取包请求（内网机→外网机）：请对端下载安装包并经
    /// 文件通道（FileOffer 带 update_pkg 标记）传回。platform 同查
    /// 版本请求，对端按同一口径重新取址，避免两次请求间发布变化
    /// 导致版本与包不一致。
    UpdateFetchRequest {
        req_id: String,
        platform: String,
    },
    /// 中继更新·取包应答：ok=true 只表示对端已下好包、即将经文件
    /// 通道发出（包的到达与完整性走文件传输自身的进度/校验事件）；
    /// ok=false 表示下载阶段就失败了、不会有文件过来，error 带原因。
    /// ok 时附带对端本次取包实际所据的版本号与签名（与下载同一次
    /// latest.json 快照）：请求方据此与查版本时所示版本核对、并以
    /// 这份签名为收包后的验签依据，保证「所示版本—签名—包」同源。
    UpdateFetchResult {
        req_id: String,
        ok: bool,
        error: Option<String>,
        #[serde(default)]
        version: Option<String>,
        #[serde(default)]
        signature: Option<String>,
    },
    /// 剪贴板同步开关状态通告：连接建立后双方互发，开关被切换时再发。
    /// 只有双方都开启才真正同步内容。
    ClipboardState {
        enabled: bool,
    },
    /// 剪贴板文字内容（hash 为内容 SHA-256 十六进制，接收方据此抑制回环）。
    ClipboardText {
        hash: String,
        text: String,
    },
    Ping,
    Pong,
    /// 主动断开告别帧（v2.6.6，#17）：用户手动断开前先发此帧，对方
    /// 收到即把会话标记为「对方主动断开」、不许触发自动重连。旧版本
    /// 不认识此变体：serde 解码失败 → 帧层按坏帧丢弃并重对齐，连接
    /// 照常关闭，混版安全（2026-11-22 真机定案：无告别信号时对方把
    /// 每次手动断开都当意外中断、约 2 秒自动连回，用户被连回 5 次）。
    Goodbye,
}

impl Control {
    /// 控制消息对应的帧类型码。
    pub fn type_code(&self) -> u8 {
        match self {
            Control::Hello { .. } => 0x01,
            Control::HelloAck { .. } => 0x02,
            Control::ChatText { .. } => 0x03,
            Control::Delivered { .. } => 0x04,
            Control::Typing { .. } => 0x05,
            Control::FileOffer { .. } => 0x10,
            Control::FileAccept { .. } => 0x11,
            Control::FileDone { .. } => 0x13,
            Control::FileVerify { .. } => 0x14,
            Control::FileCancel { .. } => 0x15,
            Control::AiProxyRequest { .. } => 0x20,
            Control::AiProxyChunk { .. } => 0x21,
            Control::AiProxyDone { .. } => 0x22,
            Control::AiProxyCancel { .. } => 0x27,
            Control::UpdateCheckRequest { .. } => 0x23,
            Control::UpdateCheckResult { .. } => 0x24,
            Control::UpdateFetchRequest { .. } => 0x25,
            Control::UpdateFetchResult { .. } => 0x26,
            Control::ClipboardState { .. } => 0x06,
            Control::ClipboardText { .. } => 0x07,
            Control::Ping => 0x30,
            Control::Pong => 0x31,
            Control::Goodbye => 0x32,
        }
    }
}

/// 图片组归属（随 FileOffer 承载）：组消息 ID + 本成员在组内的
/// 顺序下标（0 起）+ 组内总数。接收方据此把成员按序收进组清单。
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct GroupRef {
    pub group_id: String,
    pub index: u32,
    pub total: u32,
    /// 全组清单（仅首个成员的要约携带）：接收端在第一张到达时就
    /// 拿到全组名单与每张大小，计数与总进度从一开始就按全组口径，
    /// 不再随成员逐个到达而跳变（v1.0.7，真机实报「传第 4 张显示
    /// 3/4 张」）。老版本不发此字段、也不读——缺省 None 时接收端
    /// 回退逐个成员增量拼装（旧行为）。
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub items: Option<Vec<GroupManifestItem>>,
}

/// 组清单里的一项（线上形态）：不带 file_id——那是各端本地文件库
/// 的 ID，对端拿到无意义，接收端按成员要约逐个回填自己的。
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct GroupManifestItem {
    pub msg_id: String,
    pub name: String,
    pub size: u64,
    pub sha256: String,
    pub idx: u32,
}

/// 文件分片帧（类型码 0x12，二进制承载）。
#[derive(Debug, Clone, PartialEq)]
pub struct FileChunk {
    pub transfer_id: String,
    pub offset: u64,
    /// 压缩算法标志（COMP_* 常量）。
    pub compression: u8,
    pub data: Vec<u8>,
}

/// 剪贴板图片帧（类型码 0x1A，二进制承载）：RGBA 位图，可选压缩
/// （压缩/解压由服务层负责，协议层只搬字节，与文件分片同口径）。
/// hash 为未压缩 RGBA 内容（含宽高）的 SHA-256，接收方据此抑制回环。
#[derive(Debug, Clone, PartialEq)]
pub struct ClipboardImage {
    pub hash: [u8; 32],
    pub width: u32,
    pub height: u32,
    /// 压缩算法标志（COMP_* 常量）。
    pub compression: u8,
    pub data: Vec<u8>,
}

/// 一帧的解码结果。
#[derive(Debug, Clone, PartialEq)]
pub enum Frame {
    Control(Control),
    Chunk(FileChunk),
    ClipboardImage(ClipboardImage),
}

/// 把一帧编码为字节（魔数 + 长度 + 类型 + payload + CRC32）。
pub fn encode(frame: &Frame) -> Result<Vec<u8>, ProtocolError> {
    let (code, payload) = match frame {
        Frame::Control(c) => (c.type_code(), serde_json::to_vec(c)?),
        Frame::Chunk(ch) => {
            let mut p = Vec::with_capacity(16 + 8 + 1 + ch.data.len());
            // transfer_id 以 16 字节 UUID 形式承载；非 UUID 时退化为哈希前 16 字节
            p.extend_from_slice(&id_to_16(&ch.transfer_id));
            p.extend_from_slice(&ch.offset.to_le_bytes());
            p.push(ch.compression);
            p.extend_from_slice(&ch.data);
            (0x12u8, p)
        }
        Frame::ClipboardImage(img) => {
            let mut p = Vec::with_capacity(32 + 4 + 4 + 1 + img.data.len());
            p.extend_from_slice(&img.hash);
            p.extend_from_slice(&img.width.to_le_bytes());
            p.extend_from_slice(&img.height.to_le_bytes());
            p.push(img.compression);
            p.extend_from_slice(&img.data);
            (0x1Au8, p)
        }
    };
    if payload.len() as u64 + 1 > MAX_PAYLOAD as u64 {
        return Err(ProtocolError::FrameTooLarge(payload.len() as u32));
    }
    let mut out = Vec::with_capacity(2 + 4 + 1 + payload.len() + 4);
    out.extend_from_slice(&FRAME_MAGIC);
    out.extend_from_slice(&((payload.len() as u32 + 5).to_le_bytes()));
    out.push(code);
    out.extend_from_slice(&payload);
    let crc = crc32(&out[6..]);
    out.extend_from_slice(&crc.to_le_bytes());
    Ok(out)
}

fn id_to_16(id: &str) -> [u8; 16] {
    if let Ok(u) = uuid_parse(id) {
        return u;
    }
    use sha2::{Digest, Sha256};
    let d = Sha256::digest(id.as_bytes());
    let mut out = [0u8; 16];
    out.copy_from_slice(&d[..16]);
    out
}

fn uuid_parse(s: &str) -> Result<[u8; 16], ()> {
    let hex: String = s.chars().filter(|c| *c != '-').collect();
    if hex.len() != 32 {
        return Err(());
    }
    let mut out = [0u8; 16];
    for i in 0..16 {
        out[i] = u8::from_str_radix(&hex[i * 2..i * 2 + 2], 16).map_err(|_| ())?;
    }
    Ok(out)
}

fn id_from_16(b: &[u8]) -> String {
    // 与 id_to_16 对应：按 UUID 文本格式还原（本项目 transfer_id 均为 UUID）
    format!(
        "{:02x}{:02x}{:02x}{:02x}-{:02x}{:02x}-{:02x}{:02x}-{:02x}{:02x}-{:02x}{:02x}{:02x}{:02x}{:02x}{:02x}",
        b[0], b[1], b[2], b[3], b[4], b[5], b[6], b[7], b[8], b[9], b[10], b[11], b[12], b[13], b[14], b[15]
    )
}

/// 按类型码把 payload 解成一帧（帧头/长度/CRC 已由调用方校验过）。
fn decode_payload(code: u8, body: &[u8]) -> Result<Frame, ProtocolError> {
    if code == 0x12 {
        if body.len() < 25 {
            return Err(ProtocolError::BadChunk);
        }
        let chunk = FileChunk {
            transfer_id: id_from_16(&body[..16]),
            offset: u64::from_le_bytes(
                body[16..24]
                    .try_into()
                    .map_err(|_| ProtocolError::BadChunk)?,
            ),
            compression: body[24],
            data: body[25..].to_vec(),
        };
        return Ok(Frame::Chunk(chunk));
    }
    if code == 0x1A {
        if body.len() < 41 {
            return Err(ProtocolError::BadChunk);
        }
        let mut hash = [0u8; 32];
        hash.copy_from_slice(&body[..32]);
        let image = ClipboardImage {
            hash,
            width: u32::from_le_bytes(
                body[32..36]
                    .try_into()
                    .map_err(|_| ProtocolError::BadChunk)?,
            ),
            height: u32::from_le_bytes(
                body[36..40]
                    .try_into()
                    .map_err(|_| ProtocolError::BadChunk)?,
            ),
            compression: body[40],
            data: body[41..].to_vec(),
        };
        return Ok(Frame::ClipboardImage(image));
    }
    let control: Control = serde_json::from_slice(body)?;
    Ok(Frame::Control(control))
}

/// 可重对齐的流式帧解码器（v2.6.2 故障隔离核心）：字节先进缓冲，
/// next_frame 逐帧取出。失步（长度离谱/CRC 不符/JSON 坏）时只丢损坏
/// 帧、扫描魔数重新对齐到下一帧头，绝不把错误抛给连接层——连接只有
/// 在真 EOF / IO 错误时才结束。计数器供上层落日志对账。
#[derive(Debug, Default)]
pub struct FrameDecoder {
    buf: Vec<u8>,
    /// 消费游标：buf[..start] 已消费。旧版逐帧 drain 前段，每帧都要
    /// 搬移剩余缓冲，大帧流下是纯浪费；游标化后消费只是挪下标，
    /// push 时一次性压实（v2.6.2 速度回归优化）。
    start: usize,
    /// 成功解出的帧数。
    pub frames_ok: u64,
    /// 被丢弃的损坏帧数（长度离谱、CRC 不符、payload 解析失败）。
    pub frames_dropped: u64,
    /// 发生重新对齐的次数。
    pub resyncs: u64,
    /// 对齐过程中跳过的字节数。
    pub bytes_skipped: u64,
}

impl FrameDecoder {
    pub fn new() -> Self {
        Self::default()
    }

    /// 喂入新到达的字节（先压实已消费段，保持缓冲有界）。
    pub fn push(&mut self, data: &[u8]) {
        if self.start > 0 {
            self.buf.drain(..self.start);
            self.start = 0;
        }
        self.buf.extend_from_slice(data);
    }

    /// 当前缓冲里还没消费的字节数。
    pub fn buffered(&self) -> usize {
        self.buf.len() - self.start
    }

    fn view(&self) -> &[u8] {
        &self.buf[self.start..]
    }

    fn find_magic(&self) -> Option<usize> {
        self.view().windows(2).position(|w| w == FRAME_MAGIC)
    }

    /// 消费 n 字节。
    fn consume(&mut self, n: usize) {
        self.start += n;
        if self.start == self.buf.len() {
            self.buf.clear();
            self.start = 0;
        }
    }

    /// 尝试从缓冲中解出一帧。见类型注释：坏帧只被丢弃，绝不冒泡。
    pub fn next_frame(&mut self) -> Option<Frame> {
        loop {
            match self.find_magic() {
                None => {
                    // 找不到魔数：最多保留末尾 1 字节（可能与下一片拼成魔数）
                    let keep = if self.view().last() == Some(&FRAME_MAGIC[0]) {
                        1
                    } else {
                        0
                    };
                    let drop = self.buffered() - keep;
                    if drop > 0 {
                        self.bytes_skipped += drop as u64;
                        self.consume(drop);
                    }
                    return None;
                }
                Some(0) => {}
                Some(p) => {
                    self.bytes_skipped += p as u64;
                    self.resyncs += 1;
                    self.consume(p);
                }
            }
            if self.buffered() < 6 {
                return None; // 魔数+长度还没到齐
            }
            let len = u32::from_le_bytes(
                self.view()[2..6]
                    .try_into()
                    .expect("已校验 buffered() >= 6，[2..6] 恒为 4 字节"),
            ) as usize;
            if !(5..=MAX_LEN_FIELD).contains(&len) {
                // 长度离谱：这不是帧头，丢 1 字节继续扫描
                self.frames_dropped += 1;
                self.resyncs += 1;
                self.bytes_skipped += 1;
                self.consume(1);
                continue;
            }
            if self.buffered() < 6 + len {
                return None; // 整帧还没到齐
            }
            // 就地校验与解析（不整帧拷贝）：typed = 类型+payload+CRC
            let (ok, parsed) = {
                let typed = &self.view()[6..6 + len];
                let (tp, crc_bytes) = typed.split_at(typed.len() - 4);
                let crc_stored = u32::from_le_bytes(
                    crc_bytes
                        .try_into()
                        .expect("len 已校验 >= 5，CRC 尾部恒为 4 字节"),
                );
                if crc32(tp) != crc_stored {
                    (false, None)
                } else {
                    (true, decode_payload(tp[0], &tp[1..]).ok())
                }
            };
            if !ok {
                // CRC 不符：只退 1 字节重扫——真帧头若藏在坏帧字节里，
                // 后续扫描自然会找到，不必整帧回插。每轮净丢 ≥1 字节。
                self.frames_dropped += 1;
                self.resyncs += 1;
                self.bytes_skipped += 1;
                self.consume(1);
                continue;
            }
            match parsed {
                Some(f) => {
                    self.frames_ok += 1;
                    self.consume(6 + len);
                    return Some(f);
                }
                None => {
                    // CRC 对但 payload 解析失败（如坏 JSON）：丢这一帧
                    self.frames_dropped += 1;
                    self.consume(6 + len);
                    continue;
                }
            }
        }
    }
}

/// 从异步流读取一帧；流正常关闭时返回 None。
/// 内部走 FrameDecoder：坏帧被丢弃并自动重对齐，不冒泡为错误。
pub async fn read_frame(
    r: &mut (dyn AsyncRead + Unpin + Send),
) -> Result<Option<Frame>, ProtocolError> {
    let mut dec = FrameDecoder::new();
    let mut chunk = vec![0u8; 64 * 1024];
    loop {
        if let Some(f) = dec.next_frame() {
            return Ok(Some(f));
        }
        let n = r.read(&mut chunk).await?;
        if n == 0 {
            return Ok(None);
        }
        dec.push(&chunk[..n]);
    }
}

/// 向异步流写出一帧。
pub async fn write_frame(
    w: &mut (dyn AsyncWrite + Unpin + Send),
    frame: &Frame,
) -> Result<(), ProtocolError> {
    let bytes = encode(frame)?;
    w.write_all(&bytes).await?;
    w.flush().await?;
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test]
    async fn 控制帧往返一致() {
        let frames = vec![
            Frame::Control(Control::Hello {
                device_id: "d1".into(),
                device_name: "甲".into(),
                protocol: 2,
                code: "123456".into(),
                app_version: "1.0.4".into(),
                relay_update: true,
                relay_update_v2: true,
            }),
            Frame::Control(Control::ChatText {
                msg_id: "m1".into(),
                text: "你好".into(),
                reply_to: None,
                ts: 42,
            }),
            Frame::Control(Control::FileAccept {
                transfer_id: "t".into(),
                received: vec![(0, 100), (300, 400)],
            }),
            Frame::Control(Control::Ping),
        ];
        let mut buf: Vec<u8> = Vec::new();
        for f in &frames {
            buf.extend_from_slice(&encode(f).unwrap());
        }
        // 多帧同流往返走有状态解码器（Conn 的生产路径；read_frame 无状态、
        // 一次读会吞掉后续帧的字节，不适合多帧流）
        let mut dec = FrameDecoder::new();
        dec.push(&buf);
        for f in &frames {
            assert_eq!(&dec.next_frame().unwrap(), f);
        }
        assert!(dec.next_frame().is_none());
    }

    #[tokio::test]
    async fn 剪贴板帧往返一致() {
        let frames = vec![
            Frame::Control(Control::ClipboardState { enabled: true }),
            Frame::Control(Control::ClipboardText {
                hash: "ab12".into(),
                text: "同步的文字".into(),
            }),
            Frame::ClipboardImage(ClipboardImage {
                hash: [9u8; 32],
                width: 3,
                height: 2,
                compression: COMP_ZSTD,
                data: vec![1, 2, 3, 4, 5],
            }),
        ];
        let mut buf: Vec<u8> = Vec::new();
        for f in &frames {
            buf.extend_from_slice(&encode(f).unwrap());
        }
        let mut dec = FrameDecoder::new();
        dec.push(&buf);
        for f in &frames {
            assert_eq!(&dec.next_frame().unwrap(), f);
        }
        assert!(dec.next_frame().is_none());
    }

    #[tokio::test]
    async fn 分片帧往返一致() {
        let id = bluelink_domain::new_id();
        let f = Frame::Chunk(FileChunk {
            transfer_id: id.clone(),
            offset: 262144,
            compression: COMP_ZSTD,
            data: vec![7u8; 1000],
        });
        let bytes = encode(&f).unwrap();
        let mut cursor = std::io::Cursor::new(bytes);
        let got = read_frame(&mut cursor).await.unwrap().unwrap();
        assert_eq!(got, f);
    }

    #[tokio::test]
    async fn 图片组要约往返一致() {
        let f = Frame::Control(Control::FileOffer {
            transfer_id: "t1".into(),
            msg_id: "member-1".into(),
            name: "a.jpg".into(),
            size: 123,
            sha256: "ab".into(),
            mime: None,
            group: Some(GroupRef {
                group_id: "g1".into(),
                index: 2,
                total: 5,
                items: None,
            }),
            update_pkg: false,
        });
        let bytes = encode(&f).unwrap();
        let mut cursor = std::io::Cursor::new(bytes);
        let got = read_frame(&mut cursor).await.unwrap().unwrap();
        assert_eq!(got, f);
        // 无 group 时不写出该字段（与老版本帧逐字节同构）
        let plain = Frame::Control(Control::FileOffer {
            transfer_id: "t1".into(),
            msg_id: "m".into(),
            name: "a.jpg".into(),
            size: 1,
            sha256: "ab".into(),
            mime: None,
            group: None,
            update_pkg: false,
        });
        let bytes = encode(&plain).unwrap();
        assert!(
            !bytes.windows(5).any(|w| w == b"group"),
            "无组时不应出现 group 字段"
        );
    }

    /// 降级锚点：用「老版本形态」的枚举（FileOffer 没有 group 字段，
    /// 其余与 v2.5.2 相同）解析新版本带 group 的帧 JSON——serde 默认
    /// 忽略未知字段，解析必须成功且字段不丢。老版本真机行为以
    /// v2.5.2 源码 worktree 双端实测为准（见 QA），此测只锁线格式。
    #[test]
    fn 老形态枚举能解析带组字段的要约() {
        #[derive(Debug, Deserialize, PartialEq)]
        #[serde(tag = "t", rename_all = "snake_case")]
        enum OldControl {
            FileOffer {
                transfer_id: String,
                msg_id: String,
                name: String,
                size: u64,
                sha256: String,
                mime: Option<String>,
            },
        }
        let new = Control::FileOffer {
            transfer_id: "t1".into(),
            msg_id: "member-1".into(),
            name: "a.jpg".into(),
            size: 123,
            sha256: "ab".into(),
            mime: None,
            group: Some(GroupRef {
                group_id: "g1".into(),
                index: 0,
                total: 4,
                items: None,
            }),
            update_pkg: false,
        };
        let json = serde_json::to_vec(&new).unwrap();
        let old: OldControl = serde_json::from_slice(&json).unwrap();
        assert_eq!(
            old,
            OldControl::FileOffer {
                transfer_id: "t1".into(),
                msg_id: "member-1".into(),
                name: "a.jpg".into(),
                size: 123,
                sha256: "ab".into(),
                mime: None,
            }
        );
    }

    /// #17：Goodbye 帧可编解码往返；且其线缆字节喂给「不认识
    /// Goodbye 的解码方」时只能按坏帧丢弃、不许panic/不许污染后续帧
    /// （混版安全：旧版 decode_payload 对未知变体 serde 失败，帧层
    /// 丢帧重对齐——这里以未知类型码帧模拟同一路径）。
    #[test]
    fn goodbye帧往返与混版丢弃() {
        let frame = Frame::Control(Control::Goodbye);
        assert_eq!(Control::Goodbye.type_code(), 0x32);
        let bytes = encode(&frame).unwrap();
        let mut dec = FrameDecoder::new();
        dec.push(&bytes);
        assert_eq!(dec.next_frame(), Some(frame));
        // 未知控制变体的 JSON（模拟旧版收到新帧）：解码必须报错而非产出帧
        let bogus = serde_json::json!({ "NoSuchVariant": {} });
        assert!(serde_json::from_slice::<Control>(&serde_json::to_vec(&bogus).unwrap()).is_err());
        // 线缆级混版（评审补强）：控制帧的解码以 JSON 为准（类型
        // 码不参与分发），旧版的真实处境 = 其 Control 枚举里没有
        // Goodbye 变体、serde 必然失败、帧层整帧丢弃。用测试内
        // 「旧版枚举」（只有 Ping/Pong）对 Goodbye 的真实序列化
        // 字节验证必然失败；再把未知变体 JSON 按真实帧格式拼上
        // 正确 CRC 喂解码器，必须整帧丢弃且不污染后续帧。
        #[derive(serde::Deserialize, Debug)]
        enum LegacyControl {
            Ping,
            Pong,
        }
        let goodbye_json = serde_json::to_vec(&Control::Goodbye).unwrap();
        assert!(
            serde_json::from_slice::<LegacyControl>(&goodbye_json).is_err(),
            "旧版枚举必须解不出 Goodbye"
        );
        let payload = serde_json::to_vec(&bogus).unwrap();
        let mut wire = Vec::new();
        wire.extend_from_slice(&FRAME_MAGIC);
        wire.extend_from_slice(&((payload.len() as u32 + 5).to_le_bytes()));
        wire.push(Control::Goodbye.type_code());
        wire.extend_from_slice(&payload);
        let crc = crc32(&wire[6..]);
        wire.extend_from_slice(&crc.to_le_bytes());
        wire.extend_from_slice(&encode(&ping()).unwrap());
        let mut dec2 = FrameDecoder::new();
        dec2.push(&wire);
        assert_eq!(
            dec2.next_frame(),
            Some(ping()),
            "未知帧丢弃后后续帧必须完好"
        );
        assert_eq!(dec2.frames_dropped, 1, "未知帧应计一次丢弃");
    }

    /// QA 277：AiProxyCancel 帧可编解码往返；旧版枚举（没有此变体）
    /// 解不出它的 JSON——旧版宿主收到后按坏帧丢弃、连接不受影响，
    /// 生成照常跑完（无害退化，与 Goodbye 同口径）。
    #[test]
    fn ai代理取消帧往返与混版丢弃() {
        let frame = Frame::Control(Control::AiProxyCancel {
            request_id: "req-1".into(),
        });
        assert_eq!(
            Control::AiProxyCancel {
                request_id: "req-1".into()
            }
            .type_code(),
            0x27
        );
        let bytes = encode(&frame).unwrap();
        let mut dec = FrameDecoder::new();
        dec.push(&bytes);
        assert_eq!(dec.next_frame(), Some(frame));
        // 旧版枚举解不出新变体的 JSON（serde 失败 → 帧层丢弃路径）
        #[derive(serde::Deserialize, Debug)]
        #[serde(tag = "t", rename_all = "snake_case")]
        #[allow(dead_code, clippy::enum_variant_names)]
        enum LegacyControl {
            AiProxyRequest {
                request_id: String,
                messages: Vec<serde_json::Value>,
                model: Option<String>,
            },
            AiProxyChunk {
                request_id: String,
                delta: String,
            },
            AiProxyDone {
                request_id: String,
                error: Option<String>,
            },
        }
        let cancel_json = serde_json::to_vec(&Control::AiProxyCancel {
            request_id: "req-1".into(),
        })
        .unwrap();
        assert!(
            serde_json::from_slice::<LegacyControl>(&cancel_json).is_err(),
            "旧版枚举必须解不出 AiProxyCancel"
        );
        // 线缆级：未知变体帧（正确 CRC）喂解码器，整帧丢弃、后续帧完好
        let payload = serde_json::to_vec(&serde_json::json!({ "NoSuchVariant": {} })).unwrap();
        let mut wire = Vec::new();
        wire.extend_from_slice(&FRAME_MAGIC);
        wire.extend_from_slice(&((payload.len() as u32 + 5).to_le_bytes()));
        wire.push(0x27);
        wire.extend_from_slice(&payload);
        let crc = crc32(&wire[6..]);
        wire.extend_from_slice(&crc.to_le_bytes());
        wire.extend_from_slice(&encode(&ping()).unwrap());
        let mut dec2 = FrameDecoder::new();
        dec2.push(&wire);
        assert_eq!(
            dec2.next_frame(),
            Some(ping()),
            "未知帧丢弃后后续帧必须完好"
        );
        assert_eq!(dec2.frames_dropped, 1, "未知帧应计一次丢弃");
    }

    fn ping() -> Frame {
        Frame::Control(Control::Ping)
    }

    fn chat(text: &str) -> Frame {
        Frame::Control(Control::ChatText {
            msg_id: "m".into(),
            text: text.into(),
            reply_to: None,
            ts: 1,
        })
    }

    fn drain(dec: &mut FrameDecoder) -> Vec<Frame> {
        let mut out = Vec::new();
        while let Some(f) = dec.next_frame() {
            out.push(f);
        }
        out
    }

    /// CRC32 与标准向量对齐（"123456789" 的 CRC32-IEEE 是 0xCBF43926）。
    #[test]
    fn crc32标准向量() {
        assert_eq!(crc32(b"123456789"), 0xCBF4_3926);
        assert_eq!(crc32(b""), 0);
    }

    /// 失步注入①：整帧丢失——后续帧必须照常解出，解码器不报废。
    #[test]
    fn 解码器丢帧后自恢复() {
        let mut stream = Vec::new();
        stream.extend(encode(&ping()).unwrap());
        stream.extend(encode(&chat("一")).unwrap());
        stream.extend(encode(&chat("二")).unwrap());
        // 模拟第一帧在空中整帧丢失：从第二帧头开始喂
        let first_len = encode(&ping()).unwrap().len();
        let mut dec = FrameDecoder::new();
        dec.push(&stream[first_len..]);
        let got = drain(&mut dec);
        assert_eq!(got, vec![chat("一"), chat("二")]);
        assert_eq!(dec.frames_ok, 2);
    }

    /// 失步注入②：帧中间丢字节——本帧丢弃，下一帧重新对齐解出。
    #[test]
    fn 解码器帧内丢字节后重对齐() {
        let mut stream = Vec::new();
        stream.extend(encode(&chat("受损帧")).unwrap());
        stream.extend(encode(&chat("完好帧")).unwrap());
        stream.drain(10..16); // 在第一帧 payload 中段抠掉 6 字节
        let mut dec = FrameDecoder::new();
        // 分两次喂（模拟切片边界任意切分）
        let half = stream.len() / 2;
        dec.push(&stream[..half]);
        let mut got = drain(&mut dec);
        dec.push(&stream[half..]);
        got.extend(drain(&mut dec));
        assert_eq!(got, vec![chat("完好帧")]);
        assert!(dec.frames_dropped >= 1, "损坏帧应被计数丢弃");
        assert!(dec.resyncs >= 1, "应发生重新对齐");
    }

    /// 失步注入③：重复字节/整帧重发——重复帧至多多解一次（帧层不去重，
    /// 去重归业务层），但绝不失步，后续帧照常。
    #[test]
    fn 解码器重复注入不失步() {
        let one = encode(&chat("重复")).unwrap();
        let two = encode(&ping()).unwrap();
        let mut stream = Vec::new();
        stream.extend(&one);
        stream.extend(&one); // 整帧重复（切片重传的最坏形态）
        stream.extend(&two);
        let mut dec = FrameDecoder::new();
        dec.push(&stream);
        let got = drain(&mut dec);
        assert_eq!(got.len(), 3);
        assert_eq!(got[2], ping());
    }

    /// 失步注入④：帧内单字节被污染——CRC 拦截本帧，后续帧无恙。
    #[test]
    fn 解码器坏字节被crc拦截() {
        let mut stream = Vec::new();
        stream.extend(encode(&chat("被污染")).unwrap());
        stream.extend(encode(&chat("干净")).unwrap());
        stream[12] ^= 0xFF; // 翻转第一帧 payload 内一字节
        let mut dec = FrameDecoder::new();
        dec.push(&stream);
        let got = drain(&mut dec);
        assert_eq!(got, vec![chat("干净")]);
        assert!(dec.frames_dropped >= 1);
    }

    /// 失步注入⑤：随机垃圾字节垫在帧前——扫描魔数跳过垃圾。
    #[test]
    fn 解码器跳过前置垃圾() {
        let mut stream = vec![0x00, 0x99, 0x42, 0x00, 0xFF, 0x13];
        stream.extend(encode(&ping()).unwrap());
        let mut dec = FrameDecoder::new();
        dec.push(&stream);
        assert_eq!(drain(&mut dec), vec![ping()]);
        assert!(dec.bytes_skipped >= 5);
    }

    /// 任意切分喂入（逐字节）结果一致：切片边界不得影响解码。
    #[test]
    fn 解码器逐字节喂入一致() {
        let mut stream = Vec::new();
        stream.extend(encode(&chat("逐字节")).unwrap());
        stream.extend(encode(&ping()).unwrap());
        let mut dec = FrameDecoder::new();
        let mut got = Vec::new();
        for b in &stream {
            dec.push(&[*b]);
            got.extend(drain(&mut dec));
        }
        assert_eq!(got, vec![chat("逐字节"), ping()]);
    }

    /// 中继更新控制帧往返一致（类型码 0x23–0x26 不与既有帧冲突）。
    #[tokio::test]
    async fn 中继更新帧往返一致() {
        assert_eq!(
            Control::UpdateCheckRequest {
                req_id: "r".into(),
                platform: "p".into()
            }
            .type_code(),
            0x23
        );
        assert_eq!(
            Control::UpdateFetchResult {
                req_id: "r".into(),
                ok: true,
                error: None,
                version: None,
                signature: None
            }
            .type_code(),
            0x26
        );
        let frames = vec![
            Frame::Control(Control::UpdateCheckRequest {
                req_id: "r1".into(),
                platform: "windows-x86_64-nsis".into(),
            }),
            Frame::Control(Control::UpdateCheckResult {
                req_id: "r1".into(),
                ok: true,
                version: Some("1.0.4".into()),
                notes: Some("说明".into()),
                signature: Some("c2ln".into()),
                error: None,
            }),
            Frame::Control(Control::UpdateFetchRequest {
                req_id: "r2".into(),
                platform: "windows-x86_64-nsis".into(),
            }),
            Frame::Control(Control::UpdateFetchResult {
                req_id: "r2".into(),
                ok: false,
                error: Some("下载失败".into()),
                version: None,
                signature: None,
            }),
        ];
        for f in frames {
            let bytes = encode(&f).unwrap();
            let mut cursor = std::io::Cursor::new(bytes);
            let got = read_frame(&mut cursor).await.unwrap().unwrap();
            assert_eq!(got, f);
        }
    }

    /// 混版锚点：旧版本发出的 Hello/HelloAck（无 app_version 与
    /// relay_update 字段）必须能被新版解析、且两字段取默认值
    /// （版本空串、不支持中继）——中继分流靠这个默认判「对端太旧」。
    #[test]
    fn 旧版握手帧缺省解析() {
        let old_hello = serde_json::json!({
            "t": "hello",
            "device_id": "d1",
            "device_name": "旧机",
            "protocol": 3,
            "code": "000000"
        });
        let c: Control = serde_json::from_value(old_hello).unwrap();
        match c {
            Control::Hello {
                app_version,
                relay_update,
                relay_update_v2,
                ..
            } => {
                assert_eq!(app_version, "");
                assert!(!relay_update);
                assert!(!relay_update_v2);
            }
            _ => panic!("解析出的不是 Hello"),
        }
        let old_ack = serde_json::json!({
            "t": "hello_ack",
            "device_id": "d1",
            "device_name": "旧机",
            "accepted": true,
            "reason": null
        });
        let c: Control = serde_json::from_value(old_ack).unwrap();
        match c {
            Control::HelloAck {
                app_version,
                relay_update,
                relay_update_v2,
                ..
            } => {
                assert_eq!(app_version, "");
                assert!(!relay_update);
                assert!(!relay_update_v2);
            }
            _ => panic!("解析出的不是 HelloAck"),
        }
        // FileDone 老形态（无 sha256 字段）解析得 None；带迟到校验和
        // 的新形态往返一致（中继流水线专用字段）
        let old_done = serde_json::json!({ "t": "file_done", "transfer_id": "t1" });
        match serde_json::from_value::<Control>(old_done).unwrap() {
            Control::FileDone { sha256, .. } => assert_eq!(sha256, None),
            _ => panic!("解析出的不是 FileDone"),
        }
        let new_done = Control::FileDone {
            transfer_id: "t1".into(),
            sha256: Some("ab12".into()),
        };
        let back: Control =
            serde_json::from_slice(&serde_json::to_vec(&new_done).unwrap()).unwrap();
        assert_eq!(back, new_done);
    }

    /// 更新包要约标记往返：update_pkg=true 必须原样到达；老形态要约
    /// （无此字段）解析得 false（普通文件），普通要约编码不带此字段。
    #[test]
    fn 更新包要约标记() {
        let pkg = Control::FileOffer {
            transfer_id: "t1".into(),
            msg_id: "update:r1".into(),
            name: "setup.exe".into(),
            size: 10,
            sha256: "ab".into(),
            mime: None,
            group: None,
            update_pkg: true,
        };
        let json = serde_json::to_vec(&pkg).unwrap();
        let back: Control = serde_json::from_slice(&json).unwrap();
        assert_eq!(back, pkg);
        let old = serde_json::json!({
            "t": "file_offer",
            "transfer_id": "t1",
            "msg_id": "m1",
            "name": "a.txt",
            "size": 1,
            "sha256": "ab",
            "mime": null
        });
        match serde_json::from_value::<Control>(old).unwrap() {
            Control::FileOffer { update_pkg, .. } => assert!(!update_pkg),
            _ => panic!("解析出的不是 FileOffer"),
        }
        let plain = Control::FileOffer {
            transfer_id: "t1".into(),
            msg_id: "m1".into(),
            name: "a.txt".into(),
            size: 1,
            sha256: "ab".into(),
            mime: None,
            group: None,
            update_pkg: false,
        };
        let bytes = serde_json::to_vec(&plain).unwrap();
        assert!(
            !bytes.windows(10).any(|w| w == b"update_pkg"),
            "普通要约不应出现 update_pkg 字段"
        );
    }

    /// QA 276 混版：AiProxy 两帧的新字段（请求侧 tools/tool_choice、
    /// 完成侧 tool_calls/finish_reason）双向兼容——旧帧喂新解析得
    /// None（退化纯文本）、新帧喂旧解析被忽略未知字段（不断连）。
    #[test]
    fn ai代理工具字段混版兼容() {
        // ① 旧格式帧（无新字段的原始 JSON）→ 新版解析：新字段为 None
        let old_req = br#"{"t":"ai_proxy_request","request_id":"r1","messages":[],"model":null,"thinking":null,"temperature":null,"max_tokens":null,"top_p":null}"#;
        let c: Control = serde_json::from_slice(old_req).unwrap();
        match c {
            Control::AiProxyRequest {
                tools, tool_choice, ..
            } => {
                assert_eq!(tools, None);
                assert_eq!(tool_choice, None);
            }
            _ => panic!("应解析为 AiProxyRequest"),
        }
        let old_done =
            br#"{"t":"ai_proxy_done","request_id":"r1","error":null,"thinking_applied":true}"#;
        let c: Control = serde_json::from_slice(old_done).unwrap();
        match c {
            Control::AiProxyDone {
                tool_calls,
                finish_reason,
                usage,
                ..
            } => {
                assert_eq!(tool_calls, None);
                assert_eq!(finish_reason, None);
                assert_eq!(usage, None);
            }
            _ => panic!("应解析为 AiProxyDone"),
        }

        // ② 新格式帧 → 旧版解析（影子枚举，无新字段）：未知字段被忽略
        #[derive(Debug, Deserialize, PartialEq)]
        #[serde(tag = "t", rename_all = "snake_case")]
        enum OldControl {
            AiProxyRequest {
                request_id: String,
                messages: Vec<serde_json::Value>,
                model: Option<String>,
                thinking: Option<bool>,
                temperature: Option<f32>,
                max_tokens: Option<u32>,
                top_p: Option<f32>,
            },
            AiProxyDone {
                request_id: String,
                error: Option<String>,
                thinking_applied: Option<bool>,
            },
        }
        let tools = serde_json::json!([{"type": "function", "function": {"name": "echo"}}]);
        let new_req = Control::AiProxyRequest {
            request_id: "r2".into(),
            messages: vec![],
            model: None,
            thinking: None,
            temperature: None,
            max_tokens: None,
            top_p: None,
            tools: Some(tools.clone()),
            tool_choice: Some(serde_json::json!("auto")),
            params: Some(serde_json::json!({"stop": ["。"], "seed": 7})),
        };
        let json = serde_json::to_vec(&new_req).unwrap();
        let old: OldControl = serde_json::from_slice(&json).unwrap();
        assert_eq!(
            old,
            OldControl::AiProxyRequest {
                request_id: "r2".into(),
                messages: vec![],
                model: None,
                thinking: None,
                temperature: None,
                max_tokens: None,
                top_p: None,
            }
        );
        // 新→新往返：新字段原样保留
        let back: Control = serde_json::from_slice(&json).unwrap();
        match back {
            Control::AiProxyRequest {
                tools: t,
                tool_choice: tc,
                params: p,
                ..
            } => {
                assert_eq!(t, Some(tools));
                assert_eq!(tc, Some(serde_json::json!("auto")));
                assert_eq!(p, Some(serde_json::json!({"stop": ["。"], "seed": 7})));
            }
            _ => panic!("应解析为 AiProxyRequest"),
        }
        let calls = serde_json::json!([{"id": "call_1", "type": "function", "function": {"name": "echo", "arguments": "{}"}}]);
        let usage =
            serde_json::json!({"prompt_tokens": 11, "completion_tokens": 7, "total_tokens": 18});
        let new_done = Control::AiProxyDone {
            request_id: "r2".into(),
            error: None,
            thinking_applied: None,
            tool_calls: Some(calls.clone()),
            finish_reason: Some("tool_calls".into()),
            usage: Some(usage.clone()),
            error_status: Some(401),
            error_body: Some("{\"error\":{\"code\":\"x\"}}".into()),
            error_retry_after: Some("17".into()),
            response_id: Some("chatcmpl-2".into()),
            model: Some("m-real".into()),
            system_fingerprint: Some("fp_2".into()),
        };
        let json = serde_json::to_vec(&new_done).unwrap();
        let old: OldControl = serde_json::from_slice(&json).unwrap();
        assert_eq!(
            old,
            OldControl::AiProxyDone {
                request_id: "r2".into(),
                error: None,
                thinking_applied: None,
            }
        );
        let back: Control = serde_json::from_slice(&json).unwrap();
        match back {
            Control::AiProxyDone {
                tool_calls: tc,
                finish_reason: fr,
                usage: u,
                error_status: es,
                error_body: eb,
                error_retry_after: era,
                response_id: rid,
                model: md,
                system_fingerprint: sf,
                ..
            } => {
                assert_eq!(tc, Some(calls));
                assert_eq!(fr, Some("tool_calls".to_string()));
                assert_eq!(u, Some(usage));
                assert_eq!(es, Some(401));
                assert_eq!(eb.as_deref(), Some("{\"error\":{\"code\":\"x\"}}"));
                assert_eq!(era.as_deref(), Some("17"));
                assert_eq!(rid.as_deref(), Some("chatcmpl-2"));
                assert_eq!(md.as_deref(), Some("m-real"));
                assert_eq!(sf.as_deref(), Some("fp_2"));
            }
            _ => panic!("应解析为 AiProxyDone"),
        }
        // 不带 usage 时序列化里不出现它（QA 280）：旧请求方收到的
        // Done 帧与旧版逐字节一致
        let plain_done = Control::AiProxyDone {
            request_id: "r3".into(),
            error: None,
            thinking_applied: None,
            tool_calls: None,
            finish_reason: None,
            usage: None,
            error_status: None,
            error_body: None,
            error_retry_after: None,
            response_id: None,
            model: None,
            system_fingerprint: None,
        };
        let bytes = serde_json::to_vec(&plain_done).unwrap();
        assert!(!bytes.windows(7).any(|w| w == b"\"usage\""));
        // 不带新字段时序列化里不出现它们（旧对端收到的帧与旧版一致）
        let plain = Control::AiProxyRequest {
            request_id: "r3".into(),
            messages: vec![],
            model: None,
            thinking: None,
            temperature: None,
            max_tokens: None,
            top_p: None,
            tools: None,
            tool_choice: None,
            params: None,
        };
        let bytes = serde_json::to_vec(&plain).unwrap();
        assert!(!bytes.windows(7).any(|w| w == b"\"tools\""));
        assert!(!bytes.windows(13).any(|w| w == b"\"tool_choice\""));
        // Chunk 新字段（QA 282）：思考增量与元信息新→新往返保留、
        // 旧版影子解析忽略；不带时序列化不出现
        let chunk = Control::AiProxyChunk {
            request_id: "r2".into(),
            delta: String::new(),
            reasoning: Some("思考增量".into()),
            response_id: Some("chatcmpl-2".into()),
            model: Some("m-real".into()),
            system_fingerprint: Some("fp_2".into()),
        };
        let json = serde_json::to_vec(&chunk).unwrap();
        let back: Control = serde_json::from_slice(&json).unwrap();
        match back {
            Control::AiProxyChunk {
                reasoning: r,
                response_id: rid,
                ..
            } => {
                assert_eq!(r.as_deref(), Some("思考增量"));
                assert_eq!(rid.as_deref(), Some("chatcmpl-2"));
            }
            _ => panic!("应解析为 AiProxyChunk"),
        }
        let plain_chunk = Control::AiProxyChunk {
            request_id: "r3".into(),
            delta: "x".into(),
            reasoning: None,
            response_id: None,
            model: None,
            system_fingerprint: None,
        };
        let bytes = serde_json::to_vec(&plain_chunk).unwrap();
        assert!(!bytes.windows(11).any(|w| w == b"\"reasoning\""));
    }

    /// QA 283：转发三帧（请求/分片/完成）载多字节文本与工具参数，
    /// 编码字节流在每一个字节偏移切成两片喂 FrameDecoder，解出的
    /// 帧必须与原帧逐字段一致、文本字段 U+FFFD 为 0；逐字节喂入
    /// 与三帧连发逐偏移切分同样成立（切口可落在帧头/长度/CRC 区）。
    #[test]
    fn qa283_转发帧每字节偏移切分不乱码() {
        let 参数 = "{\"text\":\"汉🙂\\\"引\\\"\\\\径\\n行\"}";
        let frames = vec![
            Frame::Control(Control::AiProxyRequest {
                request_id: "qa283-r".into(),
                messages: vec![serde_json::json!({
                    "role": "user",
                    "content": "问题汉🙂🚀mix",
                    "tool_calls": [{"id": "c0", "type": "function", "function": {"name": "echo", "arguments": 参数}}]
                })],
                model: None,
                thinking: Some(true),
                temperature: None,
                max_tokens: None,
                top_p: None,
                tools: Some(serde_json::json!([{
                    "type": "function",
                    "function": {"name": "echo", "description": "回声汉🙂", "parameters": {"type": "object"}}
                }])),
                tool_choice: None,
                params: Some(serde_json::json!({"seed": 7, "注记": "参数汉🚀"})),
            }),
            Frame::Control(Control::AiProxyChunk {
                request_id: "qa283-r".into(),
                delta: "正文汉🙂🚀长".into(),
                reasoning: Some("思考🧠汉推导".into()),
                response_id: Some("chatcmpl-qa283".into()),
                model: Some("m-汉".into()),
                system_fingerprint: Some("fp_🙂".into()),
            }),
            Frame::Control(Control::AiProxyDone {
                request_id: "qa283-r".into(),
                error: None,
                thinking_applied: Some(true),
                tool_calls: Some(serde_json::json!([{
                    "id": "call_1",
                    "type": "function",
                    "function": {"name": "echo", "arguments": 参数}
                }])),
                finish_reason: Some("tool_calls".into()),
                usage: None,
                error_status: None,
                error_body: None,
                error_retry_after: None,
                response_id: Some("chatcmpl-qa283".into()),
                model: Some("m-汉".into()),
                system_fingerprint: Some("fp_🙂".into()),
            }),
        ];
        // 收集一帧里全部文本，统一验 U+FFFD 为 0
        fn 帧文本(f: &Frame) -> String {
            match f {
                Frame::Control(c) => serde_json::to_string(c).unwrap_or_default(),
                _ => String::new(),
            }
        }
        let mut 切分数 = 0usize;
        for frame in &frames {
            let bytes = encode(frame).unwrap();
            for cut in 0..=bytes.len() {
                切分数 += 1;
                let mut dec = FrameDecoder::new();
                dec.push(&bytes[..cut]);
                if cut < bytes.len() {
                    assert!(
                        dec.next_frame().is_none(),
                        "切口 {cut} 不完整帧不应提前解出"
                    );
                }
                dec.push(&bytes[cut..]);
                let got = dec
                    .next_frame()
                    .unwrap_or_else(|| panic!("切口 {cut} 应解出完整帧"));
                assert_eq!(&got, frame, "切口 {cut} 帧不一致");
                assert!(
                    !帧文本(&got).contains('\u{FFFD}'),
                    "切口 {cut} 帧文本出现替换符"
                );
            }
            // 逐字节喂入
            let mut dec = FrameDecoder::new();
            let mut got = None;
            for b in &bytes {
                dec.push(&[*b]);
                if let Some(f) = dec.next_frame() {
                    got = Some(f);
                }
            }
            assert_eq!(got.as_ref(), Some(frame), "逐字节喂入帧不一致");
        }
        // 三帧连发：整条字节流逐偏移切两片，两片间不得丢帧/串帧
        let mut stream: Vec<u8> = Vec::new();
        for f in &frames {
            stream.extend_from_slice(&encode(f).unwrap());
        }
        for cut in 0..=stream.len() {
            切分数 += 1;
            let mut dec = FrameDecoder::new();
            dec.push(&stream[..cut]);
            let mut got: Vec<Frame> = Vec::new();
            while let Some(f) = dec.next_frame() {
                got.push(f);
            }
            dec.push(&stream[cut..]);
            while let Some(f) = dec.next_frame() {
                got.push(f);
            }
            assert_eq!(got, frames, "连发切口 {cut} 帧序列不一致");
        }
        assert!(切分数 > 1000, "逐偏移切分应覆盖足够切口，实际 {切分数}");
    }
}
