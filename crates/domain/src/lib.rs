//! 领域层：纯数据类型与规则，不依赖任何基础设施。
//! 标签、收藏、置顶等"消息标记"与消息定位所需的核心类型都在这里定义。

use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};

/// 生成一个新的唯一 ID（消息、会话、传输等共用）。
pub fn new_id() -> String {
    uuid::Uuid::new_v4().to_string()
}

/// 当前时间的 Unix 毫秒时间戳。
pub fn now_ms() -> i64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_millis() as i64)
        .unwrap_or(0)
}

/// 机器绑定设备 ID（2026-11-20 用户拍板）：以操作系统机器标识为锚
/// 确定性派生设备 UUID——对规范化后的机器标识（去空白、转小写，加
/// 域分隔前缀）做 SHA-256，取前 16 字节组装 UUID（版本位摆 5 表示
/// 名字派生、变体位摆 10xx）。同一台机器永远得到同一个 ID，与应用
/// 数据目录无关：卸载重装、清数据后设备 ID 与连接码都不再变化。
/// 原始机器标识只在本机参与计算，绝不外发（握手走派生 UUID 与
/// 连接码，同旧版）。不拿蓝牙 MAC 当锚：适配器禁用/更换/未就绪都会
/// 让结果漂移。
pub fn machine_bound_device_id(machine_id: &str) -> String {
    let normalized = machine_id.trim().to_lowercase();
    let digest = Sha256::digest(format!("bluelink-device-id-v1:{normalized}").as_bytes());
    let mut b: [u8; 16] = digest[..16].try_into().expect("SHA-256 至少 16 字节");
    b[6] = (b[6] & 0x0f) | 0x50; // 版本位：5（名字派生）
    b[8] = (b[8] & 0x3f) | 0x80; // 变体位：10xx
    format!(
        "{:02x}{:02x}{:02x}{:02x}-{:02x}{:02x}-{:02x}{:02x}-{:02x}{:02x}-{:02x}{:02x}{:02x}{:02x}{:02x}{:02x}",
        b[0], b[1], b[2], b[3], b[4], b[5], b[6], b[7], b[8], b[9], b[10], b[11], b[12], b[13],
        b[14], b[15]
    )
}

/// 由设备 ID 派生 6 位连接码（详细设计 1.3）：SHA-256 前 8 字节取模 1,000,000。
pub fn connection_code(device_id: &str) -> String {
    let digest = Sha256::digest(device_id.as_bytes());
    let mut buf = [0u8; 8];
    buf.copy_from_slice(&digest[..8]);
    let n = u64::from_be_bytes(buf) % 1_000_000;
    format!("{n:06}")
}

/// 连接码的展示格式：3+3 分组，如 "123 456"。
pub fn format_code(code: &str) -> String {
    if code.len() == 6 {
        format!("{} {}", &code[..3], &code[3..])
    } else {
        code.to_string()
    }
}

/// 本机/对端设备信息。
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct Device {
    pub device_id: String,
    pub name: String,
    pub code: String,
    pub last_seen: i64,
}

/// 会话类型。
#[derive(Debug, Clone, Copy, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "lowercase")]
pub enum ConversationKind {
    Peer,
    Ai,
}

/// 会话。
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct Conversation {
    pub id: String,
    pub kind: ConversationKind,
    pub peer_device_id: Option<String>,
    pub title: String,
    pub draft: String,
    pub last_read_id: Option<String>,
    pub created_at: i64,
}

/// 消息发送方。
#[derive(Debug, Clone, Copy, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "lowercase")]
pub enum Sender {
    Me,
    Peer,
    Ai,
    System,
}

/// 消息类型。
#[derive(Debug, Clone, Copy, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "lowercase")]
pub enum MessageKind {
    Text,
    File,
    System,
    /// 图片组（v2.6.0）：多张图片合并为一条消息，body 存 JSON 清单
    /// （见 GroupItem / group_manifest）。file_id 恒为 None，成员文件
    /// 各自走普通文件传输，清单按发送顺序排列。
    ImageGroup,
}

/// 图片组成员清单项（组消息 body 的 JSON 结构，一项一张图）。
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct GroupItem {
    /// 成员自己的消息 ID（传输进度/状态事件按它回指；成员本身不是
    /// 独立消息行，只是组消息清单里的一项）。
    pub msg_id: String,
    /// 成员文件在 files 表里的 ID。
    pub file_id: String,
    /// 文件名（展示与「保存全部」时取扩展名用）。
    pub name: String,
    pub size: u64,
    pub sha256: String,
    /// 在组内的发送顺序下标（0 起）：接收端成员可能乱序到达（断线
    /// 重发等），清单一律按 idx 排序还原发送顺序。
    #[serde(default)]
    pub idx: u32,
}

/// 组消息 body 的清单 JSON（版本化，前向兼容：读方忽略未知字段）。
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct GroupManifest {
    pub v: u32,
    pub items: Vec<GroupItem>,
}

/// AI 文本附件（v1.0.1）：挂在一条 AI 会话用户消息上的文本文件。
/// 内容副本落在数据目录 ai-att/ 下（path 指它），消息本体只存用户
/// 输入的文字；组装上下文时才把附件内容按「附件：名 + 代码块」拼
/// 进该条用户消息——本机与对方转发两条路线共用同一份组装结果。
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct AiAttachment {
    pub message_id: String,
    pub name: String,
    pub size: i64,
    pub path: String,
}

/// 把成员清单编码为组消息 body。序列化失败理论上不会发生（纯数据
/// 结构），兜底给空清单 JSON 而不是 panic。
pub fn group_manifest_json(items: &[GroupItem]) -> String {
    let m = GroupManifest {
        v: 1,
        items: items.to_vec(),
    };
    serde_json::to_string(&m).unwrap_or_else(|_| "{\"v\":1,\"items\":[]}".to_string())
}

/// 解析组消息 body 的清单；格式不对时返回空清单（查看器/气泡按空组
/// 降级展示，不许让一条坏数据把消息列表带崩）。
pub fn parse_group_manifest(body: &str) -> Vec<GroupItem> {
    serde_json::from_str::<GroupManifest>(body)
        .map(|m| m.items)
        .unwrap_or_default()
}

/// 消息状态。
#[derive(Debug, Clone, Copy, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "lowercase")]
pub enum MessageStatus {
    Sending,
    Sent,
    Delivered,
    Received,
    Failed,
    /// 传输被取消（接收侧消息专用）：取消不是发送失败，界面不许
    /// 渲染「发送失败」与重发入口（QA 239）。
    Cancelled,
}

/// 一条消息。定位链路只认 `id`，标签/收藏/搜索结果都回指到它。
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct Message {
    pub id: String,
    pub conversation_id: String,
    pub sender: Sender,
    pub kind: MessageKind,
    pub body: String,
    pub file_id: Option<String>,
    pub reply_to: Option<String>,
    pub status: MessageStatus,
    pub created_at: i64,
    /// 本机落库序号（messages 表 rowid）：显示顺序的唯一依据（2026-11-20 v2.5.1）。
    /// created_at 是发送方墙钟，双机时钟不一致时按它排序必然乱序；seq 是本机
    /// 入账的单调序号，发送与接收都按入账先后，永不被墙钟污染。
    /// 0 = 尚未落库（构造后、insert 前）；insert_message 返回并由调用方回填。
    #[serde(default)]
    pub seq: i64,
    /// 彩签分类颜色（0..=8，v1.4.1 由存储层 LEFT JOIN message_category 一次带回，消灭 N+1 IPC）。
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub category_color: Option<u8>,
    /// 彩签分类备注（v1.4.1 同上，随消息体一起返回）。
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub category_note: Option<String>,
}

/// 围绕目标消息的定位窗口（v1.4.1）：突破 2000 条冷定位上限，按目标 rowid 只拉窗口行。
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct MessageWindow {
    pub messages: Vec<Message>,
    pub target_index: usize,
    pub has_more: bool,
    pub has_newer: bool,
}

/// 会话日期点列锚点（v1.4.1）：轻量返回每个自然日首条消息，避免为建日期栏拉取全量正文。
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct DayAnchor {
    pub ts: i64,
    pub mid: String,
}

/// 文件元信息。
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct FileMeta {
    pub id: String,
    pub name: String,
    pub size: u64,
    pub sha256: String,
    pub path: String,
    pub mime: Option<String>,
}

/// 消息标记类型（收藏/置顶走统一模型；标签走多对多关联）。
#[derive(Debug, Clone, Copy, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "lowercase")]
pub enum MarkKind {
    Favorite,
    Pin,
}

impl MarkKind {
    pub fn as_str(&self) -> &'static str {
        match self {
            MarkKind::Favorite => "favorite",
            MarkKind::Pin => "pin",
        }
    }
}

/// 标签（带全库消息计数，供标签总览页使用）。
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct Tag {
    pub id: i64,
    pub name: String,
    pub color: i64,
    pub count: i64,
}

/// 彩签分类（v2.2 起的新模型）：颜色即分类——9 个颜色（0–8）各是一个分类，
/// 每个分类可命名，一条消息至多归入一个分类。颜色序号与调色板一一对应：
/// 0 灰、1 红、2 橙、3 黄、4 绿、5 青、6 蓝、7 紫、8 粉。
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct Category {
    pub color: i64,
    pub name: String,
    pub count: i64,
}

/// 彩签分类的默认名（未命名时按颜色显示）。
pub fn category_default_name(color: i64) -> &'static str {
    match color {
        0 => "灰色",
        1 => "红色",
        2 => "橙色",
        3 => "黄色",
        4 => "绿色",
        5 => "青色",
        6 => "蓝色",
        7 => "紫色",
        8 => "粉色",
        _ => "未命名",
    }
}

/// 一条消息的彩签归属：分类颜色 + 可选备注（备注优先于分类名展示）。
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct MessageCategory {
    pub color: i64,
    pub note: Option<String>,
}

/// 某分类下的一条消息及其备注（彩签悬停列表与总览抽屉用）。
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct CategorizedMessage {
    pub message: Message,
    pub note: Option<String>,
}

/// 字节区间集合工具：断点续传用它计算已收区间与缺失区间。
/// 区间为左闭右开 [start, end)。
pub type Ranges = Vec<(u64, u64)>;

/// 合并重叠/相邻区间并排序。
pub fn merge_ranges(mut ranges: Ranges) -> Ranges {
    ranges.retain(|(s, e)| e > s);
    ranges.sort_unstable();
    let mut out: Ranges = Vec::with_capacity(ranges.len());
    for (s, e) in ranges {
        if let Some(last) = out.last_mut() {
            if s <= last.1 {
                last.1 = last.1.max(e);
                continue;
            }
        }
        out.push((s, e));
    }
    out
}

/// 计算 [0, total) 中尚未覆盖的缺失区间。
pub fn missing_ranges(received: &Ranges, total: u64) -> Ranges {
    let merged = merge_ranges(received.clone());
    let mut out = Vec::new();
    let mut cursor = 0u64;
    for (s, e) in merged {
        if s > cursor {
            out.push((cursor, s.min(total)));
        }
        cursor = cursor.max(e);
        if cursor >= total {
            return out;
        }
    }
    if cursor < total {
        out.push((cursor, total));
    }
    out
}

/// 已收字节数。
pub fn covered_bytes(received: &Ranges) -> u64 {
    merge_ranges(received.clone())
        .iter()
        .map(|(s, e)| e - s)
        .sum()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn 机器绑定设备id确定性与格式() {
        let guid = "3f2504e0-4f89-11d3-9a0c-0305e82c3301"; // 形态如 Windows MachineGuid
        let a = machine_bound_device_id(guid);
        // 确定性：同输入同输出；空白/大小写差异不影响（规范化）
        assert_eq!(a, machine_bound_device_id(guid));
        assert_eq!(
            a,
            machine_bound_device_id("  3F2504E0-4F89-11D3-9A0C-0305E82C3301\n")
        );
        // 不同机器标识得出不同 ID
        assert_ne!(
            a,
            machine_bound_device_id("7c9e6679-7425-40de-944d-e07fc1f90ae7")
        );
        assert_ne!(
            a,
            machine_bound_device_id("0123456789abcdef0123456789abcdef")
        );
        // UUID 格式合法：36 字符、连字符位置、版本位 5、变体位 8/9/a/b，
        // 且能被 uuid 解析、与连接码公式衔接（6 位数字）
        assert_eq!(a.len(), 36);
        let chars: Vec<char> = a.chars().collect();
        for i in [8, 13, 18, 23] {
            assert_eq!(chars[i], '-', "连字符应在 {i} 位：{a}");
        }
        assert_eq!(chars[14], '5', "版本位应为 5：{a}");
        assert!(
            ['8', '9', 'a', 'b'].contains(&chars[19]),
            "变体位应为 8/9/a/b：{a}"
        );
        assert!(uuid::Uuid::parse_str(&a).is_ok());
        assert_eq!(connection_code(&a).len(), 6);
    }

    #[test]
    fn 连接码是稳定的六位数字() {
        let a = connection_code("device-abc");
        assert_eq!(a.len(), 6);
        assert!(a.chars().all(|c| c.is_ascii_digit()));
        assert_eq!(a, connection_code("device-abc"));
        assert_ne!(a, connection_code("device-xyz"));
        assert_eq!(format_code(&a).len(), 7);
    }

    #[test]
    fn 区间合并与缺失计算() {
        let recv = vec![(0, 100), (50, 150), (300, 400)];
        assert_eq!(covered_bytes(&recv), 250);
        assert_eq!(missing_ranges(&recv, 500), vec![(150, 300), (400, 500)]);
        assert_eq!(
            missing_ranges(&vec![(0, 500)], 500),
            Vec::<(u64, u64)>::new()
        );
        assert_eq!(missing_ranges(&vec![], 10), vec![(0, 10)]);
    }

    #[test]
    fn 图片组清单往返与坏数据降级() {
        let items = vec![
            GroupItem {
                msg_id: "m1".into(),
                file_id: "f1".into(),
                name: "甲.jpg".into(),
                size: 10,
                sha256: "aa".into(),
                idx: 0,
            },
            GroupItem {
                msg_id: "m2".into(),
                file_id: "f2".into(),
                name: "b.png".into(),
                size: 20,
                sha256: "bb".into(),
                idx: 1,
            },
        ];
        let body = group_manifest_json(&items);
        assert_eq!(parse_group_manifest(&body), items);
        // 坏数据/空清单一律降级为空，不 panic
        assert!(parse_group_manifest("not json").is_empty());
        assert!(parse_group_manifest("").is_empty());
        assert!(parse_group_manifest("{}").is_empty());
        // MessageKind 序列化口径与存储层一致
        assert_eq!(
            serde_json::to_string(&MessageKind::ImageGroup).unwrap(),
            "\"imagegroup\""
        );
    }
}
