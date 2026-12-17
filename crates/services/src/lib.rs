//! 应用服务层：把协议、传输、存储、AI 编排成一个可用的节点（Node）。
//! 桌面端（Tauri）与演示 CLI 都只调用这一层，不直接碰底层 crate。

pub mod log;
mod machine_id;
pub use log::{log_line, log_verbose};

use bluelink_ai::{AiClient, AiConfig, CancelToken, ChatMessage, RichMessage};
use bluelink_domain::*;
use bluelink_protocol::{
    ClipboardImage, Control, FileChunk, Frame, GroupRef, CHUNK_SIZE, COMP_NONE, COMP_ZLIB_LEGACY,
    COMP_ZSTD,
};
use bluelink_storage::Storage;
use bluelink_transport::Conn;
use sha2::{Digest, Sha256};
use std::collections::{HashMap, HashSet};
use std::io::{Read, Seek, SeekFrom, Write};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::Arc;
use thiserror::Error;
use tokio::sync::{broadcast, oneshot, Mutex};

#[derive(Debug, Error)]
pub enum ServiceError {
    #[error("存储错误：{0}")]
    Storage(#[from] bluelink_storage::StorageError),
    #[error("传输错误：{0}")]
    Transport(#[from] bluelink_transport::TransportError),
    #[error("IO 错误：{0}")]
    Io(#[from] std::io::Error),
    #[error("尚未连接对方设备")]
    NotConnected,
    #[error("连接码不正确")]
    BadCode,
    #[error("对方拒绝了连接")]
    Rejected,
    #[error("{0}")]
    Ai(#[from] bluelink_ai::AiError),
    #[error("{0}")]
    Other(String),
}

/// 服务层事件（Tauri 层订阅后转发给前端，事件名与详细设计第三章对应）。
#[derive(Debug, Clone)]
pub enum Event {
    ConnectionChanged {
        connected: bool,
        peer_name: Option<String>,
        /// ㉛ 落点规则的数据面：连上的对端设备 id 与其会话 id，前端据此
        /// 在连接成功后打开「实际连上的那个对端」的会话。
        peer_device_id: Option<String>,
        conversation_id: Option<String>,
    },
    MessageNew(Message),
    /// 已有消息的内容发生变化（图片组接收端逐张追加清单时用）：
    /// 前端按 id 找到已渲染行并重建该行，位置（seq）不变。
    MessageUpdated(Message),
    MessageStatus {
        id: String,
        status: MessageStatus,
    },
    TransferProgress {
        transfer_id: String,
        msg_id: String,
        received: u64,
        total: u64,
    },
    TransferState {
        transfer_id: String,
        state: String,
        /// 评审补强：状态事件自带 msg_id，前端记账不再依赖 progress
        /// 事件先行到达才能绑气泡（无进度先行的取消/失败也能落定）。
        msg_id: String,
    },
    AiChunk {
        conversation_id: String,
        delta: String,
    },
    AiDone {
        conversation_id: String,
        message: Message,
    },
    AiError {
        conversation_id: String,
        error: String,
    },
    PeerTyping(bool),
    /// 剪贴板同步状态变化（本机开关/对方开关/连接状态任一变化时发，前端据此刷新状态文案）。
    ClipboardState {
        local: bool,
        peer: bool,
        connected: bool,
    },
    /// 刚把对方的一份剪贴板内容写入本机（kind 为 "text" 或 "image"）。
    ClipboardSynced {
        kind: String,
    },
    /// 思考模式开关没生效（v2.6.1）：请求带了开关，但实际执行一侧的上游
    /// 接口不支持 thinking 参数——前端在回答区给一次性小字提示，不许假装开了。
    AiThinkingNote,
    /// 自动重连状态（v2.6.2，派生自 #11）：意外断线后自动重连期间
    /// 发出，前端据此明示「重连中」。state: trying（第 attempt 次尝试）/
    /// connected（已恢复）/ gave_up（总时限到、停手）。
    ReconnectState {
        peer_name: String,
        attempt: u32,
        state: String,
    },
    /// 中继更新的安装包已收齐并通过传输层哈希校验、落入更新暂存
    /// 目录（中继更新功能起）：应用层据此做签名校验并走安装确认。
    /// 注意：此事件只证明字节完整，签名未验——绝不可跳过验签直接装。
    UpdatePackageReady {
        transfer_id: String,
        path: String,
        name: String,
        size: u64,
    },
}

/// 中继更新查到的最新版信息（对端代取 latest.json 后回传）：版本号、
/// 更新说明原文与本平台安装包的签名（收包后验签用）。
#[derive(Debug, Clone, serde::Serialize)]
pub struct RelayUpdateInfo {
    pub version: String,
    pub notes: String,
    pub signature: String,
}

/// 中继取包等待者的应答：（对端本次取包实际所据的版本, 签名）。
type UpdateFetchReply = Result<(Option<String>, Option<String>), String>;

/// 边下边传的水位快照：流水线下载任务持续推进，发送侧据此等数据。
#[derive(Clone, Default)]
struct GateSnap {
    /// 已落盘、可发送的字节数（水位）
    ready: u64,
    /// 下载流已结束（成败看 error）
    done: bool,
    /// 下载失败原因
    error: Option<String>,
    /// 下载任务边下边算出的整包校验和（收尾成功时才有）：发送侧在
    /// 发 FileDone 前取回、随帧迟到交付给接收方（要约时它还不存在）
    sha256: Option<String>,
}

/// 边下边传的水位门：发送每一片前先等水位越过该片末尾，下载与
/// 蓝牙回传由此重叠。用 watch 通道承载快照——changed() 自带「先
/// 登记再等待」语义，不会丢唤醒；发送侧同一时刻只有一个等待者
/// （run_file_transfer 的发送循环是串行的），Mutex 只是借用通道。
/// 契约（评审注记）：wait_ready 与 wait_done 靠这把锁串行化，只许
/// 同一时刻一个等待者——当前调用方（发送循环收尾后才 wait_done）
/// 天然满足；将来若改成并发等待，必须先换通知机制再动。
struct FetchGate {
    rx: tokio::sync::Mutex<tokio::sync::watch::Receiver<GateSnap>>,
}

impl FetchGate {
    /// 等水位越过 upto（即 [0, upto) 全部落盘可读）；下载失败或
    /// 提前结束（落盘数到不了 upto）返回 Err，发送侧据此停发收尾。
    async fn wait_ready(&self, upto: u64) -> Result<(), String> {
        let mut rx = self.rx.lock().await;
        loop {
            {
                let s = rx.borrow();
                if let Some(e) = &s.error {
                    return Err(format!("下载更新包失败：{e}"));
                }
                if s.ready >= upto {
                    return Ok(());
                }
                if s.done {
                    return Err(format!(
                        "下载更新包提前结束（已下 {} 字节，未及所需 {upto} 字节）",
                        s.ready
                    ));
                }
            }
            if rx.changed().await.is_err() {
                return Err("下载更新包已中止".into());
            }
        }
    }

    /// 等下载收尾并取回整包校验和；下载失败/中止返回 Err（发送侧
    /// 据此不带校验和发 FileDone，接收方待定校验和等不到值、判失败）。
    async fn wait_done(&self) -> Result<String, String> {
        let mut rx = self.rx.lock().await;
        loop {
            {
                let s = rx.borrow();
                if let Some(e) = &s.error {
                    return Err(format!("下载更新包失败：{e}"));
                }
                if s.done {
                    return s
                        .sha256
                        .clone()
                        .ok_or_else(|| "下载已结束但无校验和".to_string());
                }
            }
            if rx.changed().await.is_err() {
                return Err("下载更新包已中止".into());
            }
        }
    }
}

/// 冻结时长估计（QA 306 立项，QA 311 改墙钟跳变口径，纯逻辑）：
/// 两次采样间墙钟实际走的时长减名义采样间隔，差 ≥60 秒判定为
/// 进程刚经历冻结（现代待机 DAM 停掉进程线程、解冻后墙钟多走数
/// 分钟）并返回差值（重连限时顺延量）；差不足阈值（正常运行/时钟
/// 微调）返回零。QA 306 旧口径「墙钟减单调钟」在 S0 现代待机下失明：
/// 单调钟照常走、差值恒约 0（12-15 双机冻结 22/50 分钟零触发）。
/// 墙钟往回跳时 elapsed 报错由调用方以零兜底，这里只处理非负差。
fn freeze_gap(
    wall_elapsed: std::time::Duration,
    expected: std::time::Duration,
) -> std::time::Duration {
    wall_elapsed
        .checked_sub(expected)
        .filter(|gap| *gap >= std::time::Duration::from_secs(60))
        .unwrap_or_default()
}

/// 自动重连目标：一次成功出站连接留下的回拨信息（route 是应用层
/// 的拨号路线，如 "bt:ble:<扫描id>" 或 "tcp:<addr>"，服务层不解读、
/// 只原样交给注册进来的拨号器；code 为对端连接码，由设备 ID 派生）。
#[derive(Debug, Clone)]
pub struct ReconnectTarget {
    pub peer_id: String,
    pub name: String,
    pub code: String,
    pub route: String,
}

/// 应用层注册的拨号器：按 route 重新拨号并 attach，成功返回 Ok。
/// gen 为重连代号，拨号器应在 attach 前用 reconnect_should_continue
/// 核对（用户中途主动断开/新连接建立都会让代号失效）。
/// 会话结束的性质（v2.6.2）：决定断开后是否触发自动重连——
/// 只有 Fault（链路结束/心跳判死/发送失败等意外中断）才重连；
/// User（用户主动断开）绝不触发；Replaced（被新连接替换）也不触发；
/// PeerGoodbye（对方发来 Goodbye 告别帧后断开，v2.6.6 #17）与 User
/// 同规：对方是人主动断的，绝不许自动连回去打扰。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum SessionEnd {
    User,
    Replaced,
    Fault,
    PeerGoodbye,
}

pub type ReconnectDialer = std::sync::Arc<
    dyn Fn(
            Arc<Node>,
            ReconnectTarget,
            u64,
        )
            -> std::pin::Pin<Box<dyn std::future::Future<Output = Result<(), String>> + Send>>
        + Send
        + Sync,
>;

/// AI 来源：Auto = 本机优先、否则经对端转发；Local = 只用本机配置；Peer = 只用连接设备的 AI。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum AiSource {
    Auto,
    Local,
    Peer,
}

impl AiSource {
    /// 解析前端传来的来源字符串（default/auto 归 Auto）。
    pub fn parse(s: &str) -> AiSource {
        match s {
            "local" => AiSource::Local,
            "peer" => AiSource::Peer,
            _ => AiSource::Auto,
        }
    }
}

/// 设置页存储区数据（聊天记录/接收文件/缓存占用）。
#[derive(Debug, Clone, Copy)]
pub struct StorageStats {
    pub chat_count: i64,
    pub chat_bytes: i64,
    pub files_bytes: u64,
    pub files_count: u64,
    pub cache_bytes: u64,
}

/// 一条文件消息对应的本地文件信息。
#[derive(Debug, Clone)]
pub struct MessageFileInfo {
    pub name: String,
    pub size: u64,
    pub path: Option<String>,
    pub exists: bool,
}

/// 「打开文件」的处置分类（v2.6.2，#9 安全定版）：打开一律是**查看**
/// 语义，绝不允许点一下就把脚本/程序跑起来。老版一律走系统默认
/// 打开，Windows 上 .py 的默认 verb 就是解释器执行——超 10MB 的
/// 脚本点「打开」被直接运行（v2.6.1 验后 #9 实锤）。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum OpenClass {
    /// 文本/代码/脚本：内置查看器（只看不跑，任意大小降级打开）。
    Viewer,
    /// 二进制可执行类：只在文件夹中显示，永不系统打开。
    Reveal,
    /// 其余文档/媒体类：系统默认程序打开（查看语义成立的格式）。
    System,
}

/// 按扩展名分类（小写比较）。处置对照表同步写在发布说明里。
pub fn classify_open(name: &str) -> OpenClass {
    let ext = name
        .rsplit('.')
        .next()
        .filter(|e| !e.is_empty() && !e.contains('/'))
        .unwrap_or("")
        .to_ascii_lowercase();
    // 文本/代码/脚本（含 bat/cmd/ps1/sh 等脚本）：查看器只读渲染
    const TEXT_EXTS: &[&str] = &[
        "txt",
        "log",
        "md",
        "markdown",
        "rs",
        "py",
        "js",
        "ts",
        "tsx",
        "jsx",
        "java",
        "c",
        "h",
        "cpp",
        "hpp",
        "cc",
        "cs",
        "go",
        "rb",
        "pl",
        "php",
        "lua",
        "swift",
        "kt",
        "scala",
        "sh",
        "bash",
        "zsh",
        "bat",
        "cmd",
        "ps1",
        "psm1",
        "vbs",
        "sql",
        "ms",
        "json",
        "jsonl",
        "toml",
        "yaml",
        "yml",
        "xml",
        "html",
        "htm",
        "css",
        "scss",
        "vue",
        "ini",
        "cfg",
        "conf",
        "csv",
        "tsv",
        "env",
        "gitignore",
        "dockerfile",
        "makefile",
        "gradle",
        "properties",
        "r",
        "m",
        "mm",
        "asm",
        "s",
        "dart",
        "ex",
        "exs",
        "erl",
        "hs",
        "clj",
        "groovy",
    ];
    // 二进制可执行/安装包/快捷方式：只定位显示，永不打开
    const EXEC_EXTS: &[&str] = &[
        "exe", "msi", "com", "scr", "cpl", "dll", "sys", "drv", "ocx", "jar", "apk", "ipa", "dmg",
        "pkg", "deb", "rpm", "appimage", "run", "bin", "lnk", "url", "app", "gadget", "msc", "reg",
        "jse", "wsf", "wsh", "vbe", "pif",
    ];
    // 无扩展名但众所周知的文本文件（评审补强）：rsplit 对无点名返回
    // 整个文件名，Dockerfile/Makefile 本就在 TEXT_EXTS 里；点文件与
    // 说明文件在此兜底，免得落进 System 被系统打开。
    const PLAIN_TEXT_NAMES: &[&str] = &[
        ".bashrc",
        ".zshrc",
        ".profile",
        ".gitignore",
        ".gitattributes",
        ".editorconfig",
        "license",
        "readme",
        "changelog",
        "authors",
        "todo",
    ];
    let base = name.rsplit(['/', '\\']).next().unwrap_or(name);
    if PLAIN_TEXT_NAMES.contains(&base.to_ascii_lowercase().as_str()) {
        return OpenClass::Viewer;
    }
    if TEXT_EXTS.contains(&ext.as_str()) {
        OpenClass::Viewer
    } else if EXEC_EXTS.contains(&ext.as_str()) {
        OpenClass::Reveal
    } else {
        OpenClass::System
    }
}

/// 打开文件的实际结果：调用方据此决定是走内置查看器还是已处理完。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum OpenOutcome {
    /// 应由内置查看器打开（命令层转告前端）。
    Viewer,
    /// 已处理（系统打开或文件夹定位）。
    Done,
}

/// 打开文件（#9 定版）：文本/脚本 → 返回 Viewer 交内置查看器；
/// 可执行类 → 只在文件夹中定位；其余 → 系统默认程序。
/// 任何路径下都不会以默认 verb 打开脚本/可执行文件。
pub fn open_file(path: &Path) -> Result<OpenOutcome, ServiceError> {
    let name = path
        .file_name()
        .map(|n| n.to_string_lossy().to_string())
        .unwrap_or_default();
    match classify_open(&name) {
        OpenClass::Viewer => Ok(OpenOutcome::Viewer),
        OpenClass::Reveal => {
            reveal_file(path)?;
            Ok(OpenOutcome::Done)
        }
        OpenClass::System => {
            open_with_system(path)?;
            Ok(OpenOutcome::Done)
        }
    }
}

/// 用系统默认程序打开（仅供 classify_open 判为 System 的文件与网址）。
fn open_with_system(path: &Path) -> Result<(), ServiceError> {
    #[cfg(target_os = "windows")]
    let mut cmd = {
        let mut c = std::process::Command::new("explorer");
        c.arg(path);
        c
    };
    #[cfg(target_os = "macos")]
    let mut cmd = {
        let mut c = std::process::Command::new("open");
        c.arg(path);
        c
    };
    #[cfg(all(unix, not(target_os = "macos")))]
    let mut cmd = {
        let mut c = std::process::Command::new("xdg-open");
        c.arg(path);
        c
    };
    cmd.spawn()?;
    Ok(())
}

/// 用系统默认浏览器打开网址（设置页「项目」地址点击用）。
/// 只放行 http/https，防前端误传本地路径或协议被当成文件打开。
pub fn open_url(url: &str) -> Result<(), ServiceError> {
    if !(url.starts_with("https://") || url.starts_with("http://")) {
        return Err(ServiceError::Other("只允许打开 http/https 网址".into()));
    }
    open_with_system(std::path::Path::new(url))
}

/// 在系统文件管理器中定位文件（文件菜单「打开文件位置」）。
pub fn reveal_file(path: &Path) -> Result<(), ServiceError> {
    // 各平台定位文件的方式不同，统一收成一个结果返回（不用 return，避免平台分支触发 needless_return）
    #[cfg(target_os = "windows")]
    let result = {
        // explorer 对 /select 的成功返回码也不稳定，只负责拉起进程
        let _ = std::process::Command::new("explorer")
            .arg(format!("/select,{}", path.display()))
            .spawn()?;
        Ok(())
    };
    #[cfg(target_os = "macos")]
    let result = {
        std::process::Command::new("open")
            .arg("-R")
            .arg(path)
            .spawn()?;
        Ok(())
    };
    #[cfg(all(unix, not(target_os = "macos")))]
    let result = {
        let dir = path.parent().unwrap_or(path);
        std::process::Command::new("xdg-open").arg(dir).spawn()?;
        Ok(())
    };
    result
}

/// 粘贴/发送准备路径上剪贴板读取的总时长上限：剪贴板被其他程序长
/// 时间占用、或内容所有者对延迟渲染迟迟不响应时，系统读取调用会
/// 无限期阻塞——用户实测长文本「发送中」十几分钟、文件真正传输只
/// 用 698ms，卡的就是这一步（诊断见 goal hidden_files 的
/// clipboard-lock-diagnosis-2026-11-25）。这条路径上的读取一律设
/// 截止：超时/被占用即降级，绝不无限等待。
pub const CLIPBOARD_READ_BUDGET: std::time::Duration = std::time::Duration::from_millis(500);

/// 在独立线程里执行闭包并设总时长上限：超时返回 None，调用方降级。
/// 卡住的线程留在系统调用里自生自灭——它只持有自己新建的短句柄、
/// 不碰 Node 的长驻句柄与任何共享锁，拖不垮其他路径；这类线程只
/// 由用户粘贴操作触发（每次至多一条），不会累积失控。
pub fn call_with_deadline<T: Send + 'static>(
    budget: std::time::Duration,
    f: impl FnOnce() -> T + Send + 'static,
) -> Option<T> {
    let (tx, rx) = std::sync::mpsc::channel();
    std::thread::spawn(move || {
        let _ = tx.send(f());
    });
    rx.recv_timeout(budget).ok()
}

/// 一次带截止的剪贴板图片读取结果：拿到图 / 确实没有图 / 降级
/// （超时或被占用——调用方按「没有图片」走，但必须留痕定责）。
enum ClipImageRead {
    Image(arboard::ImageData<'static>),
    None,
    Degraded(&'static str),
}

/// 用独立短句柄在截止内读一次剪贴板图片（粘贴路径专用：不碰 Node
/// 长驻句柄与 clip_handle 锁，剪贴板锁死时也不会排队等待）。
fn read_clipboard_image_bounded() -> ClipImageRead {
    match call_with_deadline(CLIPBOARD_READ_BUDGET, || {
        let mut cb = match arboard::Clipboard::new() {
            Ok(c) => c,
            Err(_) => return ClipImageRead::None,
        };
        match cb.get_image() {
            Ok(img) => ClipImageRead::Image(img),
            Err(arboard::Error::ClipboardOccupied) => {
                ClipImageRead::Degraded("剪贴板被其他程序占用")
            }
            Err(_) => ClipImageRead::None,
        }
    }) {
        Some(r) => r,
        None => ClipImageRead::Degraded("读取超时（剪贴板无响应）"),
    }
}

/// 一次性读系统剪贴板里的原始图像，编码为 PNG 字节返回（输入框粘贴
/// 的图像回落路线）：截图、画图/浏览器里复制的图片在剪贴板里只有
/// 位图数据、没有文件形态，前端 WebView 的 DataTransfer 在部分平台
/// （Windows/WebView2 实测）只给一个取不到数据的 file 占位，靠它
/// 拿不到图——权威来源与文件列表同口径：直接读系统剪贴板。
/// 没有图片、剪贴板被占用或平台读不到 → Ok(None)，不算失败：
/// 它只是文件路线之后的回落，两条都没有才由前端提示。
/// 与 clip_read_with 不同，这里是短命句柄「只读一次」：X11 上读
/// 选择内容不依赖本进程持有，读完即放，不碰 Node 的长驻句柄；
/// 读取本身带 500ms 截止（见 CLIPBOARD_READ_BUDGET），被占用/
/// 超时降级为「没有图片」并打 essential 日志，绝不拖住粘贴。
pub fn clipboard_image_png() -> Result<Option<Vec<u8>>, ServiceError> {
    let img = match read_clipboard_image_bounded() {
        ClipImageRead::Image(i) => i,
        ClipImageRead::None => return Ok(None),
        ClipImageRead::Degraded(why) => {
            log::log_line(
                "clipboard",
                &format!("粘贴读取剪贴板图片降级：{why}，按没有图片处理（文字粘贴不受影响）"),
            );
            return Ok(None);
        }
    };
    let rgba =
        image::RgbaImage::from_raw(img.width as u32, img.height as u32, img.bytes.into_owned())
            .ok_or_else(|| ServiceError::Other("剪贴板图片尺寸异常".into()))?;
    let mut buf = std::io::Cursor::new(Vec::new());
    image::DynamicImage::ImageRgba8(rgba)
        .write_to(&mut buf, image::ImageFormat::Png)
        .map_err(|e| ServiceError::Other(format!("图片编码失败：{e}")))?;
    Ok(Some(buf.into_inner()))
}

/// 剪贴板里是否有图片（只查存在性，不解码、不编码、不落盘）：供 AI 框
/// 粘贴图片时补判。旧命令曾复用 clipboard_image_png 的完整 PNG 编码，
/// 只为判存在性白白编一次大图（第三方评审）；这里只读一次 get_image
/// 的成败，图大也不编码。读取带 500ms 截止：被占用/超时降级为
/// 「没有图片」并打 essential 日志，绝不拖住粘贴。
pub fn clipboard_has_image() -> Result<bool, ServiceError> {
    match read_clipboard_image_bounded() {
        ClipImageRead::Image(_) => Ok(true),
        ClipImageRead::None => Ok(false),
        ClipImageRead::Degraded(why) => {
            log::log_line(
                "clipboard",
                &format!("粘贴探测剪贴板图片降级：{why}，按没有图片处理"),
            );
            Ok(false)
        }
    }
}

/// 当前分片压缩算法名（发送完成日志用；与协议层压缩标志对应）。
const COMPRESSION_LABEL: &str = "zstd";
/// zstd 压缩级别：3 级是速度/压缩率的平衡点（空中带宽才是瓶颈，
/// 不用高级别拖慢 CPU）。
const ZSTD_LEVEL: i32 = 3;

/// 已知压缩格式（这些扩展名的分片直传，不再压缩）。
const KNOWN_COMPRESSED: &[&str] = &[
    "zip", "7z", "rar", "gz", "bz2", "xz", "jpg", "jpeg", "png", "gif", "webp", "mp4", "mkv",
    "mp3", "aac", "pdf", "docx", "xlsx", "pptx",
];

/// 计算文件的 SHA-256（流式读取，不把整文件读入内存）。
pub fn sha256_file(path: &Path) -> Result<String, ServiceError> {
    let mut f = std::fs::File::open(path)?;
    let mut h = Sha256::new();
    let mut buf = vec![0u8; 1024 * 1024];
    loop {
        let n = f.read(&mut buf)?;
        if n == 0 {
            break;
        }
        h.update(&buf[..n]);
    }
    Ok(format!("{:x}", h.finalize()))
}

/// 落盘移动：同盘 rename 优先；rename 失败（典型是跨盘——更新
/// 暂存目录与下载目录常不在一个盘，Windows 裸 rename 必报
/// os error 17，v1.0.7 真机实证中继更新包三轮全灭于此）退化为
/// 复制+删源。复制也失败才把错误抛回去（源文件未动）。
fn move_file_land(src: &Path, dst: &Path) -> std::io::Result<()> {
    match std::fs::rename(src, dst) {
        Ok(()) => Ok(()),
        Err(e) => {
            // 只对跨盘（Windows os error 17）退化复制：权限、路径
            // 不存在等错误照实上报，别让复制的错误盖掉真因（评审 #1）。
            if e.kind() != std::io::ErrorKind::CrossesDevices && e.raw_os_error() != Some(17) {
                return Err(e);
            }
            // 先复制到目标旁的临时文件再同盘 rename 就位：复制中途
            // 失败只留临时半成品，绝不把 dst 截断成半个文件。
            let tmp = PathBuf::from(format!("{}.land-tmp", dst.display()));
            if let Err(ce) = std::fs::copy(src, &tmp).and_then(|_| std::fs::rename(&tmp, dst)) {
                let _ = std::fs::remove_file(&tmp);
                return Err(ce);
            }
            // 字节已在目标处，删源失败（被占用等）不算落盘失败：
            // 残留的 .part 由缓存清理兜底，仅记一行便于排查。
            if let Err(re) = std::fs::remove_file(src) {
                log::log_line(
                    "files",
                    &format!("落盘后删半成品失败（不影响落盘结论）：{re}"),
                );
            }
            Ok(())
        }
    }
}

/// 由文件哈希与对端设备派生稳定的传输 ID：同一文件重发时复用，实现断点续传。
/// FileVerify 等待结果：（校验是否通过, 对端给的失败原因）。
type VerifyOutcome = (bool, Option<String>);

/// run_file_transfer 的结果：Done=走完校验（ok 为校验结论，附空中
/// 字节/是否压缩/起始时刻供日志），Cancelled=被取消（收尾已在内部完成）。
enum TransferRun {
    Done {
        ok: bool,
        /// 对端落盘失败（字节完整、哈希相符）：仅 !ok 时有意义。
        save_failed: bool,
        wire_bytes: u64,
        used_compression: bool,
        started: std::time::Instant,
    },
    Cancelled {
        /// 取消起因：true = 对端取消（QA 240 起因随返回值传递，
        /// 不再经全局集合中转，避免单文件路径无人消费而残留）
        peer: bool,
    },
}

/// 已备好的待发文件（消息已落库上屏、尚未开传）：complete_file_send
/// 的产物，send_file / send_files_batch 据此跑传输并收尾。
struct PreparedFileSend {
    msg_id: String,
    name: String,
    size: u64,
    sha: String,
    transfer_id: String,
    path: PathBuf,
}

/// 已宣布的待发文件（QA 267 气泡先行）：消息与文件记录已落库、
/// MessageNew 已上屏，哈希还在后台任务里算——complete_file_send
/// 拿到哈希、回写记录并派生传输 ID 后才成为 PreparedFileSend。
/// 文件记录先以空哈希落库：哈希窗口期内气泡被点开（file_info/
/// 改名/预览）也查得到记录，不会报缺失。
struct AnnouncedFileSend {
    msg_id: String,
    file_id: String,
    name: String,
    size: u64,
    path: PathBuf,
    /// 后台哈希任务：产出（哈希，耗时毫秒）。
    hash_task: tokio::task::JoinHandle<Result<(String, u128), ServiceError>>,
}

pub fn derive_transfer_id(file_sha: &str, peer_id: &str) -> String {
    let d = Sha256::digest(format!("{file_sha}:{peer_id}").as_bytes());
    format!(
        "{:02x}{:02x}{:02x}{:02x}-{:02x}{:02x}-{:02x}{:02x}-{:02x}{:02x}-{:02x}{:02x}{:02x}{:02x}{:02x}{:02x}",
        d[0], d[1], d[2], d[3], d[4], d[5], d[6], d[7], d[8], d[9], d[10], d[11], d[12], d[13], d[14], d[15]
    )
}

/// 接收文件按日分夹（v2.6.5，#13）：接收完成的日期（UTC+8，与本应用
/// 既有日期口径一致，见 proxy_day_key）拼成 YYYY-MM-DD 子目录名。
/// days→年月日 用 Howard Hinnant 的 civil-from-days 算法，无需引日期库。
fn receive_date_dir_name(now: i64) -> String {
    let days = (now + 8 * 3600 * 1000).div_euclid(86_400_000);
    let z = days + 719_468;
    let era = z.div_euclid(146_097);
    let doe = z.rem_euclid(146_097);
    let yoe = (doe - doe / 1460 + doe / 36_524 - doe / 146_096) / 365;
    let y = yoe + era * 400;
    let doy = doe - (365 * yoe + yoe / 4 - yoe / 100);
    let mp = (5 * doy + 2) / 153;
    let d = doy - (153 * mp + 2) / 5 + 1;
    let m = if mp < 10 { mp + 3 } else { mp - 9 };
    let y = if m <= 2 { y + 1 } else { y };
    format!("{y:04}-{m:02}-{d:02}")
}

/// 校验对端传入的 transfer_id，仅允许安全字符（P0-1）：
/// 非空、长度 ≤128、只含 ASCII 字母数字/`-`/`_`。本机发出的
/// transfer_id 由 derive_transfer_id 生成（36 位小写十六进制
/// UUID 形），天然满足本规则；含 `../`、分隔符、超长者一律拒绝，
/// 绝不拿它拼落盘路径。
fn is_safe_transfer_id(id: &str) -> bool {
    !id.is_empty()
        && id.len() <= 128
        && id
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || b == b'-' || b == b'_')
}

/// Windows 保留设备名加 `_` 前缀（P0-1）：CON/PRN/AUX/NUL、
/// COM1–COM9、LPT1–LPT9，比较时取第一个 `.` 之前的词干、忽略
/// 大小写；带扩展名者同样处理（Windows 上 `CON.txt` 也是设备名）。
fn prefix_reserved_device_name(name: &str) -> String {
    const RESERVED: &[&str] = &[
        "CON", "PRN", "AUX", "NUL", "COM1", "COM2", "COM3", "COM4", "COM5", "COM6", "COM7", "COM8",
        "COM9", "LPT1", "LPT2", "LPT3", "LPT4", "LPT5", "LPT6", "LPT7", "LPT8", "LPT9",
    ];
    let stem = name.split('.').next().unwrap_or_default();
    if RESERVED.iter().any(|r| r.eq_ignore_ascii_case(stem)) {
        format!("_{name}")
    } else {
        name.to_string()
    }
}

/// 净化对端传入的文件名，只保留末段文件名（P0-1），收发/落盘
/// 统一复用：同时按 `/` 与 `\` 取最后一段（跨平台接收时 `\` 在
/// Linux 上不是分隔符，必须显式处理），再过 `Path::file_name()`；
/// 空串、`.`、`..` 一律拒绝；Windows 保留设备名加 `_` 前缀。
/// 合法中文名、空格、多级扩展名原样保留。
fn sanitize_received_filename(raw: &str) -> Result<String, ServiceError> {
    let last = raw.rsplit(['/', '\\']).next().unwrap_or_default();
    let name = Path::new(last)
        .file_name()
        .and_then(|s| s.to_str())
        .map(str::trim)
        .filter(|s| !s.is_empty() && *s != "." && *s != "..")
        .ok_or_else(|| ServiceError::Other(format!("非法文件名：{raw}")))?;
    Ok(prefix_reserved_device_name(name))
}

/// 单文件接收上限（P1-4）：对端谎报的 size 直接决定 `set_len`
/// 预占的稀疏文件大小，谎报几 TB 就能在接收方占出一个同等大小
/// 的空洞文件。10GB 已远超蓝牙聊天场景的合理单文件（EDR 约
/// 2Mbps，10GB 须连续传约 11 小时），超限视为异常对端、直接
/// 拒收。固定上限而不用磁盘剩余空间：仓内无剩余空间查询（须
/// 新增平台 FFI 或新依赖），且剩余空间在校验与落盘之间会变
/// （TOCTOU），固定值可确定性单测。更新包下载同款固定上限
/// 先例见 MAX_PKG_BYTES（200MB）。
const MAX_RECV_FILE_SIZE: u64 = 10 * 1024 * 1024 * 1024;

/// 对端报的文件大小是否在接收上限内（含上限本身）。
fn is_acceptable_file_size(size: u64) -> bool {
    size <= MAX_RECV_FILE_SIZE
}

/// 尝试压缩分片（zstd）：已知压缩格式或压不动时返回 None（直传）。
fn try_compress(data: &[u8], file_name: &str) -> Option<Vec<u8>> {
    let ext = Path::new(file_name).extension()?.to_str()?.to_lowercase();
    if KNOWN_COMPRESSED.contains(&ext.as_str()) {
        return None;
    }
    let out = zstd::bulk::compress(data, ZSTD_LEVEL).ok()?;
    if out.len() < data.len() {
        Some(out)
    } else {
        None
    }
}

/// 按压缩标志解压分片。旧版 zlib 标志与未知算法都明确报错、干净失败：
/// 半成品文件不会通过 FileVerify 的 SHA-256 校验，绝不写出坏文件。
fn decompress(data: &[u8], compression: u8) -> Result<Vec<u8>, ServiceError> {
    match compression {
        COMP_ZSTD => {
            use std::io::Read as _;
            let mut dec = zstd::stream::read::Decoder::new(data)
                .map_err(|e| ServiceError::Other(format!("zstd 解压失败：{e}")))?;
            // 解压安全上限按全版本最大分片（MAX_CHUNK_PLAINTEXT）
            // 算、再留一倍余量：与本机发送分片解耦，旧版本对端的
            // 256 KiB 分片不许被误判为解压炸弹（v1.0.7）。
            let mut out = Vec::new();
            (&mut dec)
                .take((bluelink_protocol::MAX_CHUNK_PLAINTEXT * 2) as u64)
                .read_to_end(&mut out)
                .map_err(|e| ServiceError::Other(format!("zstd 解压失败：{e}")))?;
            if out.len() > bluelink_protocol::MAX_CHUNK_PLAINTEXT {
                return Err(ServiceError::Other("分片解压后大小异常，已停止传输".into()));
            }
            Ok(out)
        }
        COMP_ZLIB_LEGACY => Err(ServiceError::Other(
            "对方版本较旧（使用旧版 zlib 压缩），请对方升级到 v2.5.2 以上后再传此类文件".into(),
        )),
        other => Err(ServiceError::Other(format!(
            "不认识的压缩算法（标志 {other}），已停止本次传输"
        ))),
    }
}

/// 无条件 zstd 压缩（剪贴板图片用；压不动时调用方自行回落直传）。
fn zstd_compress(data: &[u8]) -> Option<Vec<u8>> {
    zstd::bulk::compress(data, ZSTD_LEVEL).ok()
}

/// 剪贴板图片备料：zstd 压缩，压完不更小则直传原始 RGBA。
/// 返回实际发送的字节与压缩标志——大小上限按这份字节算。
fn clip_image_payload(rgba: Vec<u8>) -> (Vec<u8>, u8) {
    match zstd_compress(&rgba).filter(|c| c.len() < rgba.len()) {
        Some(c) => (c, COMP_ZSTD),
        None => (rgba, COMP_NONE),
    }
}

/// 剪贴板单份内容上限（2MB）：文字按字节数、图片按压缩后实际发送大小算，
/// 超限跳过同步并记日志（不打扰用户）。接收侧始终按这个硬顶验收，
/// 保证对端无论把发送上限设成多少都接得住；它同时是两个可调上限
/// 的钳制上限。
pub const CLIPBOARD_MAX_BYTES: usize = 2 * 1024 * 1024;

/// 同步上限的可调范围与默认（单位 KB）：自动/手动两个设置共用，
/// 分别存设置键 clip_auto_max_kb / clip_manual_max_kb（KB 整数串）。
const CLIP_MAX_MIN_KB: usize = 16;
const CLIP_MAX_MAX_KB: usize = CLIPBOARD_MAX_BYTES / 1024;
const CLIP_MAX_DEFAULT_KB: usize = 64;

/// 自动同步单份上限的默认值（64KB）：设置缺失/非法时的兜底。
pub const CLIPBOARD_AUTO_MAX_BYTES: usize = CLIP_MAX_DEFAULT_KB * 1024;

/// 上限设置值的钳制：0 与负数视为无效落默认，其余钳到可调范围。
fn clamp_clip_max_kb(n: i64) -> usize {
    if n <= 0 {
        CLIP_MAX_DEFAULT_KB
    } else {
        (n as usize).clamp(CLIP_MAX_MIN_KB, CLIP_MAX_MAX_KB)
    }
}

/// 解析设置库里的上限字符串：解析不了（缺失/空/非数字）落默认。
fn parse_clip_max_kb(raw: Option<&str>) -> usize {
    match raw.and_then(|s| s.trim().parse::<i64>().ok()) {
        Some(n) => clamp_clip_max_kb(n),
        None => CLIP_MAX_DEFAULT_KB,
    }
}

/// 大小门：线上字节数超过给定上限即超限（自动/手动路径共用，
/// 上限由各自的运行时设置给出）。
fn clip_over_limit(wire_len: usize, limit: usize) -> bool {
    wire_len > limit
}

/// 上限字节数的人话写法（日志用）：整 MB 写 MB，其余写 KB。
fn clip_limit_label(bytes: usize) -> String {
    if bytes.is_multiple_of(1024 * 1024) {
        format!("{}MB", bytes / (1024 * 1024))
    } else {
        format!("{}KB", bytes / 1024)
    }
}

/// 一份剪贴板内容（本轮只同步文字与位图，文件列表不做）。
#[derive(Debug, Clone, PartialEq)]
enum ClipContent {
    Text(String),
    Image {
        width: u32,
        height: u32,
        rgba: Vec<u8>,
    },
}

impl ClipContent {
    fn kind(&self) -> &'static str {
        match self {
            ClipContent::Text(_) => "text",
            ClipContent::Image { .. } => "image",
        }
    }

    /// 内容哈希（防回环与去重都用它）：文字哈希原文，图片哈希宽高 + RGBA。
    fn hash(&self) -> String {
        let mut h = Sha256::new();
        match self {
            ClipContent::Text(t) => {
                h.update(b"text:");
                h.update(t.as_bytes());
            }
            ClipContent::Image {
                width,
                height,
                rgba,
            } => {
                h.update(b"image:");
                h.update(width.to_le_bytes());
                h.update(height.to_le_bytes());
                h.update(rgba);
            }
        }
        format!("{:x}", h.finalize())
    }
}

/// 图片内容的原始 SHA-256 摘要（帧里携带的 hash 字段，与 ClipContent::hash 同算法）。
fn clip_image_digest(width: u32, height: u32, rgba: &[u8]) -> [u8; 32] {
    let mut h = Sha256::new();
    h.update(b"image:");
    h.update(width.to_le_bytes());
    h.update(height.to_le_bytes());
    h.update(rgba);
    h.finalize().into()
}

/// 系统剪贴板序号（仅 Windows）：每次有人往剪贴板放东西就 +1，
/// 同一份内容重新复制也会变——靠它区分「内容没变」与「用户又复制
/// 了一遍」（复测 #7：A→A 第二份要算新复制）。非 Windows 平台没有
/// 等价接口，返回 None、沿用纯内容口径。
#[cfg(windows)]
fn clipboard_seq() -> Option<u32> {
    Some(unsafe { windows_sys::Win32::System::DataExchange::GetClipboardSequenceNumber() })
}
#[cfg(not(windows))]
fn clipboard_seq() -> Option<u32> {
    None
}

/// 一次剪贴板读取的结果：内容（可能为空）+ 是否因「被其他程序占用」读不到。
/// 「剪贴板里没东西」与「被占用读不了」必须分开——前者是常态、后者是
/// 故障信号（v2.6.1 前两者都静默成 None，出问题无据可查）。
struct ClipRead {
    content: Option<ClipContent>,
    occupied: bool,
    /// 读取时刻的系统剪贴板序号（见 clipboard_seq）。
    seq: Option<u32>,
}

/// 读系统剪贴板：与粘贴规则同口径——先文字，纯图片才取图片；空剪贴板返回 None。
/// 句柄由 Node 长驻持有（见 clip_handle 字段注释），不要在这里新建临时句柄。
fn clip_read_with(cb: &mut arboard::Clipboard) -> ClipRead {
    let seq = clipboard_seq();
    let mut occupied = false;
    match cb.get_text() {
        Ok(t) => {
            if !t.is_empty() {
                return ClipRead {
                    content: Some(ClipContent::Text(t)),
                    occupied: false,
                    seq,
                };
            }
        }
        Err(arboard::Error::ClipboardOccupied) => occupied = true,
        Err(_) => {}
    }
    match cb.get_image() {
        Ok(img) => {
            return ClipRead {
                content: Some(ClipContent::Image {
                    width: img.width as u32,
                    height: img.height as u32,
                    rgba: img.bytes.into_owned(),
                }),
                occupied: false,
                seq,
            };
        }
        Err(arboard::Error::ClipboardOccupied) => occupied = true,
        Err(_) => {}
    }
    ClipRead {
        content: None,
        occupied,
        seq,
    }
}

/// 写系统剪贴板（句柄由 Node 长驻持有，理由同上）。
fn clip_write_with(cb: &mut arboard::Clipboard, content: &ClipContent) -> Result<(), String> {
    match content {
        ClipContent::Text(t) => cb.set_text(t.clone()).map_err(|e| e.to_string()),
        ClipContent::Image {
            width,
            height,
            rgba,
        } => cb
            .set_image(arboard::ImageData {
                width: *width as usize,
                height: *height as usize,
                bytes: std::borrow::Cow::Borrowed(rgba.as_slice()),
            })
            .map_err(|e| e.to_string()),
    }
}

/// QA 256「占用时强制同步」（用户提议、2026-12-01 拍板，时间上限
/// 按用户定的 5 秒）：开启后读/写遇占用不立刻放弃——占用多是毫秒
/// 级（对方开→读写→关），每 80ms 重试、总窗口 5 秒，抢对方松手
/// 的空隙完成同步。Windows 没有强行夺取他人剪贴板的接口，本方
/// 案不碰对方程序、只靠密重试等空隙；关闭时行为与旧版完全一致
/// （一次尝试、立即放弃）。重试在阻塞线程里睡，不卡异步运行时。
const CLIP_FORCE_WINDOW: std::time::Duration = std::time::Duration::from_secs(5);
const CLIP_FORCE_INTERVAL: std::time::Duration = std::time::Duration::from_millis(80);

/// 占用重试骨架（须在阻塞线程里调用）：attempt 返回 (结果, 本次
/// 是否因占用失败)；占用且总窗口未耗尽就睡 interval 再试，
/// force=false 时只试一次、立即返回。
fn clip_occupied_retry<T>(
    force: bool,
    window: std::time::Duration,
    interval: std::time::Duration,
    mut attempt: impl FnMut() -> (T, bool),
) -> T {
    let started = std::time::Instant::now();
    loop {
        let (out, occupied) = attempt();
        if !occupied || !force || started.elapsed() >= window {
            return out;
        }
        std::thread::sleep(interval);
    }
}

/// 一次失败信息是不是「剪贴板被占用」（自家中文串与 arboard 的
/// 英文错误串都认）。
fn clip_err_is_occupied(msg: &str) -> bool {
    msg.contains("占用") || msg.to_lowercase().contains("occupied")
}

/// 剪贴板当前所有者所属进程的可执行文件名（仅 Windows 实现）：
/// 读到「被占用」时点名占用者，省得再靠猜（v1.0.4 #6 诊断）。
/// 注意 GetClipboardOwner 给的是「最后往剪贴板放数据的窗口」，
/// 与「此刻正打开剪贴板读写的进程」不完全是一回事——日志措辞
/// 按「占用者」记，定性时留有余地；拿不到就返回 None 不硬凑。
#[cfg(windows)]
fn clipboard_owner_desc() -> Option<String> {
    use windows_sys::Win32::Foundation::CloseHandle;
    use windows_sys::Win32::System::DataExchange::GetClipboardOwner;
    use windows_sys::Win32::System::Threading::{
        OpenProcess, QueryFullProcessImageNameW, PROCESS_QUERY_LIMITED_INFORMATION,
    };
    use windows_sys::Win32::UI::WindowsAndMessaging::GetWindowThreadProcessId;
    unsafe {
        let hwnd = GetClipboardOwner();
        if hwnd.is_null() {
            return None;
        }
        let mut pid = 0u32;
        GetWindowThreadProcessId(hwnd, &mut pid);
        if pid == 0 {
            return None;
        }
        let proc = OpenProcess(PROCESS_QUERY_LIMITED_INFORMATION, 0, pid);
        if proc.is_null() {
            return None;
        }
        let mut buf = [0u16; 260];
        let mut len = buf.len() as u32;
        let ok = QueryFullProcessImageNameW(proc, 0, buf.as_mut_ptr(), &mut len);
        CloseHandle(proc);
        if ok == 0 || len == 0 {
            return None;
        }
        let path = String::from_utf16_lossy(&buf[..len as usize]);
        let name = path.rsplit(['\\', '/']).next().unwrap_or(&path);
        Some(format!("{name}（PID {pid}）"))
    }
}

/// 非 Windows 平台暂无所有者查询实现。
#[cfg(not(windows))]
fn clipboard_owner_desc() -> Option<String> {
    None
}

/// 此刻正打开着剪贴板的窗口所属进程名（仅 Windows 实现，
/// QA 254）：GetOpenClipboardWindow 给的是「现在还攥着剪贴板
/// 不放」的窗口——与 clipboard_owner_desc 的「最后放入者」是
/// 两个问题，报占用时它才是现行。对方开→读→关的毫秒级占用
/// 多半抓不到（问的瞬间已经关了），返回 None 不硬凑。
#[cfg(windows)]
fn clipboard_opener_desc() -> Option<String> {
    use windows_sys::Win32::Foundation::CloseHandle;
    use windows_sys::Win32::System::DataExchange::GetOpenClipboardWindow;
    use windows_sys::Win32::System::Threading::{
        OpenProcess, QueryFullProcessImageNameW, PROCESS_QUERY_LIMITED_INFORMATION,
    };
    use windows_sys::Win32::UI::WindowsAndMessaging::GetWindowThreadProcessId;
    unsafe {
        let hwnd = GetOpenClipboardWindow();
        if hwnd.is_null() {
            return None;
        }
        let mut pid = 0u32;
        GetWindowThreadProcessId(hwnd, &mut pid);
        if pid == 0 {
            return None;
        }
        let proc = OpenProcess(PROCESS_QUERY_LIMITED_INFORMATION, 0, pid);
        if proc.is_null() {
            return None;
        }
        let mut buf = [0u16; 260];
        let mut len = buf.len() as u32;
        let ok = QueryFullProcessImageNameW(proc, 0, buf.as_mut_ptr(), &mut len);
        CloseHandle(proc);
        if ok == 0 || len == 0 {
            return None;
        }
        let path = String::from_utf16_lossy(&buf[..len as usize]);
        let name = path.rsplit(['\\', '/']).next().unwrap_or(&path);
        Some(format!("{name}（PID {pid}）"))
    }
}

/// 非 Windows 平台暂无现行占用查询实现。
#[cfg(not(windows))]
fn clipboard_opener_desc() -> Option<String> {
    None
}

/// 报占用时点名：现行占用者优先，拿不到回落最后放入者。
fn clipboard_holder_desc() -> Option<String> {
    clipboard_opener_desc().or_else(clipboard_owner_desc)
}

/// 远端内容写入本机剪贴板的结果（v2.6.5，#8 定案）。
enum ClipApplyOutcome {
    /// 已写入并回读验证生效。readback_hash 是回读内容的哈希——
    /// 经系统格式转换后它可能与线缆哈希不同，#16 应用登记要把它
    /// 一并钉死，poll 才认得出「这是同步来的」。
    Written { readback_hash: Option<String> },
    /// 本机当前内容与远端相同：不重复写（重复写会在系统剪贴板历史里
    /// 把同一内容记两遍——用户实报的「历史出现两遍」）。
    SkippedSame,
    /// 本机在上次轮询之后刚被用户复制了新内容（与监视记录对不上）：
    /// 本机用户的最新复制优先，本条远端内容让行（同步绝不顶掉用户
    /// 刚复制的东西，红线）。
    SkippedLocalNewer,
    /// 写入失败/未生效：已尽力还原写入前的内容，调用方进退让期。
    Failed(String),
}

/// 把远端剪贴板内容原子地应用到本机（读→比→写→验，全程同一句柄
/// 一次完成，关掉「比对完、写入前用户又复制了」的竞态窗口）：
/// ① 当前内容与远端相同就不写；② 当前内容是用户刚复制的新东西
/// 就让行；③ 写入后回读验证——Windows 上 set_image 的格式转换在
/// EmptyClipboard 之后失败会把剪贴板留成空的（用户实报「剪贴板被
/// 弄空、Ctrl+V 失效、须去历史里点一下才恢复」的机制定案），验证
/// 不过立刻把写入前的快照原样写回，绝不把空剪贴板留给用户。
/// 返回 (结果， 本次实际调用系统写入的次数）——#16 写入计数埋点：
/// 调用方把次数累加进 ClipGuard.write_count 并落日志，真机对账
/// 「剪贴板历史多一条」时能逐次定位是哪一次写入干的。
fn clip_apply_atomic(
    cb: &mut arboard::Clipboard,
    content: &ClipContent,
    last_seen: Option<&str>,
) -> (ClipApplyOutcome, u64) {
    let mut writes = 0u64;
    let cur = clip_read_with(cb);
    if cur.occupied && cur.content.is_none() {
        return (
            ClipApplyOutcome::Failed("剪贴板被其他程序占用".into()),
            writes,
        );
    }
    let snapshot = cur.content;
    if let Some(c) = &snapshot {
        // 等价即算同（评审补强）：本机已有 \r\n 版、线上来 \n 版
        // 时严格哈希会落进 SkippedLocalNewer 且不登记，下一拍有
        // 被当成本机新复制回传的风险；等价判定与 poll 侧同口径。
        if clip_equiv(c, content) {
            return (ClipApplyOutcome::SkippedSame, writes);
        }
        if last_seen != Some(c.hash().as_str()) {
            return (ClipApplyOutcome::SkippedLocalNewer, writes);
        }
    }
    writes += 1;
    if let Err(e) = clip_write_with(cb, content) {
        // 写失败也可能已把剪贴板清空（先 Empty 后失败）：有快照就还原
        if let Some(snap) = &snapshot {
            writes += 1;
            let _ = clip_write_with(cb, snap);
        }
        return (ClipApplyOutcome::Failed(e), writes);
    }
    // 回读验证：文字比等价（行尾可能被系统改成 \r\n，哈希全等会误判，
    // #16）；图片只比尺寸（RGBA 经系统格式往返不保证逐字节一致）。
    // 读回空/不符 = 写入未生效 → 还原快照。
    let back = clip_read_with(cb);
    let verified = match (&content, &back.content) {
        (ClipContent::Text(_), Some(ClipContent::Text(_))) => back
            .content
            .as_ref()
            .map(|c| clip_equiv(c, content))
            .unwrap_or(false),
        (
            ClipContent::Image { width, height, .. },
            Some(ClipContent::Image {
                width: w2,
                height: h2,
                ..
            }),
        ) => w2 == width && h2 == height,
        _ => false,
    };
    if !verified {
        if let Some(snap) = &snapshot {
            writes += 1;
            let _ = clip_write_with(cb, snap);
        }
        return (
            ClipApplyOutcome::Failed("写入后回读验证未通过（已还原原内容）".into()),
            writes,
        );
    }
    let readback_hash = back.content.as_ref().map(|c| c.hash());
    (ClipApplyOutcome::Written { readback_hash }, writes)
}

/// 文字等价归一化：Windows 剪贴板文字在格式往返中常被改成 \r\n，
/// 与线上原文哈希对不上——等价判定前先把行尾统一成 \n。
fn clip_normalize_text(t: &str) -> String {
    t.replace("\r\n", "\n").replace('\r', "\n")
}

/// clip_handle 锁的最长等待：正常持有只有一次读写的毫秒级，等不到
/// 只可能是持有者卡在系统调用里——等满即放弃，绝不无限排队。
const CLIP_LOCK_BUDGET: std::time::Duration = std::time::Duration::from_secs(3);

/// 带截止地拿一把 std Mutex（try_lock 自旋）：超时或锁毒化返回 None。
fn lock_with_deadline<T>(
    m: &std::sync::Mutex<T>,
    budget: std::time::Duration,
) -> Option<std::sync::MutexGuard<'_, T>> {
    let start = std::time::Instant::now();
    loop {
        match m.try_lock() {
            Ok(g) => return Some(g),
            Err(std::sync::TryLockError::Poisoned(_)) => return None,
            Err(std::sync::TryLockError::WouldBlock) => {
                if start.elapsed() >= budget {
                    return None;
                }
                std::thread::sleep(std::time::Duration::from_millis(5));
            }
        }
    }
}

/// 两份剪贴板内容是否「同一份」（等价判定，v2.6.6 #16）：
/// 系统剪贴板格式转换会改字节不改内容——文字可能换行尾、图片可能
/// 动 alpha 通道或个别字节。哈希全等只是等价的特例；防回环必须按
/// 等价认人，否则转换后的读回内容会被当成新复制、原样回传给对方
/// （2026-11-22 双机日志定案：同步内容被原样回传 + 同内容重复发送，
/// v2.6.5 的 suppress 按线缆哈希登记、与读回哈希对不上，未闭环）。
fn clip_equiv(a: &ClipContent, b: &ClipContent) -> bool {
    match (a, b) {
        (ClipContent::Text(x), ClipContent::Text(y)) => {
            clip_normalize_text(x) == clip_normalize_text(y)
        }
        (
            ClipContent::Image {
                width: w1,
                height: h1,
                rgba: r1,
            },
            ClipContent::Image {
                width: w2,
                height: h2,
                rgba: r2,
            },
        ) => {
            if w1 != w2 || h1 != h2 || r1.len() != r2.len() {
                return false;
            }
            if r1 == r2 {
                return true;
            }
            // 容忍：alpha 通道（每 4 字节第 4 字节）任意差异 + 其余
            // 字节差异 ≤ 0.1%，且小图另按 5% 封顶（下限 2 字节）——
            // 原下限 8 字节对 4x3 小图等于放行 1/6 像素改色，相近
            // 小图标会被误判同一份、同步静默丢失（评审补强）。行
            // 翻转/尺寸变化等真差异仍远超此界，不会误认。
            let budget = (r1.len() / 1000).max(2).min(r1.len() / 20 + 1);
            let mut diff = 0usize;
            for (i, (x, y)) in r1.iter().zip(r2.iter()).enumerate() {
                if x != y {
                    if i % 4 == 3 {
                        continue; // alpha 通道不计
                    }
                    diff += 1;
                    if diff > budget {
                        return false;
                    }
                }
            }
            true
        }
        _ => false,
    }
}

/// 一次「从对方写入本机」的应用登记（#16）：线缆内容本体 + 线缆
/// 哈希 + 写入后回读哈希，三样都留——poll 读到的本机内容无论与哪
/// 一样对上（或与本体等价），都认作同步来的，绝不回发。
struct AppliedClip {
    content: ClipContent,
    wire_hash: String,
    readback_hash: Option<String>,
}

/// 手动同步一次的结果（快捷键/设置页按钮触发）：界面据此给人话提示，
/// 被拦下的每种情况在服务层都已打 essential 日志。
#[derive(Debug, Clone, PartialEq)]
pub enum ManualSyncOutcome {
    /// 已发出最新 N 条。
    Sent(usize),
    /// 尚未连接设备。
    NotConnected,
    /// 本机剪贴板同步未开启。
    LocalOff,
    /// 对方未开启剪贴板同步。
    PeerOff,
    /// 没攒到可同步的内容（或全部超限/发送失败）。
    Empty,
    /// 手动触发时现读剪贴板被其他程序占用：这次没读到新内容、
    /// 也没拿旧存货冒充（v1.0.4 #6）。
    Occupied,
}

/// poll 一次读到本机内容后的裁决（#16 状态机，纯逻辑可单测）。
enum ClipPollDecision {
    /// 与本机基线相同：无变化。
    Unchanged,
    /// 是同步写入的内容（或其格式转换形态）：只更新基线，绝不发送。
    SyncEcho,
    /// 本机用户的新复制：发送给对方。
    Send,
}

/// apply 收到对方内容时的裁决（#16 状态机，纯逻辑可单测）。
enum ClipApplyDecision {
    /// 是本机发出去过的内容被回传：回声，丢弃不写（写了会在系统
    /// 剪贴板历史里把同一内容记第二遍）。
    EchoDrop,
    /// 本机已经是这份内容（或刚应用过等价内容）：不重复写。
    AlreadyLocal,
    /// 真新内容：走原子写入。
    Proceed,
}

/// 剪贴板同步的防回环状态机（v2.6.6，#16 三本账重构）：
/// - local_seen：本机基线——poll 最近在本机读到的内容哈希，只由
///   prime/poll/apply 回读登记更新，语义是「本机剪贴板现在是什么」；
/// - sent：发送登记（有界 FIFO）——本机发给对方过的内容哈希，
///   apply 收到命中即判回声，永不被接收事件冲掉（旧版单槽 suppress
///   正是被冲掉才漏）；
/// - applied：应用登记——最近一次从对方写入的内容（本体+双哈希），
///   poll 按等价认人，格式转换后的读回也认得出。
///
/// write_backoff_until / last_read_fail_log 是 v2.6.1 的退让与限频
/// 字段：同步绝不许影响本机功能——写不进去立刻退让、不许重试风
/// 暴；读失败要留痕但不许刷屏。
#[derive(Default)]
struct ClipGuard {
    local_seen: Option<String>,
    /// 与 local_seen 配套的系统剪贴板序号（复测 #7）：基线内容上次
    /// 被裁决/发送/观察时剪贴板的序号。内容哈希没变但序号变了 =
    /// 用户把同一份内容又复制了一遍，按新复制处理（它就是现在的
    /// 最新一条）。只由 poll 裁决的回声/无变化分支、prime 与发送
    /// 成功后的 note_seq 推进；裁决判 Send 时不推进——发送失败或
    /// 图片延后时下一拍凭序号差继续判 Send，不丢重试。
    local_seq: Option<u32>,
    sent: std::collections::VecDeque<String>,
    applied: Option<AppliedClip>,
    /// 写剪贴板失败后的退让截止时刻：此前到达的远端内容直接丢弃不再尝试写。
    write_backoff_until: Option<std::time::Instant>,
    /// 上次记录「读剪贴板被占用」的时刻（限频：每分钟至多一条）。
    last_read_fail_log: Option<std::time::Instant>,
    /// 剪贴板内容因出站繁忙被延后的次数（v2.6.5，#18；QA 268 起文字
    /// 图片共用）：剪贴板同步是背景流量，出站队列有货时先让行聊天/
    /// 控制帧，延后不丢、下一拍再试；连续延后到上限后照常发送，
    /// 不许饿死。裁决见 defer_verdict。
    clip_defer_count: u32,
    /// 正在延后的内容哈希（v2.6.5 评审补强）：延后期间用户复制了新
    /// 内容（哈希变了）要把延后计数清零重新让行，不能继承旧内容的
    /// 延后进度。
    clip_defer_hash: Option<String>,
    /// 本进程经同步路径实际写入系统剪贴板的累计次数（#16 埋点）：
    /// 真机再现「历史多一条」时，日志里第 N 次写入可逐次对账。
    write_count: u64,
    /// 本机剪贴板历史缓冲（多条/手动同步用）：只存内存、进程退出即
    /// 清，绝不落盘/入 DB。只收 poll 裁决为「本机新复制」的内容与
    /// 手动模式下 prime 的基线，远端应用来的内容绝不入列（那是回声）。
    history: std::collections::VecDeque<ClipContent>,
    /// 最近应用过的远端内容哈希账（线缆哈希与回读哈希都记）：多条
    /// 依次写入时单槽 applied 只记得住最后一条，这本账覆盖整批——
    /// poll 侧命中即认回声、绝不回发整批中的任何一条（apply 侧自
    /// 复测 #6 起退出这本账：剪贴板已换内容时对方重发旧内容要写）。
    applied_recent: std::collections::VecDeque<String>,
}

/// 发送登记容量：回声最迟隔一轮往返，16 条足够；超限挤掉最旧的。
const CLIP_SENT_CAP: usize = 16;

/// 本机历史缓冲容量（仅内存）：「最新 5 条」设置上限的两倍余量。
const CLIP_HISTORY_CAP: usize = 10;

/// 应用哈希账容量：覆盖整批（最大 5 条 × 线缆+回读两哈希）再留余量。
const CLIP_APPLIED_CAP: usize = 16;

/// #18 让行阈值：出站滞留超过 64KB 视为繁忙（多半是文件传输在跑）。
const CLIP_DEFER_LAG_BYTES: u64 = 64 * 1024;

/// #18 防饿死上限：连续延后满 15 拍（约 10 秒）后照常发送。
const CLIP_DEFER_MAX_TICKS: u32 = 15;

/// #18 延后裁决（文字/图片共用，见 ClipGuard::defer_verdict）。
enum ClipDefer {
    /// 本拍照常发送（不繁忙，或连延到上限强发）；延后账已清零。
    Send,
    /// 本拍延后：不发送、不登记任何账，下一拍凭序号差重试。
    /// first 表示这份内容第一次被延后（调用方据此记一行日志）。
    Defer { first: bool },
}

impl ClipGuard {
    /// 发送/观察落实后推进序号基线（与 note_sent/note_observed 分开
    /// 记：序号的推进点是「这份内容已经处理完」，不是裁决时刻）。
    fn note_seq(&mut self, seq: Option<u32>) {
        if seq.is_some() {
            self.local_seq = seq;
        }
    }

    /// poll 裁决：读到的内容是没变、同步回声、还是用户新复制。
    /// SyncEcho 时顺手把基线推进到读到的哈希（格式转换形态从此成本机基线）。
    /// seq 为系统剪贴板序号（非 Windows 为 None）：内容与基线同哈希
    /// 但序号变了，是用户把同一份内容重新复制了一遍（复测 #7），
    /// 判 Send 让它重新成为最新一条；回声判定排在它前面——同步写
    /// 入同样会顶高序号，绝不能把回声误判成重复制。
    fn poll_decide(&mut self, content: &ClipContent, seq: Option<u32>) -> ClipPollDecision {
        let hash = content.hash();
        // 回声判定优先于一切（含下面的重复制判定）：经同步到达本
        // 机的内容，无论序号怎么变、中间复制过什么，都绝不回发
        // ——用户定案的方向规矩：机器1 复制 A 同步到机器2，机器2
        // 上的 A 永远不许回到机器1（账本有界：超容被挤出的老条目
        // 靠对方 sent 账的 EchoDrop 兜底，最坏是一次同内容重写、
        // 不成环）。原机 A→B→A 第三份发不出去的真因不在这里，
        // 在接收侧 apply_decide 的应用账（见彼处）。
        if let Some(ap) = &self.applied {
            if ap.wire_hash == hash
                || ap.readback_hash.as_deref() == Some(hash.as_str())
                || clip_equiv(content, &ap.content)
            {
                self.local_seen = Some(hash);
                self.note_seq(seq);
                return ClipPollDecision::SyncEcho;
            }
        }
        // 整批应用账：多条同步依次写入时，早期条目可能已被单槽
        // applied 挤掉，但只要还在账里就仍是同步来的，绝不回发。
        if self.applied_recent.contains(&hash) {
            self.local_seen = Some(hash);
            self.note_seq(seq);
            return ClipPollDecision::SyncEcho;
        }
        if self.local_seen.as_deref() == Some(hash.as_str()) {
            // 内容与基线同哈希，但系统序号变了 = 用户把同一份内容
            // 又复制了一遍（复测 #7）：它就是现在的最新一条，按新
            // 复制判 Send（对方已有同份时接收侧会判已有、不重写）。
            // 序号基线还没立（None）时先立基线，不误发。
            match (seq, self.local_seq) {
                (Some(s), Some(prev)) if s != prev => return ClipPollDecision::Send,
                (Some(_), None) => {
                    self.note_seq(seq);
                    return ClipPollDecision::Unchanged;
                }
                _ => return ClipPollDecision::Unchanged,
            }
        }
        ClipPollDecision::Send
    }

    /// 记入本机历史缓冲：与最新一条同哈希不重复记，超容挤最旧。
    fn note_history(&mut self, content: ClipContent) {
        if let Some(last) = self.history.back() {
            if last.hash() == content.hash() {
                return;
            }
        }
        self.history.push_back(content);
        while self.history.len() > CLIP_HISTORY_CAP {
            self.history.pop_front();
        }
    }

    /// 取历史里最新 n 条（时间正序：旧→新；发送时依次发，对方按序
    /// 写入、最终停在最新一条）。
    fn history_latest(&self, n: usize) -> Vec<ClipContent> {
        let skip = self.history.len().saturating_sub(n);
        self.history.iter().skip(skip).cloned().collect()
    }

    /// 手动模式的观察登记：只推进基线，不进发送登记（还没发出去，
    /// 发出时由 send_clip_contents 走 note_sent 登记）。
    fn note_observed(&mut self, hash: String) {
        self.local_seen = Some(hash);
    }

    /// 发送成功后登记（基线 + 发送登记同记）。
    fn note_sent(&mut self, hash: String) {
        self.local_seen = Some(hash.clone());
        if !self.sent.contains(&hash) {
            self.sent.push_back(hash);
            while self.sent.len() > CLIP_SENT_CAP {
                self.sent.pop_front();
            }
        }
    }

    /// #18 延后裁决（文字/图片共用）：出站繁忙时本拍让行还是照发。
    /// 按内容哈希记账：延后期间换了新内容，计数清零重新让行，不
    /// 继承旧内容的进度；连延到上限强发，不许饿死。判 Send 时顺手
    /// 把延后账清零（旧文字路径发送前手动清账即此语义）。
    fn defer_verdict(&mut self, hash: &str, lag: u64) -> ClipDefer {
        if lag > CLIP_DEFER_LAG_BYTES {
            if self.clip_defer_hash.as_deref() != Some(hash) {
                self.clip_defer_hash = Some(hash.to_string());
                self.clip_defer_count = 0;
            }
            if self.clip_defer_count < CLIP_DEFER_MAX_TICKS {
                self.clip_defer_count += 1;
                return ClipDefer::Defer {
                    first: self.clip_defer_count == 1,
                };
            }
        }
        self.clip_defer_count = 0;
        self.clip_defer_hash = None;
        ClipDefer::Send
    }

    /// apply 裁决：回声/本机已有/真新内容。
    fn apply_decide(&self, content: &ClipContent) -> ClipApplyDecision {
        let hash = content.hash();
        // 本机发出去过的内容被回传：无条件丢弃——这是接收侧的
        // 防回环墙（与 poll 侧回声抑制配套，用户定案的方向规矩）。
        if self.sent.contains(&hash) {
            return ClipApplyDecision::EchoDrop;
        }
        // 剪贴板此刻正装着这份内容：真已有，不重写。
        if self.local_seen.as_deref() == Some(hash.as_str()) {
            return ClipApplyDecision::AlreadyLocal;
        }
        // 应用登记只在本机剪贴板还停在那份应用内容上时才算已有：
        // 基线已被新内容推进过，对方重发旧内容是真更新（复测 #6
        // 真因：原机 A→B→A，第三份 A 到达时接收机停在 B，旧口径
        // 凭「应用账里有 A」判已有丢弃，B 永远变不回 A）。整批账
        // 同理退出 apply 裁决——剪贴板装着同哈希已被上一条覆盖，
        // 其余情形一律照常写入（重写同份内容无害、终点状态正确）。
        if let Some(ap) = &self.applied {
            let baseline_on_applied = self.local_seen.as_deref() == Some(ap.wire_hash.as_str())
                || self.local_seen.as_deref() == ap.readback_hash.as_deref();
            if baseline_on_applied && (ap.wire_hash == hash || clip_equiv(content, &ap.content)) {
                return ClipApplyDecision::AlreadyLocal;
            }
        }
        ClipApplyDecision::Proceed
    }

    /// 写入成功（或本机已是该内容）后登记应用账：本体 + 线缆哈希 +
    /// 回读哈希一并钉死；基线推进到回读哈希（poll 接下来读到的就是它）。
    /// 线缆/回读两哈希同时进整批账（applied_recent），多条依次写入时
    /// 每条都留痕，不只最后一条。
    fn note_applied(&mut self, content: ClipContent, readback_hash: Option<String>) {
        let wire_hash = content.hash();
        self.local_seen = Some(readback_hash.clone().unwrap_or_else(|| wire_hash.clone()));
        for h in std::iter::once(wire_hash.clone()).chain(readback_hash.iter().cloned()) {
            if !self.applied_recent.contains(&h) {
                self.applied_recent.push_back(h);
            }
        }
        while self.applied_recent.len() > CLIP_APPLIED_CAP {
            self.applied_recent.pop_front();
        }
        self.applied = Some(AppliedClip {
            content,
            wire_hash,
            readback_hash,
        });
    }
}

/// 接收中的文件状态。
/// 发送在飞登记守卫：run_file_transfer 全程持有，任何退出路径
/// （正常/错误/取消）都自动注销，心跳守卫与断开结算读到的永远是
/// 真实在飞的集合。
struct SendActiveGuard {
    map: Arc<std::sync::Mutex<HashMap<String, String>>>,
    transfer_id: String,
}

impl Drop for SendActiveGuard {
    fn drop(&mut self) {
        if let Ok(mut m) = self.map.lock() {
            m.remove(&self.transfer_id);
        }
    }
}

/// 在飞发送取消唤醒的注销守卫（QA 247，与 SendActiveGuard 同款）。
struct SendCancelGuard {
    map: Arc<std::sync::Mutex<HashMap<String, Arc<tokio::sync::Notify>>>>,
    transfer_id: String,
}

impl Drop for SendCancelGuard {
    fn drop(&mut self) {
        if let Ok(mut m) = self.map.lock() {
            m.remove(&self.transfer_id);
        }
    }
}

struct RecvState {
    name: String,
    total: u64,
    sha256: String,
    msg_id: String,
    file_id: String,
    part_path: PathBuf,
    ranges: Ranges,
    written: u64,
    /// 增量校验状态：收片时顺手把数据喂给哈希器，FileDone 时免整文件
    /// 重读。hashed_upto 是已按序喂入的字节数（文件前缀长度）；只有
    /// 全新传输（无续传区间）才启用，续传/异常时置 None 回退整文件
    /// 重算，校验强度不降。
    hasher: Option<Sha256>,
    hashed_upto: u64,
    /// ⑳ 分段计时：首片到达时刻、已收片数、收片处理累计耗时（毫秒）。
    first_chunk_at: Option<std::time::Instant>,
    chunk_count: u64,
    process_ms: f64,
    /// ⑳ 续传进度落盘节流计数：距上次 save_transfer 的片数。
    since_save: u32,
    /// ⑳ .part 文件常驻句柄（首片时打开）：免逐片 open/close。
    file: Option<std::fs::File>,
    /// 中继更新安装包：收齐后落更新暂存目录、不建消息不进接收目录。
    update_pkg: bool,
    /// 图片组归属（成员要约时带）：对端取消/断开结算时按它找到
    /// 整组做级联落定（v1.0.7）。
    group_id: Option<String>,
}

/// 对端代理应答通道的消息（v2.6.1 起）：增量与完成分开建模，
/// 完成时除错误外还带「思考开关是否真被上游接受」，请求方据此如实提示。
// Done 变体字段多（收尾全量一次带齐）、增量变体高频小巧：整枚举
// 按 Done 尺寸对齐的浪费可忽略（每请求同时只存活少量条目），
// 不为 clippy 的尺寸提示给高频路径加 Box 间接层
#[allow(clippy::large_enum_variant)]
enum ProxyRecv {
    Delta(String),
    /// 思考正文增量（QA 282，A2）：宿主分片的 reasoning 字段。
    Reasoning(String),
    /// 响应元信息（QA 282，A7/A9）：宿主在首个分片附带的上游
    /// 响应 id / 实际执行模型 / system_fingerprint。
    Meta {
        id: Option<String>,
        model: Option<String>,
        system_fingerprint: Option<String>,
    },
    Done {
        error: Option<String>,
        thinking_applied: Option<bool>,
        /// 结构化工具调用（QA 276）：新版宿主随 Done 整段回传；
        /// 旧版宿主无此字段，恒 None（退化为纯文本）。
        tool_calls: Option<serde_json::Value>,
        /// 上游真实结束原因（QA 276）：同上。
        finish_reason: Option<String>,
        /// 上游真实用量（QA 280）：宿主随 Done 回传的 usage JSON，
        /// 在此解析成结构化值；旧版宿主无此字段，恒 None。
        usage: Option<bluelink_ai::AiUsage>,
        /// 上游错误原样（QA 282，A3）：宿主把上游 HTTP 状态码 /
        /// 错误正文 / Retry-After 随 Done 带回；旧版宿主无此三项，
        /// 恒 None（退回 error 文案口径）。
        error_status: Option<u16>,
        error_body: Option<String>,
        error_retry_after: Option<String>,
        /// 响应元信息最终值（QA 282，A7/A9）：同 Meta 字段口径，
        /// Done 再带一次作准。
        response_id: Option<String>,
        model: Option<String>,
        system_fingerprint: Option<String>,
    },
}

/// 转发等待总超时兜底（QA 277）：宿主中途消失又没触发断开结算的
/// 极端情形下，请求侧也不许无限期挂死。取值宽松——正常生成的总
/// 时长（含长推理）远到不了 10 分钟，只兜真挂死。
const AI_PROXY_WAIT_TIMEOUT: std::time::Duration = std::time::Duration::from_secs(600);

/// 转发取消帧的发送超时（FF08-2）：等回复收尾时尽力通知宿主停
/// 生成，但写通道被大文件传输占满时裸 send 能无限阻塞——套上
/// 超时，发不出去就放弃通知，绝不许把收尾陪等进去。
const AI_PROXY_CANCEL_SEND_TIMEOUT: std::time::Duration = std::time::Duration::from_secs(5);

/// 转发等待者的 RAII 清理（FF08-3）：wait_proxy_reply 的 future
/// 被外部 abort/drop 时，函数尾部的摘除跑不到、条目会残留到断
/// 开结算才清。守卫在 Drop 时先 try_lock 即时摘除；锁正被分发
/// 侧占用时退到运行时里异步摘除（P07-4，与 HostCancelGuard
/// 同一口径），不再直接放弃、把残留全推给断开结算。
struct ProxyWaiterGuard {
    waiters: Arc<Mutex<HashMap<String, tokio::sync::mpsc::Sender<ProxyRecv>>>>,
    request_id: String,
}

impl Drop for ProxyWaiterGuard {
    fn drop(&mut self) {
        match self.waiters.try_lock() {
            Ok(mut m) => {
                m.remove(&self.request_id);
            }
            Err(_) => {
                if let Ok(handle) = tokio::runtime::Handle::try_current() {
                    let waiters = self.waiters.clone();
                    let rid = self.request_id.clone();
                    handle.spawn(async move {
                        waiters.lock().await.remove(&rid);
                    });
                }
            }
        }
    }
}

/// 宿主取消注册表的 RAII 清理（FF07-3）：serve 任务原先靠 await
/// 之后的普通语句摘条目，serve panic 展开时会越过它、条目泄漏
/// 到断开结算才清。守卫 Drop 时先 try_lock，锁被占则退到运行时
/// 里异步摘除（Drop 里不能 await）。
struct HostCancelGuard {
    node: Arc<Node>,
    request_id: String,
}

impl Drop for HostCancelGuard {
    fn drop(&mut self) {
        match self.node.proxy_host_cancels.try_lock() {
            Ok(mut m) => {
                m.remove(&self.request_id);
            }
            Err(_) => {
                if let Ok(handle) = tokio::runtime::Handle::try_current() {
                    let node = self.node.clone();
                    let rid = self.request_id.clone();
                    handle.spawn(async move {
                        node.proxy_host_cancels.lock().await.remove(&rid);
                    });
                }
            }
        }
    }
}

/// 一次 AI 调用的结果：正文 + 思考开关的生效情况
/// （None = 没带开关或无从得知，如对端是旧版本；Some(false) = 带了但没生效）。
#[derive(Debug)]
pub struct AiOutcome {
    pub text: String,
    pub thinking_applied: Option<bool>,
    /// 结构化工具调用（QA 276）：仅网关本机直连路径在上游返回时填充
    /// （OpenAI 形态 tool_calls 数组原样）；AI 页与对端转发路径恒为 None。
    pub tool_calls: Option<serde_json::Value>,
    /// 上游真实结束原因（QA 276）：同上，其余路径为 None，
    /// 出口侧按无工具调用兜底为 "stop"（与旧版写死口径一致）。
    pub finish_reason: Option<String>,
    /// 上游真实用量（QA 280）：直连与转发路径都透传；上游没给
    /// （含旧版宿主）时为 None，出口宁可不回用量也不编数。
    pub usage: Option<bluelink_ai::AiUsage>,
    /// 思考正文全文（QA 282，A2）：上游 reasoning_content 全文；
    /// 转发路径由宿主分片的思考增量累积，上游没给时为空串。
    pub reasoning: String,
    /// 上游响应元信息（QA 282，A7/A9）：响应 id / 实际执行模型 /
    /// system_fingerprint；上游没给（含旧版宿主）时为 None，出口
    /// 侧退回自生成 id 与网关模型名，不冒充上游真值。
    pub id: Option<String>,
    pub model: Option<String>,
    pub system_fingerprint: Option<String>,
}

/// AI 请求级选项的服务层别名（与 ai 层同构，直接透传）。
pub type AiCallOptions = bluelink_ai::AiRequestOptions;

/// 流式事件（QA 282）：网关出口消费的统一事件形态——直连路径由
/// ai 层事件转换而来，转发路径由宿主分片/Done 转换而来（工具调用
/// 在蓝牙上不逐片拆，由 Done 整段在收尾时逐个补发为分片事件）。
#[derive(Debug, Clone)]
pub enum AiStreamEvent {
    Text(String),
    Reasoning(String),
    ToolCallFragment(serde_json::Value),
    Meta {
        id: Option<String>,
        model: Option<String>,
        system_fingerprint: Option<String>,
    },
}

/// ㉓ 历史上下文 token 预算（估算口径，见 estimate_tokens）：组装上下文
/// 时从最新往旧装、装满为止，被丢弃的老内容改走摘要纪要。
pub const AI_HISTORY_TOKEN_BUDGET: usize = 24_000;

/// ㉓ 历史摘要的长度上限（字）。
pub const AI_SUMMARY_MAX_CHARS: usize = 300;

/// 粗估 token 数（启发式估算、非精确分词，只用于预算裁剪不作计费
/// 依据）：非 ASCII 字符（中文等）约 1 字 1 token，ASCII 约 4 字符
/// 1 token。
pub fn estimate_tokens(text: &str) -> usize {
    let mut tokens = 0usize;
    let mut ascii_run = 0usize;
    for ch in text.chars() {
        if ch.is_ascii() {
            ascii_run += 1;
        } else {
            tokens += ascii_run.div_ceil(4) + 1;
            ascii_run = 0;
        }
    }
    tokens + ascii_run.div_ceil(4)
}

/// ㉓ 预算裁剪（纯函数，组装与测试共用）：bodies 为正序历史正文，返回
/// 保留段的起始下标——从最新往旧累加估算 token（每条 +4 结构开销），
/// 装满预算为止；最新一条无条件保留（最新一轮不许截断）。
/// AI 文本附件入参（v1.0.1）：name 是展示文件名，content 是已解码的
/// 文本全文。前端入队时已按同一组上限校验（类型/单件/总量/件数），
/// ai_push_and_answer 里还有第二道闸防绕过；超限整条拒绝、绝不截断。
pub struct AiAttachmentIn {
    pub name: String,
    pub content: String,
}
pub const AI_ATT_MAX_SINGLE: usize = 512 * 1024;
pub const AI_ATT_MAX_TOTAL: usize = 512 * 1024;
pub const AI_ATT_MAX_COUNT: usize = 5;

pub fn ai_kept_from(bodies: &[&str]) -> usize {
    let mut used = 0usize;
    let mut kept = 0usize;
    for body in bodies.iter().rev() {
        let cost = estimate_tokens(body) + 4;
        if kept > 0 && used + cost > AI_HISTORY_TOKEN_BUDGET {
            break;
        }
        used += cost;
        kept += 1;
    }
    bodies.len() - kept
}

/// 一个对端会话。
struct PeerSession {
    conn: Arc<Conn>,
    peer: Device,
    conversation_id: String,
    /// 最近一次收到入站帧的时刻（毫秒）：心跳任务据此判死——链路静默
    /// 死亡（对端进程没了/无线电被关/会话被对端静默丢弃）时收发两端都
    /// 不会报错，只有「太久没有任何入站帧」是可靠信号（2026-11-20
    /// 双机日志实锤：一边会话已死、另一边 28 秒后才靠人工断开察觉）。
    last_inbound_ms: AtomicU64,
    /// 对方已发来 Goodbye 告别帧（#17）：本会话无论从哪条路径收尾
    /// （接收循环 EOF/心跳判死），都按「对方主动断开」分类、不重连。
    peer_goodbye: AtomicBool,
    /// 握手时对端自报的应用版本（旧版本为空串）。
    peer_app_version: String,
    /// 握手时对端自报的中继更新能力位（旧版本恒 false）。
    peer_relay_update: bool,
    /// 对端是否支持中继流水线（边下边传、校验和随 FileDone 迟到）
    peer_relay_update_v2: bool,
}

/// 心跳节奏：每 5 秒发一帧 Ping（协议控制帧，对端现成回 Pong，任何
/// 入站帧都刷新存活戳）；连续 15 秒无任何入站帧判死。两边同跑这套，
/// 静默死亡的察觉差从「无上限」压到 15 秒内。
const HEARTBEAT_INTERVAL: std::time::Duration = std::time::Duration::from_secs(5);
const HEARTBEAT_DEAD_MS: u64 = 15_000;

/// 节点：本机身份 + 存储 + 当前连接 + AI 配置。
pub struct Node {
    pub device_id: String,
    pub device_name: String,
    pub storage: Arc<Storage>,
    /// 接收文件保存目录：可在设置里修改（运行时可换，存在 RwLock 里）。
    download_dir: std::sync::RwLock<PathBuf>,
    /// 默认保存目录（数据目录下的 downloads），「恢复默认」时回到这里。
    default_download_dir: PathBuf,
    /// asset 白名单（P0-2）：规范化后的文件绝对路径集——本机已发送文件
    /// 的原路径与已接收文件的落地路径。allow_asset_file 只放行该集合
    /// 或接收目录下的文件，绝不因前端传任意路径就放行本机文件。
    asset_allowed: std::sync::RwLock<std::collections::HashSet<PathBuf>>,
    /// 默认日志目录（数据目录下的 logs），日志目录「恢复默认」时回到这里。
    default_log_dir: PathBuf,
    peer: Mutex<Option<Arc<PeerSession>>>,
    events: broadcast::Sender<Event>,
    ai_cfg: Mutex<Option<AiConfig>>,
    accept_waiters: Mutex<HashMap<String, oneshot::Sender<Ranges>>>,
    verify_waiters: Mutex<HashMap<String, oneshot::Sender<VerifyOutcome>>>,
    /// 中继更新等待者：查版本（req_id → 一次性应答通道）与取包
    /// （req_id → 对端下载成败通道；包本体走文件传输事件，不经此表）。
    update_check_waiters: Mutex<HashMap<String, oneshot::Sender<Result<RelayUpdateInfo, String>>>>,
    update_fetch_waiters: Mutex<HashMap<String, oneshot::Sender<UpdateFetchReply>>>,
    /// 更新暂存目录（数据目录下 updates）：中继收到的安装包落点与
    /// 本机中继下载时的临时落点（传完即删，不留缓存——用户定案）。
    updates_dir: PathBuf,
    recv_files: Mutex<HashMap<String, RecvState>>,
    /// 转发等待者表：包 Arc 是为了让 ProxyWaiterGuard 在 Drop 时
    /// 能持有表句柄、try_lock 失败时退到异步摘除（P07-4）。
    proxy_waiters: Arc<Mutex<HashMap<String, tokio::sync::mpsc::Sender<ProxyRecv>>>>,
    /// 宿主侧在飞转发的取消注册表（QA 277）：request_id → 取消令牌。
    /// serve 任务登记、结束摘除；收到 AiProxyCancel 帧或会话断开
    /// 结算时按此表触发，上游生成立刻中止（旧版 serve 任务 detached
    /// 无句柄、谁都停不下来）。
    proxy_host_cancels: Mutex<HashMap<String, CancelToken>>,
    /// 双边同连仲裁（v2.6.1，见 begin_outbound_attempt）：出站尝试登记的
    /// （目标设备名， 代号）；握手期间同名设备入站时按设备 ID 字典序裁决。
    outbound_mark: Mutex<Option<(String, u64)>>,
    /// 被裁决让行的出站尝试代号（宿主侧握手写入、发起侧握手以
    /// 100ms 轮询检查——握手最长 20 秒，轮询无丢唤醒竞态、代价可忽略）。
    glare_yield_gen: Mutex<Option<u64>>,
    outbound_gen: std::sync::atomic::AtomicU64,
    /// 被用户取消的发送中传输 ID（发送循环逐片检查）。
    cancelled: Mutex<HashSet<String>>,
    /// 取消起因是对端（QA 240）：FileCancel 帧到达时除 cancelled 集
    /// 外另记一份，发送循环收尾据此把终态发成 peer_cancelled 并把
    /// 消息落 Cancelled——界面要分清「我取消的」与「对方取消的」。
    peer_cancelled: Mutex<HashSet<String>>,
    /// 正在发送中的传输（transfer_id → msg_id）：run_file_transfer
    /// 入口登记、退出注销（RAII 守卫）。心跳判死的 busy 守卫要查它
    /// ——v1.0.6 只查接收侧三本账，本机作为发送方灌片时三本账全空，
    /// 健康连接被心跳误杀（v1.0.7，真机实锤：发图组第 4 张时发送端
    /// 以「18 秒无入站帧」掐断连接）。断开结算也要靠它给每个在飞
    /// 发送发终态。用 std Mutex：守卫 Drop 需同步注销，持锁极短、
    /// 不跨 await。
    send_active: Arc<std::sync::Mutex<HashMap<String, String>>>,
    /// 在飞发送的取消唤醒（QA 247）：发送循环的等待点（等接收确认、
    /// 等出站队列槽位、等校验）都挂在这只 Notify 上，取消置标记后
    /// 戳一下，循环立刻醒来收尾——旧版只在每片开头查标记，一次
    /// conn.send 在队列满时要等一整帧上空（慢链路约 2 秒），排空
    /// 与等校验两段更是根本不查，尾段取消能拖到 60 秒超时误报失败。
    send_cancel: Arc<std::sync::Mutex<HashMap<String, Arc<tokio::sync::Notify>>>>,
    /// 被整组取消的图片组 ID（发送端组循环逐成员检查、接收端要约
    /// 入口检查）：组取消必须全员停发，不能只停当前一张（v1.0.7）。
    cancelled_groups: Mutex<HashSet<String>>,
    /// 对方剪贴板同步开关状态（连接建立后由对方通告，断开时复位）。
    clip_peer_on: AtomicBool,
    /// 剪贴板同步防回环状态（监视任务与接收处理共用）。
    clip_guard: Mutex<ClipGuard>,
    /// 全进程长驻的系统剪贴板句柄：arboard 在 X11 上由后台线程持有选择内容，
    /// 最后一个句柄被释放后内容立即失效——所以句柄必须常驻、绝不随单次读写销毁。
    /// 用 std Mutex：只在阻塞线程里短暂持有，不跨 await。
    clip_handle: std::sync::Mutex<Option<arboard::Clipboard>>,
    /// 自动重连（v2.6.2）：上次成功出站连接留下的回拨目标。
    reconnect_target: Mutex<Option<ReconnectTarget>>,
    /// 应用层在 attach 前登记的本次拨号路线（attach 成功时被消费）。
    pending_route: Mutex<Option<String>>,
    /// 重连代号：新连接建立、用户主动断开都会自增，旧重连循环据此停手。
    reconnect_gen: std::sync::atomic::AtomicU64,
    /// 是否已有重连循环在跑（防重复拉起）。
    reconnect_active: AtomicBool,
    /// 系统唤醒纪元（QA 311）：on_system_wake 每次调用自增；后台
    /// 重连等待循环据此察觉解冻/点亮，立即重拨而不等满 60 秒。
    reconnect_wake: std::sync::atomic::AtomicU64,
    /// 应用层注册的拨号器（未注册时不自动重连，如纯服务层测试场景）。
    reconnect_dialer: Mutex<Option<ReconnectDialer>>,
    /// #17 重连抑制窗：收到 Goodbye 的对端 peer_id → 抑制截止时刻。
    /// 收到告别帧即登记（10 分钟），maybe_start_reconnect 命中未过期
    /// 条目直接不启动；attach 成功（用户手动连上）即清除。兜底防线：
    /// 即使会话分类在某条竞态路径上漏标，抑制窗也能拦下自动重连。
    reconnect_suppress: Mutex<HashMap<String, std::time::Instant>>,
    /// #17 冷静期兜底：peer_id → （窗口起始时刻， 120 秒窗内
    /// 连续 Fault 次数）。告别帧没送达（旧版对端/链路已死）时，
    /// 反复断开-重连的循环靠它逐步拉长首次重连等待，不许 2 秒一撞。
    fault_history: Mutex<HashMap<String, (std::time::Instant, u32)>>,
}

/// 拆传输前缀：返回（传输种类，裸地址）。无已知前缀时种类为 None。
fn split_transport_addr(s: &str) -> (Option<&str>, &str) {
    for p in ["classic:", "ble:", "simpleble:", "tcp:"] {
        if let Some(rest) = s.strip_prefix(p) {
            return (Some(&p[..p.len() - 1]), rest);
        }
    }
    (None, s)
}

/// 两传输层地址是否指向同一设备：裸地址相等（大小写不敏感，MAC/UUID
/// 各层大小写写法可能不同），且传输种类相同、或至少一侧种类未知
/// （扫描 ID 与 Conn.peer_addr 可能一侧带前缀一侧不带，如 BLE 扫描 ID
/// 为裸平台 ID，peer_addr 为 `ble:<id>`）。种类都已知却不同时
/// （如 `classic:MAC` 与 `ble:MAC` 是同一台双模设备的两条不同传输）
/// 不是同一条连接，不许误判。QA 322（Flash 再审两条）。
fn same_transport_addr(a: &str, b: &str) -> bool {
    if a.is_empty() || b.is_empty() {
        return false;
    }
    let (ka, ba) = split_transport_addr(a);
    let (kb, bb) = split_transport_addr(b);
    ba.eq_ignore_ascii_case(bb) && (ka == kb || ka.is_none() || kb.is_none())
}

#[cfg(test)]
mod transport_addr_tests {
    use super::same_transport_addr;

    #[test]
    fn 同一设备去前缀相等() {
        // QA 322：经典两侧都带 classic:；BLE 扫描 ID 裸、peer_addr 带 ble:；
        // 局域网扫描 ID 带 tcp:、peer_addr 为裸 ip:port。
        assert!(same_transport_addr(
            "classic:40:EC:99:30:14:88",
            "classic:40:EC:99:30:14:88"
        ));
        assert!(same_transport_addr("ble:AA-BB-CC", "AA-BB-CC"));
        assert!(same_transport_addr("simpleble:AA-BB-CC", "AA-BB-CC"));
        assert!(same_transport_addr(
            "192.168.1.5:8321",
            "tcp:192.168.1.5:8321"
        ));
    }

    #[test]
    fn 不同设备与空串不等() {
        assert!(!same_transport_addr(
            "classic:40:EC:99:30:14:88",
            "classic:34:C9:3D:AC:1E:57"
        ));
        assert!(!same_transport_addr("ble:AA", "ble:BB"));
        assert!(!same_transport_addr("", "classic:40:EC:99:30:14:88"));
        assert!(!same_transport_addr("classic:40:EC:99:30:14:88", ""));
    }

    #[test]
    fn 种类不同不算同一台且大小写不敏感() {
        // QA 322（Flash 再审）：同一台双模设备的经典与 BLE 传输裸地址
        // 相同（同 MAC），种类都已知却不同时不是同一条连接，不许误判。
        assert!(!same_transport_addr(
            "classic:40:EC:99:30:14:88",
            "ble:40:EC:99:30:14:88"
        ));
        assert!(!same_transport_addr("ble:AA-BB-CC", "simpleble:AA-BB-CC"));
        // 裸地址只差大小写是同一台（MAC/UUID 各层写法可能不同）。
        assert!(same_transport_addr(
            "classic:40:ec:99:30:14:88",
            "classic:40:EC:99:30:14:88"
        ));
        assert!(same_transport_addr("ble:aa-bb-cc", "AA-BB-CC"));
    }
}

/// 路径是否落在任一根目录下（P0-2：asset 白名单的纯判定）。
/// 按路径段逐段比对，所以兄弟前缀目录（如 downloads_evil 之于
/// downloads）不会误判为子目录。调用方必须先把 target 与 roots
/// 都规范化（canonicalize）再传进来——未规范化的 `..` 段在这里
/// 是看不出来的，穿越拦截靠规范化那一步。
pub fn is_path_under_roots(target: &Path, roots: &[PathBuf]) -> bool {
    roots.iter().any(|r| target.starts_with(r))
}

impl Node {
    /// 创建节点。identity_path 中持久化设备 ID，保证重启后连接码不变。
    pub fn new(data_dir: &Path, device_name: &str) -> Result<Arc<Self>, ServiceError> {
        std::fs::create_dir_all(data_dir)?;
        log::init_log(data_dir);
        log::install_panic_hook();
        log::log_line(
            "app",
            &format!(
                "节点启动：设备名「{device_name}」，数据目录 {}",
                data_dir.display()
            ),
        );
        let storage = Arc::new(Storage::open(
            data_dir
                .join("bluelink.db")
                .to_str()
                .unwrap_or("bluelink.db"),
        )?);
        // 日志规矩（v2.5.1）：启动时应用已保存的日志目录与日志级别——
        // dev_mode 开 = 全量日志；运行中切换在 set_dev_mode 命令侧即时调 set_verbose。
        let default_log_dir = data_dir.join("logs");
        if let Some(dir) = storage
            .get_setting("log_dir")
            .ok()
            .flatten()
            .filter(|s| !s.trim().is_empty())
        {
            log::set_log_dir(std::path::Path::new(&dir));
        }
        log::set_verbose(storage.get_setting("dev_mode").ok().flatten().as_deref() == Some("1"));
        // 经典蓝牙发送切片偏好（开发者模式 QA 266）：启动时把已保存的
        // 设置推给传输层；运行中修改在 set_send_slice_pref 命令侧即时
        // 应用（下一次连接生效）。非法值一律落回默认 8KB。
        let slice_pref = match storage
            .get_setting("classic_send_slice")
            .ok()
            .flatten()
            .as_deref()
        {
            Some("mtu") => bluelink_transport::classic::SlicePref::FollowMtu,
            Some(v) => v
                .parse::<usize>()
                .map(bluelink_transport::classic::SlicePref::Custom)
                .unwrap_or_default(),
            None => bluelink_transport::classic::SlicePref::Default,
        };
        bluelink_transport::classic::set_slice_pref(slice_pref);
        // 保存目录：优先用设置里用户自选的目录（建不出来时回落默认），否则默认目录
        let default_download_dir = data_dir.join("downloads");
        let saved_dir = storage
            .get_setting("download_dir")
            .ok()
            .flatten()
            .filter(|s| !s.trim().is_empty())
            .map(PathBuf::from);
        let download_dir = match saved_dir {
            Some(dir) if std::fs::create_dir_all(&dir).is_ok() => dir,
            _ => {
                std::fs::create_dir_all(&default_download_dir)?;
                default_download_dir.clone()
            }
        };
        // 设备 ID（2026-11-20 改机器绑定）：优先按操作系统机器标识
        // 确定性派生（见 machine_bound_device_id），卸载重装/清数据后
        // 不变；派生值仍写进 device_id.txt——机器标识偶发读不到时靠它
        // 兜底沿用。存量随机 ID 与派生值不同则一次性切换并落定案行。
        // 联调覆盖：环境变量 BLUELINK_DEVICE_ID_OVERRIDE 非空时直接用它
        // （同一台机器上跑双实例联调时区分身份用；设备 ID 不是秘密，
        // 连接码本就显示在界面上，此覆盖不构成安全边界）。
        let id_path = data_dir.join("device_id.txt");
        let stored_id = std::fs::read_to_string(&id_path)
            .map(|s| s.trim().to_string())
            .ok()
            .filter(|s| !s.is_empty());
        let env_override = std::env::var("BLUELINK_DEVICE_ID_OVERRIDE")
            .map(|s| s.trim().to_string())
            .ok()
            .filter(|s| !s.is_empty());
        let device_id = if let Some(id) = env_override {
            let _ = std::fs::write(&id_path, &id);
            id
        } else {
            match (machine_id::read_machine_id(), stored_id) {
                (Some(mid), stored) => {
                    let derived = machine_bound_device_id(&mid);
                    match stored {
                        Some(s) if s == derived => derived,
                        Some(_) => {
                            let _ = std::fs::write(&id_path, &derived);
                            log::log_line(
                                "app",
                                "设备 ID 已切换为机器绑定，连接码随之变更（仅此一次）",
                            );
                            derived
                        }
                        None => {
                            let _ = std::fs::write(&id_path, &derived);
                            log::log_line("app", "设备 ID 已按机器标识绑定生成（重装/清数据不变）");
                            derived
                        }
                    }
                }
                (None, Some(s)) => {
                    log::log_line("app", "机器标识读取失败，沿用已持久化的设备 ID");
                    s
                }
                (None, None) => {
                    let id = new_id();
                    let _ = std::fs::write(&id_path, &id);
                    log::log_line(
                        "app",
                        "机器标识读取失败，设备 ID 随机生成并持久化（清数据后会变）",
                    );
                    id
                }
            }
        };
        let (events, _) = broadcast::channel(512);
        let node = Arc::new(Self {
            device_id,
            device_name: device_name.to_string(),
            storage,
            download_dir: std::sync::RwLock::new(download_dir),
            default_download_dir,
            asset_allowed: std::sync::RwLock::new(std::collections::HashSet::new()),
            default_log_dir,
            peer: Mutex::new(None),
            events,
            ai_cfg: Mutex::new(None),
            accept_waiters: Mutex::new(HashMap::new()),
            verify_waiters: Mutex::new(HashMap::new()),
            update_check_waiters: Mutex::new(HashMap::new()),
            update_fetch_waiters: Mutex::new(HashMap::new()),
            updates_dir: data_dir.join("updates"),
            recv_files: Mutex::new(HashMap::new()),
            proxy_waiters: Arc::new(Mutex::new(HashMap::new())),
            proxy_host_cancels: Mutex::new(HashMap::new()),
            outbound_mark: Mutex::new(None),
            glare_yield_gen: Mutex::new(None),
            outbound_gen: std::sync::atomic::AtomicU64::new(0),
            cancelled: Mutex::new(HashSet::new()),
            peer_cancelled: Mutex::new(HashSet::new()),
            send_active: Arc::new(std::sync::Mutex::new(HashMap::new())),
            send_cancel: Arc::new(std::sync::Mutex::new(HashMap::new())),
            cancelled_groups: Mutex::new(HashSet::new()),
            clip_peer_on: AtomicBool::new(false),
            clip_guard: Mutex::new(ClipGuard::default()),
            clip_handle: std::sync::Mutex::new(None),
            reconnect_target: Mutex::new(None),
            pending_route: Mutex::new(None),
            reconnect_gen: std::sync::atomic::AtomicU64::new(0),
            reconnect_active: AtomicBool::new(false),
            reconnect_wake: std::sync::atomic::AtomicU64::new(0),
            reconnect_dialer: Mutex::new(None),
            reconnect_suppress: Mutex::new(HashMap::new()),
            fault_history: Mutex::new(HashMap::new()),
        });
        // P0-2：预热 asset 白名单——文件表里登记的路径（本机已发送文件
        // 的原路径、已接收文件的落地路径）规范化后记入，重启后历史图
        // 片仍可预览；接收目录本身另作根目录放行。预热失败不影响启
        // 动（本次会话内新收/新发的照常登记）。
        if let Ok(paths) = node.storage.list_file_paths() {
            for p in &paths {
                node.register_asset_path(Path::new(p));
            }
        }
        Ok(node)
    }

    /// 本机连接码。
    pub fn my_code(&self) -> String {
        connection_code(&self.device_id)
    }

    /// 当前接收文件保存目录（接收文件落地处）。
    pub fn download_dir(&self) -> PathBuf {
        self.download_dir
            .read()
            .map(|d| d.clone())
            .unwrap_or_else(|_| self.default_download_dir.clone())
    }

    /// 登记一条 asset 白名单路径（P0-2）：仅规范化后真实存在的文件
    /// 才记入，不存在的路径直接丢弃，调用方无需处理结果。
    pub fn register_asset_path(&self, path: &Path) {
        if let Ok(canon) = std::fs::canonicalize(path) {
            if let Ok(mut set) = self.asset_allowed.write() {
                set.insert(canon);
            }
        }
    }

    /// asset 协议放行判定（P0-2）：目标路径规范化后，必须落在接收
    /// 目录下，或在已登记的白名单（本机已发送/已接收文件的原路径）
    /// 里；其余一律拒绝。规范化失败（文件不存在）或锁中毒都按拒绝
    /// 处理，绝不放行。符号链接逃逸靠规范化拦截：链接在目录内但
    /// 指向目录外时，规范化后的路径不在根下也不在白名单里。
    pub fn is_asset_allowed(&self, path: &Path) -> bool {
        let Ok(target) = std::fs::canonicalize(path) else {
            return false;
        };
        let root = self.download_dir();
        let roots: Vec<PathBuf> = match std::fs::canonicalize(&root) {
            Ok(c) => vec![c],
            Err(_) => vec![root],
        };
        if is_path_under_roots(&target, &roots) {
            return true;
        }
        self.asset_allowed
            .read()
            .map(|set| set.contains(&target))
            .unwrap_or(false)
    }

    /// 修改保存目录：传 None 恢复默认。目录会被创建并持久化到设置，立即生效。
    pub fn set_download_dir(&self, dir: Option<&Path>) -> Result<PathBuf, ServiceError> {
        let target = match dir {
            Some(p) => p.to_path_buf(),
            None => self.default_download_dir.clone(),
        };
        std::fs::create_dir_all(&target)?;
        if let Ok(mut cur) = self.download_dir.write() {
            *cur = target.clone();
        }
        let saved = if dir.is_some() {
            target.to_string_lossy().to_string()
        } else {
            String::new()
        };
        self.storage.set_setting("download_dir", &saved)?;
        log::log_line(
            "files",
            &format!("接收文件保存目录改为 {}", target.display()),
        );
        Ok(target)
    }

    /// 修改日志目录：传 None 恢复默认（<数据目录>/logs）。立即切换写入目标
    /// 并持久化；旧目录的日志文件不搬不删，只是不再往那里写。
    pub fn set_log_dir(&self, dir: Option<&Path>) -> Result<PathBuf, ServiceError> {
        let target = match dir {
            Some(p) => p.to_path_buf(),
            None => self.default_log_dir.clone(),
        };
        log::set_log_dir(&target)
            .ok_or_else(|| ServiceError::Other("日志目录不可用，切换失败".into()))?;
        let saved = if dir.is_some() {
            target.to_string_lossy().to_string()
        } else {
            String::new()
        };
        self.storage.set_setting("log_dir", &saved)?;
        log::log_line("app", &format!("日志目录改为 {}", target.display()));
        Ok(target)
    }

    /// 订阅事件。
    pub fn subscribe(&self) -> broadcast::Receiver<Event> {
        self.events.subscribe()
    }

    fn emit(&self, e: Event) {
        let _ = self.events.send(e);
    }

    /// 设置 AI 配置（None 表示未配置）。
    pub async fn set_ai_config(&self, cfg: Option<AiConfig>) {
        *self.ai_cfg.lock().await = cfg;
    }

    async fn session(&self) -> Result<Arc<PeerSession>, ServiceError> {
        self.peer
            .lock()
            .await
            .clone()
            .ok_or(ServiceError::NotConnected)
    }

    /// 是否已连接。
    pub async fn is_connected(&self) -> bool {
        self.peer.lock().await.is_some()
    }

    /// 当前会话的对端名与传输方式（QA 269 适配器看门狗附上下文
    /// 用，只读快照；未连接返回 None）。传输方式按设备 ID 前缀
    /// 粗分：classic: = 经典蓝牙、tcp: = 局域网、其余 = BLE 家族。
    pub async fn session_context(&self) -> Option<(String, String)> {
        let session = self.peer.lock().await.clone()?;
        let peer = &session.peer;
        let kind = if peer.device_id.starts_with("classic:") {
            "经典蓝牙"
        } else if peer.device_id.starts_with("tcp:") {
            "局域网"
        } else {
            "BLE"
        };
        Some((peer.name.clone(), kind.to_string()))
    }

    /// 当前会话对端是否为该扫描设备（QA 322）：比传输层地址
    /// （`classic:MAC` / `ble:<id>` / `simpleble:<id>` / `ip:port`，
    /// 与扫描 ID 同一身份空间），不再只比设备名——两台同名设备会
    /// 被误判为已连接而直接返回成功、不拨号。注意 peer.device_id
    /// 是握手 Hello 里的持久 UUID，与扫描 ID 不是同一命名空间，
    /// 不能用来比；Conn.peer_addr 才是传输层地址。
    pub async fn session_is_peer(&self, device_id: &str) -> bool {
        let Some(session) = self.peer.lock().await.clone() else {
            return false;
        };
        same_transport_addr(&session.conn.peer_addr, device_id)
    }

    /// 是否有文件传输在飞（发送或接收，QA 269 看门狗附上下文用，
    /// 只读快照；口径与心跳判死的 busy 守卫一致取发送+接收两账）。
    pub async fn any_transfer_in_flight(&self) -> bool {
        let send_busy = self
            .send_active
            .lock()
            .map(|m| !m.is_empty())
            .unwrap_or(false);
        send_busy || !self.recv_files.lock().await.is_empty()
    }

    /// 登记一次出站连接尝试（双边同连仲裁用）：bt_connect 在传输连接前
    /// 调用，返回本次尝试的代号；attach 结束时以 end_outbound_attempt 注销。
    /// 只有经 bt_connect 的蓝牙连接登记——局域网通道不登记、不参与仲裁。
    pub async fn begin_outbound_attempt(&self, target_name: &str) -> u64 {
        let gen = self
            .outbound_gen
            .fetch_add(1, std::sync::atomic::Ordering::SeqCst)
            + 1;
        *self.outbound_mark.lock().await = Some((target_name.to_string(), gen));
        gen
    }

    /// 注销出站尝试登记（代号对得上才清，防迟到的旧尝试清掉新尝试的登记）。
    pub async fn end_outbound_attempt(&self, gen: u64) {
        let mut mark = self.outbound_mark.lock().await;
        if matches!(&*mark, Some((_, g)) if *g == gen) {
            *mark = None;
        }
    }

    /// 等待「本代号已被裁决让行」：100ms 轮询检查裁决槽（见 glare_yield_gen 注释）。
    async fn wait_glare_yield(&self, gen: u64) {
        loop {
            if *self.glare_yield_gen.lock().await == Some(gen) {
                return;
            }
            tokio::time::sleep(std::time::Duration::from_millis(100)).await;
        }
    }

    /// 握手本体（attach 的限时区）：宿主侧等 Hello 并校验连接码，
    /// 发起侧发 Hello 等 Ack。块内的 return 即握手失败出口。
    async fn handshake(
        &self,
        conn: &Conn,
        host: bool,
        code_from_peer_or_target: &str,
    ) -> Result<(Device, String, bool, bool), ServiceError> {
        let (peer, peer_app_version, peer_relay_update, peer_relay_update_v2) = if host {
            // 宿主侧：等对方 Hello，校验连接码
            log::log_verbose("conn", "握手步骤5/6：等待对方 Hello");
            match conn.recv().await? {
                Frame::Control(Control::Hello {
                    device_id,
                    device_name,
                    code,
                    app_version,
                    relay_update,
                    relay_update_v2,
                    ..
                }) => {
                    log::log_verbose(
                        "conn",
                        &format!("握手步骤5/6：收到 Hello（对方 {device_name}），校验连接码"),
                    );
                    // 双边同连仲裁（v2.6.1）：本机正向同一台设备发起出站
                    // 握手时，对方的出站也连了进来——两条链路只能活一条。
                    // 规则双端一致、结果确定：设备 ID 字典序大的一方让行
                    // （取消自己的出站、接受入站），小的一方保留出站、
                    // 拒绝入站。匹配键是设备名（扫描名与 Hello 名同源）。
                    {
                        let mark = self.outbound_mark.lock().await.clone();
                        if let Some((target_name, gen)) = mark {
                            if target_name == device_name {
                                if self.device_id > device_id {
                                    *self.glare_yield_gen.lock().await = Some(gen);
                                    log::log_line(
                                        "conn",
                                        "双边同连仲裁：对方同时也在连本机，本机设备 ID 较大，让行出站尝试、改走对方连入的链路",
                                    );
                                } else {
                                    log::log_line(
                                        "conn",
                                        "双边同连仲裁：对方同时也在连本机，本机设备 ID 较小，保留出站尝试、拒绝这条入站连接",
                                    );
                                    return Err(ServiceError::Other(
                                        "双边同连仲裁：已拒绝入站（本机出站优先）".into(),
                                    ));
                                }
                            }
                        }
                    }
                    if code != self.my_code() {
                        let _ = conn
                            .send(&Frame::Control(Control::HelloAck {
                                device_id: self.device_id.clone(),
                                device_name: self.device_name.clone(),
                                accepted: false,
                                reason: Some("连接码不正确".into()),
                                app_version: env!("CARGO_PKG_VERSION").to_string(),
                                relay_update: true,
                                relay_update_v2: true,
                            }))
                            .await;
                        return Err(ServiceError::BadCode);
                    }
                    conn.send(&Frame::Control(Control::HelloAck {
                        device_id: self.device_id.clone(),
                        device_name: self.device_name.clone(),
                        accepted: true,
                        reason: None,
                        app_version: env!("CARGO_PKG_VERSION").to_string(),
                        relay_update: true,
                        relay_update_v2: true,
                    }))
                    .await?;
                    log::log_verbose(
                        "conn",
                        &format!("握手步骤6/6：连接码校验通过，已回 HelloAck，握手完成（对方 {device_name}）"),
                    );
                    (
                        Device {
                            device_id,
                            name: device_name,
                            code: String::new(),
                            last_seen: now_ms(),
                        },
                        app_version,
                        relay_update,
                        relay_update_v2,
                    )
                }
                _ => return Err(ServiceError::Other("握手失败：未收到 Hello".into())),
            }
        } else {
            // 发起侧：发 Hello（带目标连接码），等 Ack
            log::log_verbose(
                "conn",
                &format!("握手步骤5/6：发出 Hello（本机名 {}）", self.device_name),
            );
            conn.send(&Frame::Control(Control::Hello {
                device_id: self.device_id.clone(),
                device_name: self.device_name.clone(),
                protocol: 3,
                code: code_from_peer_or_target.to_string(),
                app_version: env!("CARGO_PKG_VERSION").to_string(),
                relay_update: true,
                relay_update_v2: true,
            }))
            .await?;
            // 双边同连仲裁：登记过出站尝试时，让行裁决与等 Ack 赛跑——
            // 对方（大 ID 方让行后）连入的链路才是要活的那条，本尝试立刻收尾。
            let my_gen = self.outbound_mark.lock().await.as_ref().map(|(_, g)| *g);
            let first = match my_gen {
                Some(gen) => tokio::select! {
                    biased;
                    _ = self.wait_glare_yield(gen) => {
                        log::log_line(
                            "conn",
                            "双边同连仲裁：本机出站尝试让行，改走对方连入的链路",
                        );
                        return Err(ServiceError::Other("双边同连：已让行入站连接".into()));
                    }
                    r = conn.recv() => r?,
                },
                None => conn.recv().await?,
            };
            match first {
                Frame::Control(Control::HelloAck {
                    device_id,
                    device_name,
                    accepted,
                    app_version,
                    relay_update,
                    relay_update_v2,
                    ..
                }) => {
                    if !accepted {
                        log::log_line("conn", "握手失败于步骤6/6：对方拒绝（连接码不正确）");
                        return Err(ServiceError::Rejected);
                    }
                    log::log_verbose(
                        "conn",
                        &format!("握手步骤6/6：收到 HelloAck，握手完成（对方 {device_name}）"),
                    );
                    (
                        Device {
                            device_id,
                            name: device_name,
                            code: String::new(),
                            last_seen: now_ms(),
                        },
                        app_version,
                        relay_update,
                        relay_update_v2,
                    )
                }
                _ => return Err(ServiceError::Other("握手失败：未收到 HelloAck".into())),
            }
        };
        Ok((
            peer,
            peer_app_version,
            peer_relay_update,
            peer_relay_update_v2,
        ))
    }

    /// 在已建立的字节流上完成握手并接管连接（宿主侧 host=true 时校验对方给出的连接码）。
    pub async fn attach(
        self: &Arc<Self>,
        conn: Conn,
        host: bool,
        code_from_peer_or_target: &str,
    ) -> Result<Device, ServiceError> {
        let conn = Arc::new(conn);
        // QA 311：丢弃冻结期积压的陈旧入站连接——对端 DAM 冻结期间
        // 内核把入站连接排在监听积压里（12-15 日志：对端 12:54 解冻
        // 一秒爆 5 建 6 断，旧 Hello 字节完成五次“成功握手”后读到 EOF
        // 才断开）。正常入站排队毫秒级、拨号方 20 秒即放弃握手，超过
        // 60 秒必然陈旧，不许进入握手制造会话抖动。
        let queued = conn.accepted_at().elapsed();
        if queued > std::time::Duration::from_secs(60) {
            log::log_line(
                "conn",
                &format!(
                    "essential: 丢弃陈旧入站连接：已在队列停留 {} 秒（对端 {}）",
                    queued.as_secs(),
                    conn.peer_addr
                ),
            );
            return Err(ServiceError::Other(
                "入站连接已过期（对端冻结期积压）".into(),
            ));
        }
        // 握手限时：连上不应答的端点（接受连接但不说协议）时 recv 会无限等，
        // 20 秒未完成握手即判失败（连接侧的取消也依赖尝试能自己收尾）。
        let (peer, peer_app_version, peer_relay_update, peer_relay_update_v2) =
            tokio::time::timeout(
                std::time::Duration::from_secs(20),
                self.handshake(&conn, host, code_from_peer_or_target),
            )
            .await
            .map_err(|_| {
                // 超时定案行必须落日志（essential）：2026-11-20 真机实证——对端
                // HelloAck 没送达时发起侧干等到超时，旧版只把错误回给界面，
                // 日志里无声无息，排查无从下手。
                log::log_line(
                    "conn",
                    "连接失败于步骤5/6：握手超时（20 秒内未完成 Hello/HelloAck 往返）",
                );
                ServiceError::Other("握手超时：对方未在 20 秒内响应".into())
            })??;

        // 落库设备与会话（会话 ID 以对端设备 ID 派生，稳定唯一）
        let mut peer_dev = peer.clone();
        peer_dev.code = connection_code(&peer.device_id);
        self.storage.upsert_device(&peer_dev)?;
        let conversation_id = format!("peer-{}", peer.device_id);
        self.storage.create_conversation(&Conversation {
            id: conversation_id.clone(),
            kind: ConversationKind::Peer,
            peer_device_id: Some(peer.device_id.clone()),
            title: peer.name.clone(),
            draft: String::new(),
            last_read_id: None,
            created_at: now_ms(),
        })?;

        let session = Arc::new(PeerSession {
            conn: conn.clone(),
            peer,
            conversation_id,
            last_inbound_ms: AtomicU64::new(now_ms() as u64),
            peer_goodbye: AtomicBool::new(false),
            peer_app_version,
            peer_relay_update,
            peer_relay_update_v2,
        });
        // #17：手动/自动连上即解除该对端的重连抑制（抑制只管自动重连）
        self.reconnect_suppress
            .lock()
            .await
            .remove(&session.peer.device_id);
        // 已有旧会话时先按「被新连接替换」收尾再换上新会话，不许无声覆盖
        let old = self.peer.lock().await.clone();
        if let Some(old) = old {
            self.end_session(&old, "被新连接替换", SessionEnd::Replaced)
                .await;
        }
        *self.peer.lock().await = Some(session.clone());
        // 自动重连登记（v2.6.2）：任何新连接都让在跑的重连循环停手；
        // 本次带了拨号路线（出站连接由应用层在 attach 前登记）时刷新
        // 回拨目标；纯入站连接不带路线——目标仍是这位对端则保留旧
        // 路线，换了对端则清掉（没有路线就没法回拨）。
        self.reconnect_gen
            .fetch_add(1, std::sync::atomic::Ordering::Relaxed);
        {
            // 路线只许出站 attach 消费（评审修正）：pending_route 只由
            // 应用层出站拨号路径登记；若那次拨号失败、路线残留，而后
            // 来的是**入站**连接，无条件消费会把入站对端的 ID 配上
            // 别人的路线，重连将拨错设备。入站时只丢弃残留路线。
            let route = if host {
                let _ = self.pending_route.lock().await.take();
                None
            } else {
                self.pending_route.lock().await.take()
            };
            let mut target = self.reconnect_target.lock().await;
            match route {
                Some(route) => {
                    *target = Some(ReconnectTarget {
                        peer_id: session.peer.device_id.clone(),
                        name: session.peer.name.clone(),
                        code: connection_code(&session.peer.device_id),
                        route,
                    });
                }
                None => {
                    if target
                        .as_ref()
                        .map(|t| t.peer_id != session.peer.device_id)
                        .unwrap_or(false)
                    {
                        *target = None;
                    } else if target.is_none() && conn.peer_addr.starts_with("classic:") {
                        // QA 311：纯入站连接也登记回拨目标——12-15 日志：
                        // 对端机全程只接受入站、从不主动重连，断开后永无
                        // 回拨目标。只补自身缺失目标，不消费残留
                        // pending_route；仅 classic 的 peer_addr
                        // （classic:<MAC>）可合成可拨路线 bt:classic:<MAC>。
                        *target = Some(ReconnectTarget {
                            peer_id: session.peer.device_id.clone(),
                            name: session.peer.name.clone(),
                            code: connection_code(&session.peer.device_id),
                            route: format!("bt:{}", conn.peer_addr),
                        });
                    }
                }
            }
        }
        // 连接结果是 essential：普通模式也要能查到「连上了谁」（握手分步行是 verbose，不能替代结果行）
        log::log_line(
            "conn",
            &format!(
                "连接已建立：对方 {}（{}）",
                session.peer.name, session.peer.device_id
            ),
        );
        self.emit(Event::ConnectionChanged {
            connected: true,
            peer_name: Some(session.peer.name.clone()),
            peer_device_id: Some(session.peer.device_id.clone()),
            conversation_id: Some(session.conversation_id.clone()),
        });

        // 接收循环 + 心跳（判死察觉，见 spawn_heartbeat）
        let peer_out = session.peer.clone();
        let node = self.clone();
        let recv_session = session.clone();
        tokio::spawn(async move { node.recv_loop(recv_session).await });
        self.spawn_heartbeat(session.clone());

        // 剪贴板同步：连接建立后先把本机开关状态通告对方（对方也会发来它的），
        // 再启动本机剪贴板监视任务（任务里再按「双方都开」决定是否真正读写）
        let _ = session
            .conn
            .send(&Frame::Control(Control::ClipboardState {
                enabled: self.clipboard_local_on(),
            }))
            .await;
        self.emit_clipboard_state(true);
        self.spawn_clipboard_poll(session);
        Ok(peer_out)
    }

    /// 断开当前连接（界面按钮/取消清理都走这里）：经 end_session 以
    /// 「用户主动断开」落字。只清指针不关连接的话，对端会一直以为还
    /// 连着（2026-11-19 取消迟到成功实测撞出），故收尾必关底层连接。
    pub async fn disconnect(self: &Arc<Self>) {
        let session = self.peer.lock().await.clone();
        match session {
            Some(s) => {
                // #17 告别信号：先尽力把 Goodbye 帧发出去再关链——没有
                // 这一步，对方只见链路结束、一律按意外中断自动重连，
                // 用户手动断 5 次被连回 5 次（2026-11-22 真机定案）。
                // 短超时 best-effort：链路已死时发不出去也不许拖住断开
                // 本身，对方靠抑制窗/冷静期兜底（旧版对端解不出此帧，
                // 按坏帧丢弃，连接照常关闭）。
                let sent = tokio::time::timeout(
                    std::time::Duration::from_millis(300),
                    s.conn.send(&Frame::Control(Control::Goodbye)),
                )
                .await
                .map(|r| r.is_ok())
                .unwrap_or(false);
                log::log_line(
                    "conn",
                    if sent {
                        "已向对方发送主动断开信号（Goodbye），随后关闭连接"
                    } else {
                        "主动断开信号（Goodbye）未能送出（链路可能已断），直接关闭连接"
                    },
                );
                self.end_session(&s, "用户主动断开", SessionEnd::User).await;
            }
            None => {
                // 无会话也要停掉可能在跑的自动重连（重连中点断开）
                self.reconnect_gen
                    .fetch_add(1, std::sync::atomic::Ordering::Relaxed);
                *self.reconnect_target.lock().await = None;
                // 无会话时也广播一次断开事件，前端状态归零（旧行为）
                self.emit(Event::ConnectionChanged {
                    connected: false,
                    peer_name: None,
                    peer_device_id: None,
                    conversation_id: None,
                });
                self.emit_clipboard_state(false);
            }
        }
    }

    /// 会话结束的唯一出口：清会话槽、落 essential 定案行、发断开事件、
    /// 关底层连接。reason 必须是真实来源（用户主动断开 / 链路结束 /
    /// 接收出错：… / 心跳判死：… / 发送失败：… / 被新连接替换）——
    /// 2026-11-20 双机日志实锤旧版把清理动作统一打成「本机主动」，
    /// 与对端先察觉的事实矛盾、误导排查，从此分开落字。多个结束路径
    /// （接收循环/心跳/界面断开/新连接替换）赛跑时只有先到者执行：
    /// 同一会话只落一行、只发一次事件。
    async fn end_session(
        self: &Arc<Self>,
        session: &Arc<PeerSession>,
        reason: &str,
        kind: SessionEnd,
    ) {
        {
            let mut guard = self.peer.lock().await;
            let is_current = guard
                .as_ref()
                .map(|cur| Arc::ptr_eq(cur, session))
                .unwrap_or(false);
            if !is_current {
                return; // 已被其他路径结束或替换
            }
            *guard = None;
        }
        self.clip_peer_on.store(false, Ordering::Relaxed);
        // 在飞传输结算（v1.0.7）：赶在连接状态事件之前把每个在飞
        // 传输落到终态，界面不留半路圆环、重连后的新会话不背旧账。
        self.settle_transfers_on_disconnect(session).await;
        // #17 分类兜底：会话期间收到过 Goodbye 的，任何路径（接收循环
        // EOF/心跳判死/发送失败）的 Fault 收尾一律改判「对方主动断
        // 开」——告别帧的语义不许被收尾路径的竞态冲掉。
        let kind = if kind == SessionEnd::Fault && session.peer_goodbye.load(Ordering::Relaxed) {
            log::log_line(
                "conn",
                "本次断开改判：对方此前已发主动断开信号（Goodbye），不触发自动重连",
            );
            SessionEnd::PeerGoodbye
        } else {
            kind
        };
        let reason = if kind == SessionEnd::PeerGoodbye && !reason.contains("对方主动断开") {
            "对方主动断开"
        } else {
            reason
        };
        log::log_line(
            "conn",
            &format!("连接已断开（{reason}）：对方 {}", session.peer.name),
        );
        self.emit(Event::ConnectionChanged {
            connected: false,
            peer_name: None,
            peer_device_id: None,
            conversation_id: None,
        });
        self.emit_clipboard_state(false);
        session.conn.close().await;
        // 自动重连分流（v2.6.2）：用户主动断开清目标、停循环，绝不
        // 重连；意外中断（Fault）且留有回拨目标时拉起重连循环。
        match kind {
            SessionEnd::User | SessionEnd::PeerGoodbye => {
                self.reconnect_gen
                    .fetch_add(1, std::sync::atomic::Ordering::Relaxed);
                *self.reconnect_target.lock().await = None;
            }
            SessionEnd::Fault => {
                // #17 冷静期记账：120 秒窗内连续 Fault 次数供重连
                // 首次等待递增（告别帧没送达时的断-连循环兜底）
                {
                    let mut hist = self.fault_history.lock().await;
                    let now = std::time::Instant::now();
                    let entry = hist
                        .entry(session.peer.device_id.clone())
                        .or_insert((now, 0));
                    if now.duration_since(entry.0) > std::time::Duration::from_secs(120) {
                        *entry = (now, 0);
                    }
                    // 注：entry.0 是窗口起始时刻，只在重置时更新——
                    // 每拍刷新会让「120 秒窗」变成「距上次 Fault 120
                    // 秒」，偶发 Fault 间隔 <120 秒便永不归零（评审）。
                    entry.1 += 1;
                }
                self.maybe_start_reconnect().await;
            }
            SessionEnd::Replaced => {}
        }
    }

    /// 会话结束时结算全部在飞传输（v1.0.7）：旧实现收尾不碰传输账
    /// ——断开后传输永远停在半路，点取消是对着幽灵传输操作、毫无
    /// 反应；残留的接收账还污染下一会话的心跳守卫与清缓存判断
    /// （「清理缓存没反应」同根）。结算口径：逐个发 failed 终态；
    /// 等待者通道直接摘除丢弃，发送主体立刻报错退出，不再等满
    /// 30s/60s 超时；接收半成品的 .part 留盘（续传与清缓存以它为
    /// 准），只清内存账；取消残留标记一并清掉，防同 ID 重发被误杀。
    async fn settle_transfers_on_disconnect(&self, session: &Arc<PeerSession>) {
        // 发送侧：在飞登记整表摘走（评审 #1）——只发终态不摘账的
        // 话，卡在死连接发送超时里的任务会把残留条目带进新会话，
        // 让新会话的心跳 busy 守卫误真。摘走后任务退出时守卫的
        // 注销是对空位的幂等 remove，不冲突。
        let sending: Vec<(String, String)> = self
            .send_active
            .lock()
            .map(|mut m| std::mem::take(&mut *m).into_iter().collect())
            .unwrap_or_default();
        // 组取消标记只对本会话有效（重发必是新组 ID）：会话结束
        // 整表清掉，防只增不减（评审 #2）。
        self.cancelled_groups.lock().await.clear();
        for (tid, mid) in &sending {
            self.emit(Event::TransferState {
                transfer_id: tid.clone(),
                state: "failed".into(),
                msg_id: mid.clone(),
            });
            self.cancelled.lock().await.remove(tid);
            self.peer_cancelled.lock().await.remove(tid);
        }
        {
            let mut w = self.accept_waiters.lock().await;
            for (tid, _) in &sending {
                w.remove(tid);
            }
        }
        {
            let mut w = self.verify_waiters.lock().await;
            for (tid, _) in &sending {
                w.remove(tid);
            }
        }
        // 接收侧
        let recving: Vec<(String, String, Option<String>)> = {
            let mut map = self.recv_files.lock().await;
            let v = map
                .iter()
                .map(|(tid, st)| (tid.clone(), st.msg_id.clone(), st.group_id.clone()))
                .collect();
            map.clear();
            v
        };
        let mut group_ids: Vec<String> = Vec::new();
        for (tid, mid, gid) in &recving {
            self.emit(Event::TransferState {
                transfer_id: tid.clone(),
                state: "failed".into(),
                msg_id: mid.clone(),
            });
            self.cancelled.lock().await.remove(tid);
            self.peer_cancelled.lock().await.remove(tid);
            if let Some(g) = gid {
                if !group_ids.contains(g) {
                    group_ids.push(g.clone());
                }
            }
        }
        // 图片组级联：本会话对端发来的组，凡没收齐的整组落定——
        // 没到达的成员在 settle_group_failed 里逐个补终态。
        if let Ok(msgs) = self
            .storage
            .list_messages(&session.conversation_id, None, i64::MAX)
        {
            for m in msgs {
                if m.kind == MessageKind::ImageGroup
                    && m.sender == Sender::Peer
                    && !group_ids.contains(&m.id)
                {
                    group_ids.push(m.id);
                }
            }
        }
        for gid in group_ids {
            self.settle_group_failed(&gid);
        }
        // AI 转发两本账（QA 277）：旧版结算完全不碰——请求侧等待者
        // 的通道永不关闭、会无限期挂死；宿主侧在飞生成无人能停、
        // 对端走了还把上游额度烧完。现口径：等待者整表摘除（发送
        // 端随表丢弃、通道关闭，等待循环立即以「连接已断开」收
        // 尾）；宿主侧逐个触发取消令牌，serve 立刻中止上游生成。
        self.proxy_waiters.lock().await.clear();
        let host_cancels: Vec<CancelToken> = {
            let mut m = self.proxy_host_cancels.lock().await;
            m.drain().map(|(_, t)| t).collect()
        };
        for t in &host_cancels {
            t.cancel();
        }
    }

    /// 组员是否已完整落盘：文件库记录的路径在盘上，或接收目录里
    /// 有同名成品（与 group_files 同一口径）。
    fn group_member_done(&self, it: &GroupItem) -> bool {
        match self.storage.get_file(&it.file_id) {
            Ok(Some(meta)) => !meta.path.is_empty() && PathBuf::from(&meta.path).exists(),
            _ => self.find_received_file(&it.name).is_some(),
        }
    }

    /// 把一个未收齐的对端图片组落定为失败：未完成成员逐个补发
    /// failed 终态事件、组消息标 Failed。已落定（Failed）或已收齐
    /// 的组不动。成员完成与否以本地文件库落盘为准。
    fn settle_group_failed(&self, group_id: &str) {
        let Ok(Some(m)) = self.storage.get_message(group_id) else {
            return;
        };
        // 已落定（失败/已取消）的组不动：取消过的组不许被断开结算
        // 改判失败（QA 239）
        if m.status == MessageStatus::Failed || m.status == MessageStatus::Cancelled {
            return;
        }
        let items = parse_group_manifest(&m.body);
        if items.is_empty() {
            return;
        }
        let mut all_done = true;
        for it in &items {
            let done = self.group_member_done(it);
            if !done {
                all_done = false;
                self.emit(Event::TransferState {
                    transfer_id: String::new(),
                    state: "failed".into(),
                    msg_id: it.msg_id.clone(),
                });
            }
        }
        if all_done {
            return;
        }
        let _ = self
            .storage
            .update_message_status(group_id, MessageStatus::Failed);
        self.emit(Event::MessageStatus {
            id: group_id.to_string(),
            status: MessageStatus::Failed,
        });
    }

    /// 应用层注册拨号器（见 ReconnectDialer）。未注册则不自动重连。
    pub async fn set_reconnect_dialer(&self, dialer: ReconnectDialer) {
        *self.reconnect_dialer.lock().await = Some(dialer);
    }

    /// 应用层在发起出站连接前登记本次拨号路线（attach 成功时消费）。
    pub async fn set_pending_route(&self, route: String) {
        *self.pending_route.lock().await = Some(route);
    }

    /// 重连代号是否仍有效（拨号器在 attach 前核对）。
    pub fn reconnect_should_continue(&self, gen: u64) -> bool {
        self.reconnect_gen
            .load(std::sync::atomic::Ordering::Relaxed)
            == gen
    }

    /// 意外断线后拉起重连循环（已有循环/无目标/无拨号器时直接返回）。
    async fn maybe_start_reconnect(self: &Arc<Self>) {
        if self.reconnect_active.swap(true, Ordering::Relaxed) {
            return; // 已有循环在跑
        }
        let target = self.reconnect_target.lock().await.clone();
        let has_dialer = self.reconnect_dialer.lock().await.is_some();
        let (Some(target), true) = (target, has_dialer) else {
            self.reconnect_active.store(false, Ordering::Relaxed);
            return;
        };
        // #17 抑制窗：对方发过 Goodbye 且未过期 → 绝不自动重连
        {
            let mut sup = self.reconnect_suppress.lock().await;
            let now = std::time::Instant::now();
            sup.retain(|_, until| *until > now);
            if sup.contains_key(&target.peer_id) {
                log::log_line(
                    "conn",
                    &format!(
                        "自动重连被抑制：{} 此前已发主动断开信号（Goodbye），抑制窗内不许连回",
                        target.name
                    ),
                );
                self.reconnect_active.store(false, Ordering::Relaxed);
                return;
            }
        }
        // #17 冷静期：120 秒内连续 Fault ≥2 次，首次等待从 2 秒起
        // 逐次递增（+5 秒/次、封顶 30 秒）——防告别帧丢失时的撞墙循环
        let extra_first_delay = {
            let hist = self.fault_history.lock().await;
            match hist.get(&target.peer_id) {
                Some((_, n)) if *n >= 2 => (((*n as u64) - 1) * 5).min(30),
                _ => 0,
            }
        };
        let gen = self
            .reconnect_gen
            .fetch_add(1, std::sync::atomic::Ordering::Relaxed)
            + 1;
        log::log_line(
            "conn",
            &format!(
                "连接意外中断，已启动自动重连（目标 {}，退避 2/5/10/30 秒，总限时 180 秒{}）",
                target.name,
                if extra_first_delay > 0 {
                    format!("；冷静期：首次等待额外 +{extra_first_delay} 秒")
                } else {
                    String::new()
                }
            ),
        );
        let node = self.clone();
        tokio::spawn(async move { node.reconnect_loop(target, gen, extra_first_delay).await });
    }

    /// 系统睡眠唤醒后调用（QA 306，应用层墙钟看门狗触发）：有待
    /// 恢复目标、未连接、且无重连循环在跑时，重新起算一个 180 秒
    /// 重连窗口——睡眠前启动的循环若已在睡眠中把限时吃光放弃，
    /// 唤醒后不许就此躺平。目标在用户主动断开/Goodbye 时已被
    /// 清除、抑制窗在 maybe_start_reconnect 内复核，故此处不会
    /// 违背用户意图连回。循环还在跑时它自己会按睡眠时长顺延
    /// 限时（见 reconnect_loop），此处不重复拉起。
    pub async fn on_system_wake(self: &Arc<Self>) {
        // QA 311：先自增唤醒纪元——后台重连等待循环据此立即重拨，
        // 不必等它自己判断是否需要重启窗口。
        self.reconnect_wake.fetch_add(1, Ordering::SeqCst);
        if self.is_connected().await || self.reconnect_active.load(Ordering::Relaxed) {
            return;
        }
        if self.reconnect_target.lock().await.is_some() {
            log::log_line(
                "conn",
                "essential: 睡眠唤醒后重启自动重连窗口（限时重新起算）",
            );
            self.maybe_start_reconnect().await;
        }
    }

    /// 重连循环：前台退避 2→5→10→30 秒封顶，总限时 180 秒；代号失效
    /// （用户主动断开/新连接建立）立即停手；成功后发 connected 事件，
    /// 界面据 ConnectionChanged 落回该对端会话（㉛ 落点规则）。
    /// QA 306：限时只计清醒时间——等待与拨号期间若经历冻结（墙钟
    /// 跳变 ≥60 秒），deadline 按冻结时长顺延，不许醒来即放弃
    /// （2026-12-11 日志：12:11 启动重连、进程随睡眠冻结、12:41
    /// 醒来直接报「180 秒内未能恢复」）。QA 311：前台耗尽后不再彻底
    /// 停手，转后台低频重连（每 60 秒一拨，无固定总上限）——12-15
    /// 日志：T490 12:36 停手后对端 12:54 醒来，双方 35 分钟无人拨号，
    /// 直到用户 13:29 手动连接；后台等待遇冻结跳变或系统唤醒纪元
    /// 变化立即重拨，不等满 60 秒。
    async fn reconnect_loop(
        self: Arc<Self>,
        target: ReconnectTarget,
        gen: u64,
        extra_first_delay: u64,
    ) {
        const DELAYS: [u64; 4] = [2, 5, 10, 30];
        // 冷静期加时不吃 180 秒重连预算（评审补强）
        let mut deadline =
            tokio::time::Instant::now() + std::time::Duration::from_secs(180 + extra_first_delay);
        // QA 311 冻结检测：只采墙钟（QA 306 的墙钟减单调钟口径在 S0
        // 现代待机下失明——单调钟照常走，差值恒约 0；12-15 双机冻结
        // 22/50 分钟全天零触发），每次核对后更新基线
        let mut last_wall = std::time::SystemTime::now();
        let mut attempt: u32 = 0;
        let gave_up = loop {
            attempt += 1;
            // #17 冷静期只加在首次等待上，后续退避照旧
            let delay = DELAYS[((attempt - 1) as usize).min(3)]
                + if attempt == 1 { extra_first_delay } else { 0 };
            // 可中断等待：每 200ms 核对一次代号，失效立刻停手；
            // 同时核对冻结跳变，冻了多久就把等待终点与总限时顺延多久；
            // QA 311：每片也核对 deadline，到期立即结束等待，不许
            // 多等完整一轮（旧实现 30 秒等待会越过截止点再停手）
            let mut until = tokio::time::Instant::now() + std::time::Duration::from_secs(delay);
            while tokio::time::Instant::now() < until {
                if !self.reconnect_should_continue(gen) {
                    break;
                }
                tokio::time::sleep(std::time::Duration::from_millis(200)).await;
                let gap = freeze_gap(
                    last_wall.elapsed().unwrap_or_default(),
                    std::time::Duration::from_millis(200),
                );
                last_wall = std::time::SystemTime::now();
                if !gap.is_zero() {
                    log::log_line(
                        "conn",
                        &format!(
                            "essential: 自动重连期间经历冻结约 {} 秒，限时顺延（不计冻结时间）",
                            gap.as_secs()
                        ),
                    );
                    deadline += gap;
                    until += gap;
                }
                if tokio::time::Instant::now() >= deadline {
                    break;
                }
            }
            if !self.reconnect_should_continue(gen) {
                break false; // 被取消（用户主动停手），不算放弃
            }
            if self.is_connected().await {
                // 已被别的路径连上（多为等待退避期间对端反向拨入）：
                // 必须补发 connected 收尾——重连横幅只认重连状态事件
                // 隐藏，不补发它会与顶栏「已连接」永久打架（v1.0.5
                // 装版实报：横幅停在「正在自动重连」、顶栏已绿）。
                log::log_line(
                    "conn",
                    &format!("自动重连停手：{} 已由其他路径恢复连接", target.name),
                );
                self.emit(Event::ReconnectState {
                    peer_name: target.name.clone(),
                    attempt,
                    state: "connected".into(),
                });
                break false;
            }
            if tokio::time::Instant::now() >= deadline {
                break true;
            }
            // #17 补强：抑制窗可能在本循环启动后才登记（对方
            // Goodbye 迟到），每次拨号前复核，命中立即停手。
            {
                let sup = self.reconnect_suppress.lock().await;
                if sup
                    .get(&target.peer_id)
                    .is_some_and(|until| *until > std::time::Instant::now())
                {
                    log::log_line(
                        "conn",
                        &format!(
                            "自动重连停手：{} 已发主动断开信号（Goodbye），抑制窗内不许连回",
                            target.name
                        ),
                    );
                    break false;
                }
            }
            self.emit(Event::ReconnectState {
                peer_name: target.name.clone(),
                attempt,
                state: "trying".into(),
            });
            log::log_line(
                "conn",
                &format!("自动重连：第 {attempt} 次尝试连接 {}", target.name),
            );
            let dialer = self.reconnect_dialer.lock().await.clone();
            let Some(dialer) = dialer else { break false };
            // 逐次失败留痕（QA 269）：过去拨号结果被直接丢弃，日志
            // 里只有「第 N 次尝试」没有失败原因——适配器消失时每
            // 次撞到的错误码正是定案证据，必须逐次记下。
            let dial_result = dialer(self.clone(), target.clone(), gen).await;
            // QA 311：拨号本身可能横跨冻结（进程冻结、connect 迟到
            // 返回），返回后先顺延限时再判放弃，不许醒来即停手
            {
                let gap = freeze_gap(
                    last_wall.elapsed().unwrap_or_default(),
                    std::time::Duration::ZERO,
                );
                last_wall = std::time::SystemTime::now();
                if !gap.is_zero() {
                    log::log_line(
                        "conn",
                        &format!(
                            "essential: 自动重连拨号期间经历冻结约 {} 秒，限时顺延（不计冻结时间）",
                            gap.as_secs()
                        ),
                    );
                    deadline += gap;
                }
            }
            if let Err(e) = &dial_result {
                if !self.is_connected().await {
                    log::log_line("conn", &format!("自动重连：第 {attempt} 次尝试失败：{e}"));
                }
            }
            if self.is_connected().await {
                log::log_line(
                    "conn",
                    &format!("自动重连成功（第 {attempt} 次尝试）：{}", target.name),
                );
                self.emit(Event::ReconnectState {
                    peer_name: target.name.clone(),
                    attempt,
                    state: "connected".into(),
                });
                break false;
            }
            if tokio::time::Instant::now() >= deadline {
                break true;
            }
        };
        if gave_up {
            // QA 311：前台 180 秒耗尽不发 gave_up、不彻底停手，转
            // 后台低频重连（每 60 秒一拨，无固定总上限），直到连上、
            // 用户主动断开、Goodbye 抑制、新连接建立或拨号器消失。
            // 后台失败只记普通日志（每分钟一条），不刷 essential。
            log::log_line(
                "conn",
                &format!(
                    "essential: 自动重连转入后台：180 秒内未能恢复与 {} 的连接（共尝试 {attempt} 次），每 60 秒继续尝试",
                    target.name
                ),
            );
            self.emit(Event::ReconnectState {
                peer_name: target.name.clone(),
                attempt,
                state: "background".into(),
            });
            let mut bg_attempt = attempt;
            loop {
                bg_attempt += 1;
                // 后台等待 60 秒：每 200ms 切片核对代号/已连接/Goodbye
                // 抑制；冻结跳变或系统唤醒纪元变化时立即重拨，不等满
                // 60 秒（进程冻结时定时器不跑，靠解冻检测唤醒本循环）。
                let wake_epoch = self.reconnect_wake.load(Ordering::SeqCst);
                let until = tokio::time::Instant::now() + std::time::Duration::from_secs(60);
                while tokio::time::Instant::now() < until {
                    if !self.reconnect_should_continue(gen) {
                        break;
                    }
                    if self.is_connected().await {
                        break;
                    }
                    tokio::time::sleep(std::time::Duration::from_millis(200)).await;
                    let gap = freeze_gap(
                        last_wall.elapsed().unwrap_or_default(),
                        std::time::Duration::from_millis(200),
                    );
                    last_wall = std::time::SystemTime::now();
                    if !gap.is_zero() {
                        log::log_line(
                            "conn",
                            &format!(
                                "essential: 后台重连等待期间经历冻结约 {} 秒，立即重拨",
                                gap.as_secs()
                            ),
                        );
                        break;
                    }
                    if self.reconnect_wake.load(Ordering::SeqCst) != wake_epoch {
                        log::log_line("conn", "后台重连等待期间系统唤醒，立即重拨");
                        break;
                    }
                }
                if !self.reconnect_should_continue(gen) {
                    break;
                }
                if self.is_connected().await {
                    log::log_line(
                        "conn",
                        &format!("自动重连停手：{} 已由其他路径恢复连接", target.name),
                    );
                    self.emit(Event::ReconnectState {
                        peer_name: target.name.clone(),
                        attempt: bg_attempt,
                        state: "connected".into(),
                    });
                    break;
                }
                {
                    let sup = self.reconnect_suppress.lock().await;
                    if sup
                        .get(&target.peer_id)
                        .is_some_and(|until| *until > std::time::Instant::now())
                    {
                        log::log_line(
                            "conn",
                            &format!(
                                "自动重连停手：{} 已发主动断开信号（Goodbye），抑制窗内不许连回",
                                target.name
                            ),
                        );
                        break;
                    }
                }
                self.emit(Event::ReconnectState {
                    peer_name: target.name.clone(),
                    attempt: bg_attempt,
                    state: "background".into(),
                });
                let dialer = self.reconnect_dialer.lock().await.clone();
                let Some(dialer) = dialer else { break };
                let dial_result = dialer(self.clone(), target.clone(), gen).await;
                last_wall = std::time::SystemTime::now();
                if let Err(e) = &dial_result {
                    if !self.is_connected().await {
                        log::log_line(
                            "conn",
                            &format!("后台重连：第 {bg_attempt} 次尝试失败：{e}"),
                        );
                    }
                }
                if self.is_connected().await {
                    log::log_line(
                        "conn",
                        &format!("后台重连成功（第 {bg_attempt} 次尝试）：{}", target.name),
                    );
                    self.emit(Event::ReconnectState {
                        peer_name: target.name.clone(),
                        attempt: bg_attempt,
                        state: "connected".into(),
                    });
                    break;
                }
            }
        }
        self.reconnect_active.store(false, Ordering::Relaxed);
    }

    /// 心跳任务（每会话一个）：周期发 Ping 探活；连续 HEARTBEAT_DEAD_MS
    /// 无任何入站帧判死并经 end_session 收尾。会话被替换/结束后自行
    /// 退出。两边同跑：静默死亡（对端会话被静默丢弃、进程消失、无线
    /// 电被关）不再靠人工察觉，察觉差压进判死阈值内。
    fn spawn_heartbeat(self: &Arc<Self>, session: Arc<PeerSession>) {
        let node = self.clone();
        tokio::spawn(async move {
            let mut tick = tokio::time::interval(HEARTBEAT_INTERVAL);
            tick.tick().await; // 跳过 interval 的立即第一拍
            loop {
                tick.tick().await;
                {
                    let guard = node.peer.lock().await;
                    let is_current = guard
                        .as_ref()
                        .map(|cur| Arc::ptr_eq(cur, &session))
                        .unwrap_or(false);
                    if !is_current {
                        return; // 会话已结束/被替换
                    }
                }
                // 静默判定看「成帧活动」与「字节活动」的较新者（#18）：
                // 一张 320KB 剪贴板大图要二十多秒才成帧，只看成帧时刻
                // 会把正在正常传输的连接误判死亡（2026-11-22 双机日志
                // 定案：双向帧流在帧层冻结 19 秒、双边先后判死）。
                let last_frame_ms = session.last_inbound_ms.load(Ordering::Relaxed);
                let last_byte_ms = session.conn.last_inbound_byte_ms();
                let silent_ms = now_ms() - last_frame_ms.max(last_byte_ms) as i64;
                if silent_ms >= HEARTBEAT_DEAD_MS as i64 {
                    // 传输进行中不判死：发完等校验/收片未齐时，对端是
                    // 在合法地等我方（校验重算可达数秒），静默不等于
                    // 死亡——v2.5.2 实测撞出：300MB 文件校验期接收端
                    // 被自家心跳误杀。真死由传输侧超时（30s/60s）与
                    // 接收循环错误兜底。
                    // v1.0.7 补发送侧：本机灌片发送时三本接收账全空，
                    // 旧守卫形同虚设——发送端亲手掐断健康连接（真机
                    // 实锤：发图组第 4 张时「18 秒无入站帧」判死，对
                    // 端当时正忙着收片）。发送在飞同样算 busy。
                    let send_busy = node
                        .send_active
                        .lock()
                        .map(|m| !m.is_empty())
                        .unwrap_or(false);
                    let busy = send_busy
                        || !node.recv_files.lock().await.is_empty()
                        || !node.verify_waiters.lock().await.is_empty()
                        || !node.accept_waiters.lock().await.is_empty();
                    if !busy {
                        node.end_session(
                            &session,
                            &format!("心跳判死：{} 秒无任何入站帧", silent_ms / 1000),
                            SessionEnd::Fault,
                        )
                        .await;
                        return;
                    }
                }
                if let Err(e) = session.conn.send(&Frame::Control(Control::Ping)).await {
                    node.end_session(
                        &session,
                        &format!("发送失败：心跳帧发送出错（{e}）"),
                        SessionEnd::Fault,
                    )
                    .await;
                    return;
                }
            }
        });
    }

    async fn recv_loop(self: Arc<Self>, session: Arc<PeerSession>) {
        // 结束原因分开落字：干净 EOF（对端关连接/链路被栈断开）与接收
        // 出错（帧失步/IO 错误）不是一回事；具体传输侧原因看相邻的
        // transport essential 行（通知流结束/写失败/取消订阅等）。
        let reason = loop {
            match session.conn.recv().await {
                Ok(frame) => {
                    session
                        .last_inbound_ms
                        .store(now_ms() as u64, Ordering::Relaxed);
                    if let Err(e) = self.handle_frame(&session, frame).await {
                        eprintln!("处理帧出错：{e}");
                    }
                }
                Err(bluelink_transport::TransportError::Closed) => {
                    break "链路结束".to_string();
                }
                Err(e) => break format!("接收出错：{e}"),
            }
        };
        self.end_session(&session, &reason, SessionEnd::Fault).await;
    }

    async fn handle_frame(
        self: &Arc<Self>,
        session: &Arc<PeerSession>,
        frame: Frame,
    ) -> Result<(), ServiceError> {
        match frame {
            Frame::Control(Control::Ping) => {
                session.conn.send(&Frame::Control(Control::Pong)).await?;
            }
            Frame::Control(Control::Goodbye) => {
                // #17：对方主动断开——给会话打标（收尾时改判、不重连）
                // 并立即登记节点级抑制窗（10 分钟），双保险防竞态漏标
                session.peer_goodbye.store(true, Ordering::Relaxed);
                self.reconnect_suppress.lock().await.insert(
                    session.peer.device_id.clone(),
                    std::time::Instant::now() + std::time::Duration::from_secs(600),
                );
                log::log_line(
                    "conn",
                    &format!(
                        "收到对方主动断开信号（Goodbye）：{}——本次断开后不自动重连",
                        session.peer.name
                    ),
                );
            }
            Frame::Control(Control::Pong)
            | Frame::Control(Control::Hello { .. })
            | Frame::Control(Control::HelloAck { .. }) => {}
            Frame::Control(Control::Typing { typing }) => {
                self.emit(Event::PeerTyping(typing));
            }
            Frame::Control(Control::ClipboardState { enabled }) => {
                let prev = self.clip_peer_on.swap(enabled, Ordering::Relaxed);
                if prev != enabled {
                    log::log_line(
                        "clipboard",
                        &format!(
                            "对方剪贴板同步开关：{}",
                            if enabled { "已开启" } else { "未开启" }
                        ),
                    );
                }
                self.emit_clipboard_state(true);
            }
            Frame::Control(Control::ClipboardText { text, .. }) => {
                self.apply_remote_clipboard(ClipContent::Text(text)).await;
            }
            Frame::ClipboardImage(img) => {
                self.apply_remote_clipboard_image(img).await;
            }
            Frame::Control(Control::ChatText {
                msg_id,
                text,
                reply_to,
                ts,
            }) => {
                let mut m = Message {
                    id: msg_id.clone(),
                    conversation_id: session.conversation_id.clone(),
                    sender: Sender::Peer,
                    kind: MessageKind::Text,
                    body: text,
                    file_id: None,
                    reply_to,
                    status: MessageStatus::Received,
                    created_at: ts,
                    seq: 0,
                };
                m.seq = self.storage.insert_message(&m)?;
                self.emit(Event::MessageNew(m));
                session
                    .conn
                    .send(&Frame::Control(Control::Delivered { msg_id }))
                    .await?;
            }
            Frame::Control(Control::Delivered { msg_id }) => {
                self.storage
                    .update_message_status(&msg_id, MessageStatus::Delivered)?;
                self.emit(Event::MessageStatus {
                    id: msg_id,
                    status: MessageStatus::Delivered,
                });
            }
            Frame::Control(Control::FileOffer {
                transfer_id,
                msg_id,
                name,
                size,
                sha256,
                mime,
                group,
                update_pkg,
            }) => {
                self.on_file_offer(
                    session,
                    transfer_id,
                    msg_id,
                    name,
                    size,
                    sha256,
                    mime,
                    group,
                    update_pkg,
                )
                .await?;
            }
            Frame::Control(Control::FileAccept {
                transfer_id,
                received,
            }) => {
                if let Some(tx) = self.accept_waiters.lock().await.remove(&transfer_id) {
                    let _ = tx.send(received);
                }
            }
            Frame::Chunk(chunk) => {
                self.on_file_chunk(session, chunk).await?;
            }
            Frame::Control(Control::FileDone {
                transfer_id,
                sha256,
            }) => {
                self.on_file_done(session, transfer_id, sha256).await?;
            }
            Frame::Control(Control::FileVerify {
                transfer_id,
                ok,
                reason,
            }) => {
                if let Some(tx) = self.verify_waiters.lock().await.remove(&transfer_id) {
                    let _ = tx.send((ok, reason));
                }
            }
            Frame::Control(Control::FileCancel { transfer_id }) => {
                // 若本机正在发送这条传输：置取消标记，发送循环下一片即停
                self.cancelled.lock().await.insert(transfer_id.clone());
                // QA 240：另记起因是对端，发送循环收尾据此发
                // peer_cancelled（本机取消只进 cancelled 集）
                self.peer_cancelled.lock().await.insert(transfer_id.clone());
                // QA 247：若本机正是发送方，戳醒发送循环立刻收尾
                self.poke_cancel(&transfer_id);
                // 对方取消了发送：清掉接收中的半成品（.part 与内存状态）
                let mut cancel_msg_id = String::new();
                let mut cancel_group_id: Option<String> = None;
                if let Some(st) = self.recv_files.lock().await.remove(&transfer_id) {
                    cancel_msg_id = st.msg_id.clone();
                    cancel_group_id = st.group_id.clone();
                    // QA 241：取消也保留半成品——最新区间落账、
                    // .part 留盘，对方重发同一文件时直接续传（与
                    // 断线/失败同口径，用户裁定）
                    let _ = self.storage.save_transfer(
                        &transfer_id,
                        "",
                        "in",
                        "",
                        st.total,
                        &st.ranges,
                        "receiving",
                    );
                    // QA 239：接收侧被对端取消不是「发送失败」——落
                    // Cancelled，前端不渲染失败标与重发入口
                    let _ = self
                        .storage
                        .update_message_status(&st.msg_id, MessageStatus::Cancelled);
                    self.emit(Event::MessageStatus {
                        id: st.msg_id.clone(),
                        status: MessageStatus::Cancelled,
                    });
                }
                self.emit(Event::TransferState {
                    transfer_id,
                    state: "peer_cancelled".into(),
                    msg_id: cancel_msg_id.clone(),
                });
                // 组级联（v1.0.7）：组取消在界面上只有「整组取消」
                // 一种语义，对端取消任一在飞成员即整组收尾——其余
                // 成员逐个落 peer_cancelled（QA 240：起因是对端）、
                // 后续要约按组标记秒拒、组消息落 Cancelled，不再
                // 留半路圆环。
                if let Some(gid) = cancel_group_id {
                    self.cancelled_groups.lock().await.insert(gid.clone());
                    if let Ok(Some(gm)) = self.storage.get_message(&gid) {
                        for it in parse_group_manifest(&gm.body) {
                            // 已收齐的成员不许被级联改判（终态不可逆）
                            if it.msg_id != cancel_msg_id && !self.group_member_done(&it) {
                                self.emit(Event::TransferState {
                                    transfer_id: String::new(),
                                    state: "peer_cancelled".into(),
                                    msg_id: it.msg_id.clone(),
                                });
                            }
                        }
                        let _ = self
                            .storage
                            .update_message_status(&gid, MessageStatus::Cancelled);
                        self.emit(Event::MessageStatus {
                            id: gid,
                            status: MessageStatus::Cancelled,
                        });
                    }
                }
            }
            Frame::Control(Control::AiProxyRequest {
                request_id,
                messages,
                thinking,
                temperature,
                max_tokens,
                top_p,
                tools,
                tool_choice,
                params,
                ..
            }) => {
                let node = self.clone();
                let session2 = session.clone();
                let opts = AiCallOptions {
                    thinking,
                    temperature,
                    max_tokens,
                    top_p,
                    // 工具声明随帧透传（QA 276）；旧版请求方无此字段、
                    // serde default 得 None，按纯聊天处理
                    tools,
                    tool_choice,
                    // 调用方参数底稿随帧透传（QA 282，A1）；旧版
                    // 请求方无此字段、serde default 得 None
                    passthrough: params,
                };
                // 取消注册表（QA 277）：serve 结束自动摘除；收到
                // AiProxyCancel 或会话断开结算时按 request_id 触发。
                let cancel = CancelToken::new();
                self.proxy_host_cancels
                    .lock()
                    .await
                    .insert(request_id.clone(), cancel.clone());
                let rid_cleanup = request_id.clone();
                tokio::spawn(async move {
                    // RAII 清理（FF07-3）：serve 正常返回、出错
                    // 还是 panic 展开，注册表条目都由守卫摘除。
                    let _host_guard = HostCancelGuard {
                        node: node.clone(),
                        request_id: rid_cleanup,
                    };
                    let _ = node
                        .serve_ai_proxy(session2, request_id, messages, &opts, cancel)
                        .await;
                });
            }
            Frame::Control(Control::AiProxyCancel { request_id }) => {
                // QA 277：对方停止等待——触发本机对应 serve 的取消
                // 令牌，上游生成立刻中止；查无此请求（已结束/竞态）
                // 时静默忽略。
                if let Some(tok) = self.proxy_host_cancels.lock().await.get(&request_id) {
                    tok.cancel();
                }
            }
            Frame::Control(c @ Control::AiProxyChunk { .. }) => {
                self.handle_ai_proxy_frame(c).await;
            }
            Frame::Control(c @ Control::AiProxyDone { .. }) => {
                self.handle_ai_proxy_frame(c).await;
            }
            Frame::Control(Control::UpdateCheckRequest { req_id, platform }) => {
                // 中继更新·被请求方：代取更新信息后回结果（慢操作，
                // 独立任务跑，不堵接收循环——与 AI 代理同口径）。
                let node = self.clone();
                let session2 = session.clone();
                tokio::spawn(async move {
                    let _ = node.serve_update_check(session2, req_id, platform).await;
                });
            }
            Frame::Control(Control::UpdateCheckResult {
                req_id,
                ok,
                version,
                notes,
                signature,
                error,
            }) => {
                if let Some(tx) = self.update_check_waiters.lock().await.remove(&req_id) {
                    let res = if ok {
                        Ok(RelayUpdateInfo {
                            version: version.unwrap_or_default(),
                            notes: notes.unwrap_or_default(),
                            signature: signature.unwrap_or_default(),
                        })
                    } else {
                        Err(error.unwrap_or_else(|| "对端取更新信息失败".to_string()))
                    };
                    let _ = tx.send(res);
                }
            }
            Frame::Control(Control::UpdateFetchRequest { req_id, platform }) => {
                // 中继更新·被请求方：下载安装包并经文件通道回传，
                // 传完即删本地临时包（不留缓存，用户定案）。
                let node = self.clone();
                let session2 = session.clone();
                tokio::spawn(async move {
                    let _ = node.serve_update_fetch(session2, req_id, platform).await;
                });
            }
            Frame::Control(Control::UpdateFetchResult {
                req_id,
                ok,
                error,
                version,
                signature,
            }) => {
                if let Some(tx) = self.update_fetch_waiters.lock().await.remove(&req_id) {
                    let res = if ok {
                        Ok((version, signature))
                    } else {
                        Err(error.unwrap_or_else(|| "对端下载更新包失败".to_string()))
                    };
                    let _ = tx.send(res);
                }
            }
        }
        Ok(())
    }

    // ---------- 聊天 ----------
    /// 发送文本消息，返回落库后的消息。
    pub async fn send_text(
        &self,
        text: &str,
        reply_to: Option<String>,
    ) -> Result<Message, ServiceError> {
        let session = self.session().await?;
        let mut m = Message {
            id: new_id(),
            conversation_id: session.conversation_id.clone(),
            sender: Sender::Me,
            kind: MessageKind::Text,
            body: text.to_string(),
            file_id: None,
            reply_to: reply_to.clone(),
            status: MessageStatus::Sending,
            created_at: now_ms(),
            seq: 0,
        };
        m.seq = self.storage.insert_message(&m)?;
        if let Err(e) = session
            .conn
            .send(&Frame::Control(Control::ChatText {
                msg_id: m.id.clone(),
                text: m.body.clone(),
                reply_to,
                ts: m.created_at,
            }))
            .await
        {
            // 发送失败要如实落状态，前端据此显示「发送失败 · 点击重试」
            let _ = self
                .storage
                .update_message_status(&m.id, MessageStatus::Failed);
            self.emit(Event::MessageStatus {
                id: m.id.clone(),
                status: MessageStatus::Failed,
            });
            return Err(e.into());
        }
        self.storage
            .update_message_status(&m.id, MessageStatus::Sent)?;
        self.emit(Event::MessageStatus {
            id: m.id.clone(),
            status: MessageStatus::Sent,
        });
        Ok(self.storage.get_message(&m.id)?.unwrap_or(m))
    }

    /// 取走传输的取消标记（发送循环逐片调用）。
    async fn take_cancelled(&self, transfer_id: &str) -> bool {
        self.cancelled.lock().await.remove(transfer_id)
    }

    /// 取消收尾（QA 240）：消息落 Cancelled（取消不是发送失败），
    /// 终态按起因分流——对端取消发 peer_cancelled、本机取消发
    /// cancelled，前端据此给两侧各自精确的文案。返回起因（true =
    /// 对端取消）供组发送循环统计组终态（v1.0.8 评审改：起因随
    /// 返回值传递，不再经全局集合中转——单文件路径无人消费集合，
    /// 条目会永久残留）。
    async fn finish_cancelled(&self, transfer_id: &str, msg_id: &str) -> bool {
        let peer = self.peer_cancelled.lock().await.remove(transfer_id);
        let _ = self
            .storage
            .update_message_status(msg_id, MessageStatus::Cancelled);
        self.emit(Event::MessageStatus {
            id: msg_id.to_string(),
            status: MessageStatus::Cancelled,
        });
        self.emit(Event::TransferState {
            transfer_id: transfer_id.to_string(),
            state: if peer {
                "peer_cancelled".into()
            } else {
                "cancelled".into()
            },
            msg_id: msg_id.to_string(),
        });
        peer
    }

    /// 取消一条进行中的传输（本机发送或接收都可发起）：置标记并通知对方。
    /// 取消一条传输（v1.0.7 重做）。分三种情形：
    /// ① 发送在飞：置取消标记（发送循环逐片/逐段消费）+ 通知对端；
    /// ② 接收在飞：当场摘账并发终态（旧实现只置标记，而接收侧
    ///    根本没人消费这个标记，取消形同无效），并通知对端停发；
    ///    半成品保留待续传（QA 241）；
    /// ③ 两边都不在飞（已结束/断开后的幽灵传输）：直接发 cancelled
    ///    终态让界面落定，且**不**往取消集留标记——传输 ID 由
    ///    「文件哈希+对端设备 ID」派生（与消息 ID 无关：重发换新
    ///    消息仍是同一传输、能对上续传账），同 ID 重发会被残留
    ///    标记误杀。
    /// msg_id 是前端已知的事件回指 ID，情形③靠它把终态送回气泡。
    pub async fn cancel_transfer(&self, transfer_id: &str, msg_id: &str) {
        let sending = self
            .send_active
            .lock()
            .map(|m| m.contains_key(transfer_id))
            .unwrap_or(false);
        // 先摘账再做 IO（评审 #3）：区间落账等写库是同步阻塞，
        // 绝不在 recv_files 锁内做——接收循环逐片等这把锁，锁内
        // IO 会把收片与心跳回帧一起卡住。
        let recv_taken = {
            let mut map = self.recv_files.lock().await;
            map.remove(transfer_id)
        };
        let receiving = if let Some(st) = recv_taken {
            // QA 241：取消接收也保留半成品（最新区间落账、.part
            // 留盘），对方重发同一文件时直接续传
            let _ = self.storage.save_transfer(
                transfer_id,
                "",
                "in",
                "",
                st.total,
                &st.ranges,
                "receiving",
            );
            // 与对端 FileCancel 的处理对齐：接收侧取消落 Cancelled
            //（QA 239，不是发送失败；组员的 msg_id 不是消息行，
            // 更新自然无行受影响）
            let _ = self
                .storage
                .update_message_status(&st.msg_id, MessageStatus::Cancelled);
            self.emit(Event::MessageStatus {
                id: st.msg_id.clone(),
                status: MessageStatus::Cancelled,
            });
            self.emit(Event::TransferState {
                transfer_id: transfer_id.to_string(),
                state: "cancelled".into(),
                msg_id: st.msg_id.clone(),
            });
            true
        } else {
            false
        };
        if sending {
            self.cancelled.lock().await.insert(transfer_id.to_string());
            // QA 247：立刻戳醒发送循环，不等它自己查标记
            self.poke_cancel(transfer_id);
        }
        if sending || receiving {
            if let Ok(s) = self.session().await {
                let _ = s
                    .conn
                    .send(&Frame::Control(Control::FileCancel {
                        transfer_id: transfer_id.to_string(),
                    }))
                    .await;
            }
        } else {
            self.cancelled.lock().await.remove(transfer_id);
            self.emit(Event::TransferState {
                transfer_id: transfer_id.to_string(),
                state: "cancelled".into(),
                msg_id: msg_id.to_string(),
            });
        }
    }

    /// 整组取消（v1.0.7）：旧实现点组圆环只取消第一个未终态成员，
    /// 发送端组循环照常续发下一张——用户眼里就是「取消没反应」。
    /// 现在：登记组级停发标记（发送端组循环逐成员检查、接收端要约
    /// 入口据此秒拒后续成员）→ 逐个取消在飞成员 → 未到达/未启动的
    /// 成员逐个补 cancelled 终态 → 组消息落定。
    /// 本机是发送端时组状态由组循环收尾（全员取消落 Cancelled、
    /// 含真失败才 Failed，QA 240）；本机是接收端时这里直接落
    /// Cancelled，在飞成员的半成品保留待续传（QA 241）。
    pub async fn cancel_group(&self, group_id: &str) {
        let Ok(Some(m)) = self.storage.get_message(group_id) else {
            return;
        };
        // 组已落定（已送达/已失败）就没什么可取消的（评审 #2）：
        // 不插组标记——发送端循环早已收尾清过标记，此时插入的
        // 标记无人清理、只会永久驻留。
        if matches!(m.status, MessageStatus::Delivered | MessageStatus::Failed) {
            return;
        }
        self.cancelled_groups
            .lock()
            .await
            .insert(group_id.to_string());
        let items = parse_group_manifest(&m.body);
        let member_ids: Vec<String> = items.iter().map(|it| it.msg_id.clone()).collect();
        // 在飞成员逐个真取消（发送侧置标记+通知；接收侧摘账保留半成品）
        let active: Vec<(String, String)> = self
            .send_active
            .lock()
            .map(|map| {
                map.iter()
                    .filter(|(_, mid)| member_ids.contains(mid))
                    .map(|(tid, mid)| (tid.clone(), mid.clone()))
                    .collect()
            })
            .unwrap_or_default();
        for (tid, mid) in &active {
            self.cancel_transfer(tid, mid).await;
        }
        let active_mids: Vec<&String> = active.iter().map(|(_, mid)| mid).collect();
        // 其余成员逐个补终态：接收侧在飞成员先摘账（cancel_transfer
        // 只认传输 ID，这里按成员账直接摘）
        for it in &items {
            if active_mids.contains(&&it.msg_id) {
                continue;
            }
            // 接收侧在飞：按 msg_id 找接收账
            let recv_tid = {
                let map = self.recv_files.lock().await;
                map.iter()
                    .find(|(_, st)| st.msg_id == it.msg_id)
                    .map(|(tid, _)| tid.clone())
            };
            if let Some(tid) = recv_tid {
                self.cancel_transfer(&tid, &it.msg_id).await;
                continue;
            }
            // 发送侧未启动的成员：组循环会在成员间检查组标记并逐个
            // 补 cancelled（send_image_group 内），这里不重复发，
            // 免得与循环的收尾竞态出双份事件。接收侧未到达的成员
            // 没有循环兜底，这里直接补。
            if m.sender == Sender::Peer {
                self.emit(Event::TransferState {
                    transfer_id: String::new(),
                    state: "cancelled".into(),
                    msg_id: it.msg_id.clone(),
                });
            }
        }
        if m.sender == Sender::Peer {
            let _ = self
                .storage
                .update_message_status(group_id, MessageStatus::Cancelled);
            self.emit(Event::MessageStatus {
                id: group_id.to_string(),
                status: MessageStatus::Cancelled,
            });
        }
    }

    /// 重发一条失败的消息：文本按原 ID 重新走发送；文件按原路径重新发起传输
    ///（会产生一条新的文件消息，前端负责移除旧的失败气泡）。
    pub async fn resend_message(self: &Arc<Self>, message_id: &str) -> Result<(), ServiceError> {
        let m = self
            .storage
            .get_message(message_id)?
            .ok_or_else(|| ServiceError::Other("消息不存在".into()))?;
        // QA 239：重发只对本机发出的消息成立——接收侧消息一旦被重发
        // 会把对方发来的文件/文本原样发回去（真机实锤），后端必须
        // 拦死，不能只靠前端藏按钮。
        if m.sender != Sender::Me {
            return Err(ServiceError::Other("只能重发自己发送的消息".into()));
        }
        match m.kind {
            MessageKind::Text => {
                let session = self.session().await?;
                self.storage
                    .update_message_status(&m.id, MessageStatus::Sending)?;
                self.emit(Event::MessageStatus {
                    id: m.id.clone(),
                    status: MessageStatus::Sending,
                });
                match session
                    .conn
                    .send(&Frame::Control(Control::ChatText {
                        msg_id: m.id.clone(),
                        text: m.body.clone(),
                        reply_to: m.reply_to.clone(),
                        ts: m.created_at,
                    }))
                    .await
                {
                    Ok(()) => {
                        self.storage
                            .update_message_status(&m.id, MessageStatus::Sent)?;
                        self.emit(Event::MessageStatus {
                            id: m.id.clone(),
                            status: MessageStatus::Sent,
                        });
                        Ok(())
                    }
                    Err(e) => {
                        let _ = self
                            .storage
                            .update_message_status(&m.id, MessageStatus::Failed);
                        self.emit(Event::MessageStatus {
                            id: m.id.clone(),
                            status: MessageStatus::Failed,
                        });
                        Err(e.into())
                    }
                }
            }
            MessageKind::File => {
                let file_id = m
                    .file_id
                    .clone()
                    .ok_or_else(|| ServiceError::Other("文件记录缺失".into()))?;
                let meta = self
                    .storage
                    .get_file(&file_id)?
                    .ok_or_else(|| ServiceError::Other("文件记录缺失".into()))?;
                if meta.path.is_empty() || !Path::new(&meta.path).exists() {
                    return Err(ServiceError::Other("原文件已不存在，无法重发".into()));
                }
                let node = self.clone();
                let path = PathBuf::from(&meta.path);
                tokio::spawn(async move {
                    let _ = node.send_file(&path).await;
                });
                Ok(())
            }
            MessageKind::ImageGroup => {
                // 组重发：按清单收集仍在原位的成员文件，整组重新发出
                // （生成新组消息，与文件重发的口径一致）；只剩一张时
                // 退化为普通文件发送；一张都不在则明确报错。
                let mut paths = Vec::new();
                for it in parse_group_manifest(&m.body) {
                    if let Some(meta) = self.storage.get_file(&it.file_id)? {
                        let p = PathBuf::from(&meta.path);
                        if !meta.path.is_empty() && p.exists() {
                            paths.push(p);
                        }
                    }
                }
                if paths.is_empty() {
                    return Err(ServiceError::Other("原图片已不存在，无法重发".into()));
                }
                let node = self.clone();
                tokio::spawn(async move {
                    let _ = if paths.len() == 1 {
                        node.send_file(&paths[0]).await.map(|_| ())
                    } else {
                        node.send_image_group(&paths).await.map(|_| ())
                    };
                });
                Ok(())
            }
            MessageKind::System => Err(ServiceError::Other("系统消息不能重发".into())),
        }
    }

    /// 发送正在输入状态。
    pub async fn send_typing(&self, typing: bool) {
        if let Ok(s) = self.session().await {
            let _ = s
                .conn
                .send(&Frame::Control(Control::Typing { typing }))
                .await;
        }
    }

    // ---------- 剪贴板同步 ----------
    /// 本机剪贴板同步开关（设置键 clipboard_sync，默认关）。
    pub fn clipboard_local_on(&self) -> bool {
        self.storage
            .get_setting("clipboard_sync")
            .map(|v| v.as_deref() == Some("1"))
            .unwrap_or(false)
    }

    /// 对方剪贴板同步开关（对方经 ClipboardState 通告，断开时复位为关）。
    pub fn clipboard_peer_on(&self) -> bool {
        self.clip_peer_on.load(Ordering::Relaxed)
    }

    /// 剪贴板同步三态快照（本机开关、对方开关、是否已连接），供界面展示状态。
    pub async fn clipboard_status(&self) -> (bool, bool, bool) {
        (
            self.clipboard_local_on(),
            self.clipboard_peer_on(),
            self.is_connected().await,
        )
    }

    /// 取长驻剪贴板句柄执行闭包（句柄不存在时懒创建；系统剪贴板不可用返回 None）。
    /// 只在阻塞线程里调用：std Mutex 不跨 await。
    /// 锁等待带截止（CLIP_LOCK_BUDGET）：正常持有只有一次读写的毫秒级，
    /// 等不到只可能是某个调用卡在系统调用里（如剪贴板所有者对延迟渲染
    /// 无响应）——等满即放弃返回 None，绝不无限排队；粘贴路径更是不碰
    /// 这把锁（独立短句柄 + 500ms 截止，见 read_clipboard_image_bounded）。
    fn with_clipboard<R>(&self, f: impl FnOnce(&mut arboard::Clipboard) -> R) -> Option<R> {
        let mut guard = lock_with_deadline(&self.clip_handle, CLIP_LOCK_BUDGET)?;
        if guard.is_none() {
            *guard = arboard::Clipboard::new().ok();
        }
        guard.as_mut().map(f)
    }

    /// 读本机剪贴板（QA 256 强制同步）：每次尝试单独取一次句柄、
    /// 重试间隔的 sleep 在句柄锁外——整段 5 秒重试若包在
    /// with_clipboard 里会堵住其他剪贴板操作（评审意见，采纳）。
    /// 句柄不可用（锁等满/初始化失败）按「没读到」返回、不重试。
    /// 内部会睡，须在 spawn_blocking 里调用。
    fn read_clipboard_maybe_force(&self, force: bool) -> Option<ClipRead> {
        clip_occupied_retry(force, CLIP_FORCE_WINDOW, CLIP_FORCE_INTERVAL, || {
            match self.with_clipboard(clip_read_with) {
                Some(r) => {
                    // clip_read_with 的契约：读到内容时 occupied 必
                    // 为 false，故占用失败等价于 occupied 且无内容。
                    let occ = r.occupied && r.content.is_none();
                    (Some(r), occ)
                }
                None => (None, false),
            }
        })
    }

    /// 应用远端内容（QA 256 强制同步）：同上，每次尝试单独取
    /// 句柄、sleep 在锁外；仅「占用」类失败重试。重试安全性：
    /// arboard 的占用错误发生在打开剪贴板阶段（尚未动内容），
    /// 且 clip_apply_atomic 写失败自带快照还原、每次尝试都重新
    /// 读→比→写→验，不会拿中间态当比对基准。系统写入次数跨
    /// 重试累计——口径就是「本进程实际写过几次」，供历史对账。
    fn apply_clipboard_maybe_force(
        &self,
        content: &ClipContent,
        last_seen: Option<&str>,
        force: bool,
    ) -> (ClipApplyOutcome, u64) {
        let mut writes = 0u64;
        let outcome =
            clip_occupied_retry(force, CLIP_FORCE_WINDOW, CLIP_FORCE_INTERVAL, || match self
                .with_clipboard(|cb| clip_apply_atomic(cb, content, last_seen))
            {
                Some((o, w)) => {
                    writes += w;
                    let occ = matches!(&o, ClipApplyOutcome::Failed(e) if clip_err_is_occupied(e));
                    (o, occ)
                }
                None => (ClipApplyOutcome::Failed("系统剪贴板不可用".into()), false),
            });
        (outcome, writes)
    }

    /// 把图片文件复制进系统剪贴板（图片查看器「复制图片」，⑱）：
    /// 按路径读文件、解码为 RGBA、经 arboard 原生通道写入——不走
    /// WebView 的浏览器剪贴板 API（写图不可靠）。走与剪贴板同步同一把
    /// 长驻句柄（with_clipboard），不另开实例抢占。同步阻塞调用，
    /// 调用方须放在 spawn_blocking 里。返回图片尺寸供界面反馈。
    /// 失败口径全是人话：文件不在了/解码失败/剪贴板被占用或不可用。
    pub fn copy_image_blocking(&self, path: &std::path::Path) -> Result<(u32, u32), ServiceError> {
        if !path.is_file() {
            return Err(ServiceError::Other("图片文件已不存在，无法复制".into()));
        }
        let img = image::open(path)
            .map_err(|_| ServiceError::Other("这张图片解码失败，无法复制".into()))?;
        let rgba = img.to_rgba8();
        let (w, h) = rgba.dimensions();
        // 尺寸上限保护：超大图 RGBA 展开是 4 字节/像素，5000 万像素
        // 已是 200MB 量级，再大直接拒绝并说明，不把应用拖垮。
        if (w as u64) * (h as u64) > 50_000_000 {
            return Err(ServiceError::Other("图片尺寸过大，无法复制到剪贴板".into()));
        }
        let data = arboard::ImageData {
            width: w as usize,
            height: h as usize,
            bytes: std::borrow::Cow::Owned(rgba.into_raw()),
        };
        match self.with_clipboard(|cb| cb.set_image(data)) {
            Some(Ok(())) => Ok((w, h)),
            Some(Err(_)) => Err(ServiceError::Other(
                "剪贴板正被其他程序占用，请稍后再试".into(),
            )),
            None => Err(ServiceError::Other("系统剪贴板不可用".into())),
        }
    }

    fn emit_clipboard_state(&self, connected: bool) {
        self.emit(Event::ClipboardState {
            local: self.clipboard_local_on(),
            peer: self.clipboard_peer_on(),
            connected,
        });
    }

    /// 切换剪贴板同步开关：落库、即时生效（不用重启）；已连接时立刻通告对方。
    pub async fn set_clipboard_sync(&self, on: bool) -> Result<(), ServiceError> {
        self.storage
            .set_setting("clipboard_sync", if on { "1" } else { "0" })?;
        log::log_line(
            "clipboard",
            &format!("本机剪贴板同步开关：{}", if on { "开启" } else { "关闭" }),
        );
        if let Ok(s) = self.session().await {
            let _ = s
                .conn
                .send(&Frame::Control(Control::ClipboardState { enabled: on }))
                .await;
            self.emit_clipboard_state(true);
        }
        Ok(())
    }

    /// 剪贴板同步触发方式（设置键 clipboard_sync_mode）：auto=复制了
    /// 马上发（现状）；manual=先攒进本机历史缓冲，按快捷键/按钮才发。
    /// 默认 auto；存量值非法时回落 auto。
    pub fn clipboard_sync_mode(&self) -> &'static str {
        match self
            .storage
            .get_setting("clipboard_sync_mode")
            .ok()
            .flatten()
            .as_deref()
        {
            Some("manual") => "manual",
            _ => "auto",
        }
    }

    pub fn set_clipboard_sync_mode(&self, mode: &str) -> Result<(), ServiceError> {
        let mode = if mode == "manual" { "manual" } else { "auto" };
        self.storage.set_setting("clipboard_sync_mode", mode)?;
        log::log_line(
            "clipboard",
            &format!(
                "剪贴板同步方式：{}",
                if mode == "manual" {
                    "手动（按快捷键或按钮才发）"
                } else {
                    "自动（复制了马上发）"
                }
            ),
        );
        Ok(())
    }

    /// 占用时强制同步（设置键 clipboard_force_sync，QA 256）：
    /// 开启后读/写遇剪贴板被占用时在 5 秒窗口内持续重试抢空隙；
    /// 默认关（关 = 旧行为，占用即放弃——同步是旁观者、不硬抢
    /// 的老规矩只被用户亲手打开这个开关时才让路）。
    pub fn clipboard_force_sync(&self) -> bool {
        matches!(
            self.storage
                .get_setting("clipboard_force_sync")
                .ok()
                .flatten()
                .as_deref(),
            Some("1")
        )
    }

    pub fn set_clipboard_force_sync(&self, on: bool) -> Result<(), ServiceError> {
        self.storage
            .set_setting("clipboard_force_sync", if on { "1" } else { "0" })?;
        log::log_line(
            "clipboard",
            &format!(
                "剪贴板占用时强制同步：{}",
                if on {
                    "已开启（占用时 5 秒内持续重试）"
                } else {
                    "已关闭（占用时立即跳过）"
                }
            ),
        );
        Ok(())
    }

    /// 一次同步的条数（设置键 clipboard_sync_count）：只认 1/2/3/5，
    /// 其余一律回落 1（=只发最新一条，与旧行为一致）。
    pub fn clipboard_sync_count(&self) -> usize {
        match self
            .storage
            .get_setting("clipboard_sync_count")
            .ok()
            .flatten()
            .as_deref()
        {
            Some("2") => 2,
            Some("3") => 3,
            Some("5") => 5,
            _ => 1,
        }
    }

    pub fn set_clipboard_sync_count(&self, n: usize) -> Result<(), ServiceError> {
        let n = match n {
            2 | 3 | 5 => n,
            _ => 1,
        };
        self.storage
            .set_setting("clipboard_sync_count", &n.to_string())?;
        log::log_line("clipboard", &format!("剪贴板每次同步条数：最新 {n} 条"));
        Ok(())
    }

    /// 自动同步单份上限（设置键 clip_auto_max_kb，存 KB 整数）：只
    /// 约束自动单条路径。与其他剪贴板设置同口径——每次直读设置
    /// 库，改完即时生效、不用重启；非法/缺失落默认 64KB。
    pub fn clipboard_auto_max_kb(&self) -> usize {
        parse_clip_max_kb(
            self.storage
                .get_setting("clip_auto_max_kb")
                .ok()
                .flatten()
                .as_deref(),
        )
    }

    /// 自动同步单份上限（字节口径，大小门用）。
    pub fn clipboard_auto_max_bytes(&self) -> usize {
        self.clipboard_auto_max_kb() * 1024
    }

    pub fn set_clipboard_auto_max_kb(&self, kb: usize) -> Result<(), ServiceError> {
        let kb = clamp_clip_max_kb(kb as i64);
        self.storage
            .set_setting("clip_auto_max_kb", &kb.to_string())?;
        log::log_line("clipboard", &format!("剪贴板自动同步上限：{kb} KB"));
        Ok(())
    }

    /// 手动同步单份上限（设置键 clip_manual_max_kb，存 KB 整数）：
    /// 约束手动/批量发送路径。接收侧不跟它走（始终 2MB 硬顶）。
    pub fn clipboard_manual_max_kb(&self) -> usize {
        parse_clip_max_kb(
            self.storage
                .get_setting("clip_manual_max_kb")
                .ok()
                .flatten()
                .as_deref(),
        )
    }

    /// 手动同步单份上限（字节口径，大小门用）。
    pub fn clipboard_manual_max_bytes(&self) -> usize {
        self.clipboard_manual_max_kb() * 1024
    }

    pub fn set_clipboard_manual_max_kb(&self, kb: usize) -> Result<(), ServiceError> {
        let kb = clamp_clip_max_kb(kb as i64);
        self.storage
            .set_setting("clip_manual_max_kb", &kb.to_string())?;
        log::log_line("clipboard", &format!("剪贴板手动同步上限：{kb} KB"));
        Ok(())
    }

    /// 手动同步快捷键（设置键 clipboard_sync_hotkey，显示格式如
    /// "Ctrl+Alt+V"）：默认 Ctrl+Alt+V；空值回落默认。
    pub fn clipboard_sync_hotkey(&self) -> String {
        self.storage
            .get_setting("clipboard_sync_hotkey")
            .ok()
            .flatten()
            .filter(|s| !s.trim().is_empty())
            .unwrap_or_else(|| "Ctrl+Alt+V".to_string())
    }

    pub fn set_clipboard_sync_hotkey(&self, hotkey: &str) -> Result<(), ServiceError> {
        self.storage.set_setting("clipboard_sync_hotkey", hotkey)?;
        log::log_line("clipboard", &format!("剪贴板手动同步快捷键：{hotkey}"));
        Ok(())
    }

    /// 把一批剪贴板内容按时间正序（旧→新）依次发给对方，返回实际
    /// 发出的条数。逐条走既有口径：超手动同步上限跳过并记日志、
    /// 发送成功才登记（note_sent，整批哈希全进发送登记——对方
    /// 回声抑制的第一道闸）。图片不走自动单条路径的出站延后
    /// （#18）：批量里除最新一条外都是「补发的历史」，再延后只
    /// 会乱序；手动触发更是用户明确指令，不让行。
    async fn send_clip_contents(
        &self,
        session: &Arc<PeerSession>,
        items: Vec<ClipContent>,
    ) -> usize {
        let manual_max = self.clipboard_manual_max_bytes();
        let mut sent = 0usize;
        for content in items {
            let hash = content.hash();
            let ok = match content {
                ClipContent::Text(text) => {
                    if clip_over_limit(text.len(), manual_max) {
                        log::log_line(
                            "clipboard",
                            &format!(
                                "剪贴板文字 {} 字节，超过手动同步上限 {}，跳过同步",
                                text.len(),
                                clip_limit_label(manual_max)
                            ),
                        );
                        false
                    } else {
                        session
                            .conn
                            .send(&Frame::Control(Control::ClipboardText {
                                hash: hash.clone(),
                                text,
                            }))
                            .await
                            .is_ok()
                    }
                }
                ClipContent::Image {
                    width,
                    height,
                    rgba,
                } => {
                    let digest = clip_image_digest(width, height, &rgba);
                    let compressed = zstd_compress(&rgba).filter(|c| c.len() < rgba.len());
                    let (data, comp_algo) = match &compressed {
                        Some(c) => (c.clone(), COMP_ZSTD),
                        None => (rgba, COMP_NONE),
                    };
                    if clip_over_limit(data.len(), manual_max) {
                        log::log_line(
                            "clipboard",
                            &format!(
                                "剪贴板图片 {width}x{height}（发送大小 {} 字节），超过手动同步上限 {}，跳过同步",
                                data.len(),
                                clip_limit_label(manual_max)
                            ),
                        );
                        false
                    } else {
                        session
                            .conn
                            .send(&Frame::ClipboardImage(ClipboardImage {
                                hash: digest,
                                width,
                                height,
                                compression: comp_algo,
                                data,
                            }))
                            .await
                            .is_ok()
                    }
                }
            };
            if ok {
                let mut g = self.clip_guard.lock().await;
                g.note_sent(hash);
                sent += 1;
            }
        }
        sent
    }

    /// 手动同步一次（快捷键与设置页按钮共用）：把本机历史缓冲里
    /// 最新 N 条（N=同步条数设置）按序发给对方。未连接/任一侧未开/
    /// 没攒到内容时不发送、只打日志并把原因如实返回给界面提示。
    pub async fn sync_clipboard_now(self: &Arc<Self>) -> ManualSyncOutcome {
        if !self.clipboard_local_on() {
            log::log_line("clipboard", "手动同步未发出：本机剪贴板同步未开启");
            return ManualSyncOutcome::LocalOff;
        }
        let session = match self.session().await {
            Ok(s) => s,
            Err(_) => {
                log::log_line("clipboard", "手动同步未发出：尚未连接设备");
                return ManualSyncOutcome::NotConnected;
            }
        };
        if !self.clipboard_peer_on() {
            log::log_line("clipboard", "手动同步未发出：对方未开启剪贴板同步");
            return ManualSyncOutcome::PeerOff;
        }
        // v1.0.4 #6：触发时先现读一次剪贴板（500ms 截止、读不到不硬
        // 等），读到的新内容以它为准——旧行为只发历史存货，剪贴板被
        // 占用期间复制的内容进不了历史，按快捷键只能发旧货、观感像
        // 没触发。现读被占用则明确 Occupied，绝不静默发旧货装样子；
        // 现读走与监视同一套裁决（poll_decide），回声不回发、无变化
        // 不重复记。读超时/任务失败 = 这次没读到（多半正是被占用卡
        // 住），同样按 Occupied 收尾、绝不回落历史发旧货（第三方评审
        // 采纳：回落发旧货正是 #6 投诉的形态本身）。
        {
            // QA 256：强制同步开启时现读走 5 秒占用重试，外层截止
            // 放宽到 5.6 秒容纳整个窗口；关闭时维持旧版 500ms。
            let force = self.clipboard_force_sync();
            let node = self.clone();
            let fresh = tokio::time::timeout(
                std::time::Duration::from_millis(if force { 5600 } else { 500 }),
                tokio::task::spawn_blocking(move || node.read_clipboard_maybe_force(force)),
            )
            .await;
            if !matches!(fresh, Ok(Ok(_))) {
                log::log_line(
                    "clipboard",
                    if force {
                        "手动同步未发出：现读剪贴板超时（5 秒内多次重试没读到，可能被其他程序占用），这次没读到新内容"
                    } else {
                        "手动同步未发出：现读剪贴板超时（500ms 内没读到，可能被其他程序占用），这次没读到新内容"
                    },
                );
                return ManualSyncOutcome::Occupied;
            }
            if let Ok(Ok(Some(read))) = fresh {
                if read.occupied && read.content.is_none() {
                    let owner = clipboard_holder_desc()
                        .map(|o| format!("（占用者：{o}）"))
                        .unwrap_or_default();
                    log::log_line(
                        "clipboard",
                        &format!(
                            "手动同步未发出：现读剪贴板被其他程序占用{owner}{}，这次没读到新内容",
                            if force {
                                "，强制同步重试 5 秒仍未拿到"
                            } else {
                                ""
                            }
                        ),
                    );
                    return ManualSyncOutcome::Occupied;
                }
                if let Some(content) = read.content {
                    let seq = read.seq;
                    let mut g = self.clip_guard.lock().await;
                    if matches!(g.poll_decide(&content, seq), ClipPollDecision::Send) {
                        g.note_history(content);
                    }
                }
            }
        }
        let items = {
            let g = self.clip_guard.lock().await;
            g.history_latest(self.clipboard_sync_count())
        };
        if items.is_empty() {
            log::log_line(
                "clipboard",
                "手动同步未发出：还没有攒到可同步的内容（先复制点东西）",
            );
            return ManualSyncOutcome::Empty;
        }
        let sent = self.send_clip_contents(&session, items).await;
        if sent == 0 {
            log::log_line("clipboard", "手动同步未发出：内容超限或发送失败");
            return ManualSyncOutcome::Empty;
        }
        log::log_line("clipboard", &format!("手动同步：已发出最新 {sent} 条"));
        ManualSyncOutcome::Sent(sent)
    }

    /// 本机剪贴板监视任务（随会话启动、会话结束自动退出）：每 700ms 轮询一次。
    /// 隐私底线：本机开关关闭时连读都不读；对方未开启时读了也不发，同样不读。
    ///
    /// 基线规矩（v2.6.1，用户裁定「同步不得影响任何电脑本身的功能」）：
    /// 每次（重新）进入「双方都开」状态时，先把本机当前剪贴板登记为基线
    /// （只记哈希、绝不发送），之后只同步基线之后新复制的内容。旧行为在
    /// 每次重连时把连接前就躺在剪贴板里的旧内容无条件推给对方、写进对方
    /// 剪贴板，会顶掉对方刚复制的东西（真机实证：同一段文字随重连被重写
    /// 5 次）——基线制从根上消除。
    fn spawn_clipboard_poll(self: &Arc<Self>, session: Arc<PeerSession>) {
        let node = self.clone();
        tokio::spawn(async move {
            let mut ticker = tokio::time::interval(std::time::Duration::from_millis(700));
            ticker.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Skip);
            let mut primed = false;
            loop {
                ticker.tick().await;
                // 会话已断开或已被新会话替换：退出监视
                let alive = {
                    let guard = node.peer.lock().await;
                    matches!(&*guard, Some(cur) if Arc::ptr_eq(cur, &session))
                };
                if !alive {
                    break;
                }
                if !node.clipboard_local_on() || !node.clipboard_peer_on() {
                    // 任一侧关掉后，下次再进入双开状态要重新立基线
                    primed = false;
                    continue;
                }
                if !primed {
                    node.clipboard_prime().await;
                    primed = true;
                    continue;
                }
                node.clipboard_poll_once(&session).await;
            }
        });
    }

    /// 立基线：读一次本机剪贴板，把内容哈希登记为已见（不发送、不写入）。
    async fn clipboard_prime(self: &Arc<Self>) {
        let force = self.clipboard_force_sync();
        let node = self.clone();
        let read = tokio::task::spawn_blocking(move || node.read_clipboard_maybe_force(force))
            .await
            .ok()
            .flatten();
        if let Some(ClipRead {
            content: Some(content),
            seq,
            ..
        }) = read
        {
            let mut g = self.clip_guard.lock().await;
            g.local_seen = Some(content.hash());
            g.note_seq(seq);
            // 手动模式例外（用户裁定）：基线内容只登记、绝不自动发，
            // 但要进历史缓冲——用户连上之后按快捷键主动发它，正是
            // 手动模式的意义。自动模式不种：基线之前的旧内容不许
            // 借「多条同步」溜出去（重连不重推旧内容的规矩不破）。
            if self.clipboard_sync_mode() == "manual" {
                g.note_history(content);
            }
        }
        log::log_verbose(
            "clipboard",
            "剪贴板同步基线已建立：只同步此后新复制的内容，重连不重推旧内容",
        );
    }

    /// 一次监视：读本机剪贴板，内容变了且不是刚从对方写入的才发送。
    async fn clipboard_poll_once(self: &Arc<Self>, session: &Arc<PeerSession>) {
        // 剪贴板读取是同步系统调用，放阻塞线程执行，避免卡住异步运行时
        // QA 256：强制同步开启时这次读本身已在阻塞线程里重试了 5 秒
        let force = self.clipboard_force_sync();
        let node = self.clone();
        let read = tokio::task::spawn_blocking(move || node.read_clipboard_maybe_force(force))
            .await
            .ok()
            .flatten();
        let Some(read) = read else { return };
        if read.occupied && read.content.is_none() {
            // 被其他程序占用读不到：留痕但限频（每分钟至多一条）
            let mut g = self.clip_guard.lock().await;
            let due = g
                .last_read_fail_log
                .map(|t| t.elapsed() >= std::time::Duration::from_secs(60))
                .unwrap_or(true);
            if due {
                g.last_read_fail_log = Some(std::time::Instant::now());
                drop(g);
                let owner = clipboard_holder_desc()
                    .map(|o| format!("（占用者：{o}）"))
                    .unwrap_or_default();
                log::log_line(
                    "clipboard",
                    &format!(
                        "读取本机剪贴板失败：剪贴板被其他程序占用{owner}，{}",
                        if force {
                            "强制同步重试 5 秒仍未拿到，本轮跳过"
                        } else {
                            "本轮跳过（不重试）"
                        }
                    ),
                );
            }
            return;
        }
        let seq = read.seq;
        let Some(content) = read.content else { return };
        let hash = content.hash();
        let decision = {
            let mut g = self.clip_guard.lock().await;
            let d = g.poll_decide(&content, seq);
            if matches!(d, ClipPollDecision::Send) {
                // 本机新复制：先记进历史缓冲（自动多条与手动触发共用，
                // 只存内存、退出即清，绝不落盘）
                g.note_history(content.clone());
            }
            d
        };
        match decision {
            ClipPollDecision::Unchanged => return, // 没变化
            ClipPollDecision::SyncEcho => {
                // 同步写入本机的内容（含系统格式转换后的形态）：
                // 基线已在裁决里推进，绝不回发（#16 防回环核心）
                log::log_verbose("clipboard", "剪贴板监视：读到的是同步写入的内容，不回发");
                return;
            }
            ClipPollDecision::Send => {}
        }
        // 手动模式：只观察不发送——推进基线（不进发送登记，还没发
        // 出去），内容已在历史缓冲里攒着，等快捷键/按钮触发。
        if self.clipboard_sync_mode() == "manual" {
            let mut g = self.clip_guard.lock().await;
            g.note_observed(hash);
            g.note_seq(seq);
            drop(g);
            log::log_verbose(
                "clipboard",
                "剪贴板监视（手动模式）：新内容已攒入待同步，未发送",
            );
            return;
        }
        // 自动模式且条数 >1：最新 N 条按时间正序整批发出。N=1 走下方
        // 既有单条路径，行为与旧版完全一致（含图片出站延后 #18）。
        let count = self.clipboard_sync_count();
        if count > 1 {
            let items = {
                let g = self.clip_guard.lock().await;
                g.history_latest(count)
            };
            let sent = self.send_clip_contents(session, items).await;
            if sent > 0 {
                let mut g = self.clip_guard.lock().await;
                g.note_seq(seq);
                drop(g);
                log::log_line("clipboard", &format!("剪贴板同步：已发送最新 {sent} 条"));
            }
            return;
        }
        let auto_max = self.clipboard_auto_max_bytes();
        match content {
            ClipContent::Text(text) => {
                if clip_over_limit(text.len(), auto_max) {
                    log::log_line(
                        "clipboard",
                        &format!(
                            "剪贴板文字 {} 字节，超过自动同步上限 {}，跳过自动同步",
                            text.len(),
                            clip_limit_label(auto_max)
                        ),
                    );
                    return;
                }
                // 让行（#18，QA 268 起文字与图片同规）：出站繁忙先延
                // 后，不登记已发/序号账，下一拍重试；连延到上限强发。
                let lag = session.conn.outbound_lag();
                {
                    let mut g = self.clip_guard.lock().await;
                    if let ClipDefer::Defer { first } = g.defer_verdict(&hash, lag) {
                        if first {
                            log::log_verbose(
                                "clipboard",
                                "剪贴板文字延后发送：出站队列繁忙（背景优先级）",
                            );
                        }
                        return;
                    }
                }
                let n = text.len();
                // 发送登记在发送成功后才记（第三方评审采纳）：先登记
                // 再发送的话，发送失败这一份就永远不会重试、静默丢失。
                if session
                    .conn
                    .send(&Frame::Control(Control::ClipboardText {
                        hash: hash.clone(),
                        text,
                    }))
                    .await
                    .is_ok()
                {
                    let mut g = self.clip_guard.lock().await;
                    g.note_sent(hash);
                    g.note_seq(seq);
                    log::log_verbose("clipboard", &format!("剪贴板同步：已发送文字（{n} 字节）"));
                }
            }
            ClipContent::Image {
                width,
                height,
                rgba,
            } => {
                // 位图先 zstd 压缩（截图类内容压缩率高），上限按实际发送大小算
                let digest = clip_image_digest(width, height, &rgba);
                let (data, comp_algo) = clip_image_payload(rgba);
                if clip_over_limit(data.len(), auto_max) {
                    log::log_line(
                        "clipboard",
                        &format!(
                            "剪贴板图片 {width}x{height}（发送大小 {} 字节），超过自动同步上限 {}，跳过自动同步",
                            data.len(),
                            clip_limit_label(auto_max)
                        ),
                    );
                    return;
                }
                // 背景优先级（#18）：出站繁忙先延后，别去和聊天/控制帧
                // 抢无线电；延后期间不登记 last_seen，下一拍内容还在就
                // 重试，用户若已复制新内容则自然换成新内容。连延到上
                // 限后照常发送，不许饿死（裁决见 defer_verdict）。
                let lag = session.conn.outbound_lag();
                {
                    let mut g = self.clip_guard.lock().await;
                    if let ClipDefer::Defer { first } = g.defer_verdict(&hash, lag) {
                        if first {
                            log::log_verbose(
                                "clipboard",
                                "剪贴板图片延后发送：出站队列繁忙（背景优先级）",
                            );
                        }
                        return;
                    }
                }
                let n = data.len();
                let frame = Frame::ClipboardImage(ClipboardImage {
                    hash: digest,
                    width,
                    height,
                    compression: comp_algo,
                    data,
                });
                // 发送登记同样在发送成功后才记（评审采纳，同文字路径）
                if session.conn.send(&frame).await.is_ok() {
                    let mut g = self.clip_guard.lock().await;
                    g.note_sent(hash);
                    g.note_seq(seq);
                    log::log_line(
                        "clipboard",
                        &format!("剪贴板同步：已发送图片（{width}x{height}，{n} 字节）"),
                    );
                }
            }
        }
    }

    /// 收到对方剪贴板图片帧：校验尺寸、解压成 RGBA 后走统一应用路径。
    async fn apply_remote_clipboard_image(self: &Arc<Self>, img: ClipboardImage) {
        let ClipboardImage {
            width,
            height,
            compression,
            data,
            ..
        } = img;
        if data.len() > CLIPBOARD_MAX_BYTES {
            log::log_line(
                "clipboard",
                &format!(
                    "收到对方剪贴板图片（{} 字节），超过 2MB 上限，已忽略",
                    data.len()
                ),
            );
            return;
        }
        // RGBA 长度必须与宽高严格对应，且给解压结果设 64MB 安全上限防异常帧
        let expect = (width as u64)
            .checked_mul(height as u64)
            .and_then(|n| n.checked_mul(4));
        let rgba = if compression == COMP_ZLIB_LEGACY {
            // 旧版 zlib 图片：对方版本较旧，本版不再解，忽略并在日志注明
            log::log_line(
                "clipboard",
                "收到对方剪贴板图片（旧版 zlib 压缩），对方版本较旧，已忽略",
            );
            return;
        } else if compression == COMP_ZSTD {
            match tokio::task::spawn_blocking(move || {
                use std::io::Read as _;
                let mut dec = zstd::stream::read::Decoder::new(&data[..])?;
                let mut out = Vec::new();
                let mut limited = (&mut dec).take(64 * 1024 * 1024 + 1);
                limited.read_to_end(&mut out).map(|_| out)
            })
            .await
            {
                Ok(Ok(v)) => v,
                _ => {
                    log::log_line("clipboard", "收到对方剪贴板图片，解压失败，已忽略");
                    return;
                }
            }
        } else if compression == COMP_NONE {
            data
        } else {
            log::log_line(
                "clipboard",
                &format!("收到对方剪贴板图片，不认识的压缩算法（标志 {compression}），已忽略"),
            );
            return;
        };
        if expect != Some(rgba.len() as u64) || rgba.len() > 64 * 1024 * 1024 {
            log::log_line(
                "clipboard",
                &format!(
                    "收到对方剪贴板图片，尺寸不符（{width}x{height} 期望 {expect:?} 字节，实际 {}），已忽略",
                    rgba.len()
                ),
            );
            return;
        }
        self.apply_remote_clipboard(ClipContent::Image {
            width,
            height,
            rgba,
        })
        .await;
    }

    /// 把对方的一份剪贴板内容写入本机剪贴板（本机没开同步则绝不写），
    /// 并登记其哈希：本机监视到这份内容时不会再把它发回去。
    async fn apply_remote_clipboard(self: &Arc<Self>, content: ClipContent) {
        if !self.clipboard_local_on() {
            log::log_verbose("clipboard", "收到对方剪贴板内容，但本机未开启同步，已忽略");
            return;
        }
        if let ClipContent::Text(t) = &content {
            if t.len() > CLIPBOARD_MAX_BYTES {
                log::log_line(
                    "clipboard",
                    &format!("收到对方剪贴板文字 {} 字节，超过 2MB 上限，已忽略", t.len()),
                );
                return;
            }
        }
        // 永不写空（#8）：空文字/零尺寸图片一律不应用——把空内容写进
        // 剪贴板等于清空用户剪贴板，红线不许。
        match &content {
            ClipContent::Text(t) if t.is_empty() => {
                log::log_verbose("clipboard", "收到对方空文字剪贴板内容，已忽略（永不写空）");
                return;
            }
            ClipContent::Image {
                width,
                height,
                rgba,
            } if *width == 0 || *height == 0 || rgba.is_empty() => {
                log::log_verbose("clipboard", "收到对方空图片剪贴板内容，已忽略（永不写空）");
                return;
            }
            _ => {}
        }
        let hash = content.hash();
        let kind = content.kind();
        let desc = match &content {
            ClipContent::Text(t) => format!("文字（{} 字节）", t.len()),
            ClipContent::Image { width, height, .. } => format!("图片（{width}x{height}）"),
        };
        let last_seen_snapshot;
        {
            let mut g = self.clip_guard.lock().await;
            // #16 状态机裁决：回声（本机发出去过的）直接丢弃不写——
            // 写了会在系统剪贴板历史里把同一内容记第二遍；本机已是
            // 这份内容（或刚应用过等价内容）同样不重复写。
            match g.apply_decide(&content) {
                ClipApplyDecision::EchoDrop => {
                    log::log_line(
                        "clipboard",
                        "收到对方回传的本机内容（回声），已丢弃、不写入本机剪贴板",
                    );
                    return;
                }
                ClipApplyDecision::AlreadyLocal => {
                    g.note_applied(content.clone(), Some(hash.clone()));
                    log::log_verbose(
                        "clipboard",
                        "收到对方剪贴板内容，与本机当前内容相同，跳过写入",
                    );
                    return;
                }
                ClipApplyDecision::Proceed => {}
            }
            // 上次写入失败后的退让期内：直接丢弃，绝不重试硬抢系统剪贴板
            if g.write_backoff_until
                .map(|t| t > std::time::Instant::now())
                .unwrap_or(false)
            {
                log::log_verbose("clipboard", "剪贴板写入退让中，丢弃本条远端内容（不重试）");
                return;
            }
            last_seen_snapshot = g.local_seen.clone();
        }
        // 读→比→写→验在同一个阻塞任务里一次完成（见 clip_apply_atomic）
        // QA 256：强制同步开启时占用类失败在阻塞任务里重试 5 秒再收尾
        let written = content.clone();
        let force = self.clipboard_force_sync();
        let node = self.clone();
        let result = tokio::task::spawn_blocking(move || {
            node.apply_clipboard_maybe_force(&written, last_seen_snapshot.as_deref(), force)
        })
        .await;
        match result {
            Ok((ClipApplyOutcome::Written { readback_hash }, writes)) => {
                let n = {
                    let mut g = self.clip_guard.lock().await;
                    g.write_count += writes;
                    // 应用登记：本体 + 线缆哈希 + 回读哈希一并钉死
                    g.note_applied(content, readback_hash);
                    g.write_count
                };
                log::log_line(
                    "clipboard",
                    &format!("剪贴板同步：已写入对方{desc}（本进程第 {n} 次剪贴板写入）"),
                );
                self.emit(Event::ClipboardSynced {
                    kind: kind.to_string(),
                });
            }
            Ok((ClipApplyOutcome::SkippedSame, _)) => {
                // 本机已是这份内容：只更新应用登记，不重复写
                let mut g = self.clip_guard.lock().await;
                g.note_applied(content, Some(hash));
                log::log_verbose(
                    "clipboard",
                    "收到对方剪贴板内容，本机已是该内容，未重复写入",
                );
            }
            Ok((ClipApplyOutcome::SkippedLocalNewer, _)) => {
                // 本机用户刚复制的新内容优先：不写、不登记应用账——
                // 本机监视下一拍会把用户的新内容同步给对方（最新者胜）。
                log::log_line(
                    "clipboard",
                    "收到对方剪贴板内容，但本机刚被复制了新内容，本机优先、未覆盖",
                );
            }
            Ok((ClipApplyOutcome::Failed(e), writes)) => {
                let mut g = self.clip_guard.lock().await;
                g.write_count += writes;
                drop(g);
                self.clip_write_failed(&e).await;
            }
            Err(e) => {
                self.clip_write_failed(&e.to_string()).await;
            }
        }
    }

    /// 写本机剪贴板失败的统一收尾：记日志 + 进入 30 秒退让期。
    /// 失败多半是剪贴板被其他程序占用——同步是旁观者，退让不重试，
    /// 绝不许因为同步把用户本机的复制粘贴搞坏（用户 2026-11-21 裁定）。
    async fn clip_write_failed(&self, err: &str) {
        {
            let mut g = self.clip_guard.lock().await;
            g.write_backoff_until =
                Some(std::time::Instant::now() + std::time::Duration::from_secs(30));
        }
        log::log_line(
            "clipboard",
            &format!("写入本机剪贴板失败：{err}（30 秒内不再尝试写入，不重试）"),
        );
    }

    // ---------- 文件传输 ----------
    /// 发送文件：流式分片、断点续传、选择性压缩。返回传输 ID。
    pub async fn send_file(&self, path: &Path) -> Result<String, ServiceError> {
        let session = self.session().await?;
        let ann = self.announce_file_send(&session, path).await?;
        let msg_id = ann.msg_id.clone();
        let prep = match self.complete_file_send(&session, ann).await {
            Ok(p) => p,
            Err(e) => {
                // 哈希/读文件失败：气泡已经上屏，按发送失败收尾
                // （与传输主体出错同口径），错误照旧抛给调用方。
                self.fail_file_send_before_start(&msg_id, None);
                return Err(e);
            }
        };
        let run = self
            .run_file_transfer(
                &session,
                &prep.path,
                prep.name.clone(),
                prep.size,
                prep.sha.clone(),
                prep.transfer_id.clone(),
                prep.msg_id.clone(),
                None,
                false,
                None,
            )
            .await?;
        let tid = prep.transfer_id.clone();
        self.finish_file_send(&prep, run).await;
        Ok(tid)
    }

    /// 批量发送文件（v1.0.4 #8 排队环）：先把整批消息全部落库上屏、
    /// 逐个发「排队中」状态（前端据此给每个气泡挂灰色等待环），然后
    /// 按序逐个真传——与旧前端逐个 invoke 的语义一致：单个失败记入
    /// 返回的说明列表、不堵后面。返回逐个的失败说明（空 = 全部发出）。
    pub async fn send_files_batch(&self, paths: &[PathBuf]) -> Vec<String> {
        let mut errors = Vec::new();
        let session = match self.session().await {
            Ok(s) => s,
            Err(e) => {
                return paths
                    .iter()
                    .map(|p| {
                        format!(
                            "文件「{}」发送失败：{e}",
                            p.file_name()
                                .map(|s| s.to_string_lossy().to_string())
                                .unwrap_or_else(|| p.to_string_lossy().to_string())
                        )
                    })
                    .collect();
            }
        };
        // 第一段（QA 267）：整批先宣布——消息全部落库上屏、每个
        // 文件的哈希随即在后台开算，气泡不再被整文件首读门控。
        let mut announced: Vec<AnnouncedFileSend> = Vec::with_capacity(paths.len());
        for p in paths {
            match self.announce_file_send(&session, p).await {
                Ok(ann) => announced.push(ann),
                Err(e) => errors.push(format!(
                    "文件「{}」发送失败：{e}",
                    p.file_name()
                        .map(|s| s.to_string_lossy().to_string())
                        .unwrap_or_else(|| p.to_string_lossy().to_string())
                )),
            }
        }
        // 第二段：逐个等哈希落地、补全记录并挂「排队中」环；哈希
        // 失败的当场按发送失败收尾、不堵后面。
        let mut prepared: Vec<PreparedFileSend> = Vec::with_capacity(announced.len());
        for ann in announced {
            let name = ann.name.clone();
            let msg_id = ann.msg_id.clone();
            match self.complete_file_send(&session, ann).await {
                Ok(prep) => {
                    self.emit(Event::TransferState {
                        transfer_id: prep.transfer_id.clone(),
                        state: "queued".into(),
                        msg_id: prep.msg_id.clone(),
                    });
                    prepared.push(prep);
                }
                Err(e) => {
                    self.fail_file_send_before_start(&msg_id, None);
                    errors.push(format!("文件「{name}」发送失败：{e}"));
                }
            }
        }
        for prep in &prepared {
            // 排队期间被用户取消：不发要约、直接按取消收尾
            if self.take_cancelled(&prep.transfer_id).await {
                self.finish_cancelled(&prep.transfer_id, &prep.msg_id).await;
                continue;
            }
            match self
                .run_file_transfer(
                    &session,
                    &prep.path,
                    prep.name.clone(),
                    prep.size,
                    prep.sha.clone(),
                    prep.transfer_id.clone(),
                    prep.msg_id.clone(),
                    None,
                    false,
                    None,
                )
                .await
            {
                Ok(run) => self.finish_file_send(prep, run).await,
                Err(e) => {
                    // 传输主体出错（如会话中断）：消息标失败并清掉
                    // 气泡上的环，失败记入说明；后面的照常逐个尝试
                    self.fail_file_send_before_start(&prep.msg_id, Some(&prep.transfer_id));
                    errors.push(format!("文件「{}」发送失败：{e}", prep.name));
                }
            }
        }
        errors
    }

    /// 宣布一个待发文件（QA 267 第一段）：只读元数据、落文件记录
    /// （哈希先空）与消息并发 MessageNew——点发送气泡即上屏，不再
    /// 等整文件首读。哈希随即在 spawn_blocking 里开算（不占异步
    /// 运行时、不排在任何其他工作后面），由 complete_file_send 收。
    /// send_file 与 send_files_batch 共用。
    async fn announce_file_send(
        &self,
        session: &Arc<PeerSession>,
        path: &Path,
    ) -> Result<AnnouncedFileSend, ServiceError> {
        let meta = std::fs::metadata(path)?;
        let size = meta.len();
        let name = path
            .file_name()
            .map(|s| s.to_string_lossy().to_string())
            .ok_or_else(|| ServiceError::Other("文件名无效".into()))?;
        let file_id = new_id();
        self.storage.save_file(&FileMeta {
            id: file_id.clone(),
            name: name.clone(),
            size,
            sha256: String::new(),
            path: path.to_string_lossy().to_string(),
            mime: None,
        })?;
        // P0-2：已发送文件的原路径记入 asset 白名单，气泡/查看器预览才放行。
        self.register_asset_path(path);
        let mut msg = Message {
            id: new_id(),
            conversation_id: session.conversation_id.clone(),
            sender: Sender::Me,
            kind: MessageKind::File,
            body: name.clone(),
            file_id: Some(file_id.clone()),
            reply_to: None,
            status: MessageStatus::Sending,
            created_at: now_ms(),
            seq: 0,
        };
        msg.seq = self.storage.insert_message(&msg)?;
        self.emit(Event::MessageNew(msg.clone()));
        // 气泡已上屏，哈希立刻在阻塞池开算：仍是 1MB 缓冲流式
        // 算法，耗时随结果带回供计时日志（真机被杀毒拖慢时可见）。
        let hash_path = path.to_path_buf();
        let hash_task = tokio::task::spawn_blocking(move || {
            let t0 = std::time::Instant::now();
            sha256_file(&hash_path).map(|sha| (sha, t0.elapsed().as_millis()))
        });
        Ok(AnnouncedFileSend {
            msg_id: msg.id,
            file_id,
            name,
            size,
            path: path.to_path_buf(),
            hash_task,
        })
    }

    /// 补全一个已宣布的待发文件（QA 267 第二段）：等后台哈希落地、
    /// 记一行计时日志、回写文件记录、派生传输 ID。哈希失败原样
    /// 上抛，调用方按发送失败收尾（fail_file_send_before_start）。
    async fn complete_file_send(
        &self,
        session: &Arc<PeerSession>,
        ann: AnnouncedFileSend,
    ) -> Result<PreparedFileSend, ServiceError> {
        let (sha, hash_ms) = ann
            .hash_task
            .await
            .map_err(|_| ServiceError::Other("哈希任务异常结束".into()))??;
        log::log_line(
            "files",
            &format!(
                "essential: 发送哈希计时 {}（{} 字节）：耗时 {} ms",
                ann.name, ann.size, hash_ms
            ),
        );
        self.storage.update_file_sha256(&ann.file_id, &sha)?;
        let transfer_id = derive_transfer_id(&sha, &session.peer.device_id);
        Ok(PreparedFileSend {
            msg_id: ann.msg_id,
            name: ann.name,
            size: ann.size,
            sha,
            transfer_id,
            path: ann.path,
        })
    }

    /// 起传前的失败收尾：消息标 Failed 并清掉气泡上的环。传输 ID
    /// 还没派生（哈希失败）时传 None——前端按 msg_id 单独记账落定
    /// （与「从未真正启动的传输」补终态同一口径）。
    fn fail_file_send_before_start(&self, msg_id: &str, transfer_id: Option<&str>) {
        let _ = self
            .storage
            .update_message_status(msg_id, MessageStatus::Failed);
        self.emit(Event::MessageStatus {
            id: msg_id.to_string(),
            status: MessageStatus::Failed,
        });
        self.emit(Event::TransferState {
            transfer_id: transfer_id.unwrap_or("").to_string(),
            state: "cancelled".into(),
            msg_id: msg_id.to_string(),
        });
    }

    /// 一次文件发送跑完后按结果收尾（完成日志、消息状态、状态事件）：
    /// send_file 与批量发送共用，口径与旧单发完全一致。Cancelled 时
    /// run_file_transfer 内部已走 finish_cancelled，这里不重复处理。
    async fn finish_file_send(&self, prep: &PreparedFileSend, run: TransferRun) {
        let (name, size, transfer_id, msg_id) =
            (&prep.name, prep.size, &prep.transfer_id, &prep.msg_id);
        match run {
            TransferRun::Cancelled { .. } => {}
            TransferRun::Done {
                ok,
                save_failed,
                wire_bytes,
                used_compression,
                started,
            } => {
                if ok {
                    log::log_line(
                        "files",
                        &format!(
                            "文件发送完成：{name}，原始 {size} 字节，空中 {wire_bytes} 字节，耗时 {} 毫秒，压缩 {}",
                            started.elapsed().as_millis(),
                            if used_compression { COMPRESSION_LABEL } else { "无" }
                        ),
                    );
                    let _ = self
                        .storage
                        .update_message_status(msg_id, MessageStatus::Delivered);
                    // 状态事件补发：文件消息没有 Delivered 控制帧回执，
                    // 不发事件前端气泡会一直停在「发送中」（v2.5.2 前的老缺口）
                    self.emit(Event::MessageStatus {
                        id: msg_id.clone(),
                        status: MessageStatus::Delivered,
                    });
                    self.emit(Event::TransferState {
                        transfer_id: transfer_id.clone(),
                        state: "done".into(),
                        msg_id: msg_id.clone(),
                    });
                } else {
                    let _ = self
                        .storage
                        .update_message_status(msg_id, MessageStatus::Failed);
                    self.emit(Event::MessageStatus {
                        id: msg_id.clone(),
                        status: MessageStatus::Failed,
                    });
                    self.emit(Event::TransferState {
                        transfer_id: transfer_id.clone(),
                        state: if save_failed {
                            "save_failed".into()
                        } else {
                            "verify_failed".into()
                        },
                        msg_id: msg_id.clone(),
                    });
                }
            }
        }
    }

    /// 单个文件的线上发送主体（要约→确认→分片→校验）：send_file 与
    /// send_image_group 共用。msg_id 是进度/状态事件的回指 ID（单文件
    /// 时是文件消息 ID，图片组时是成员 ID）；group 为图片组归属。
    /// 本函数不碰消息状态——调用方按结果收尾（组消息是多成员聚合）。
    #[allow(clippy::too_many_arguments)]
    async fn run_file_transfer(
        &self,
        session: &Arc<PeerSession>,
        path: &Path,
        name: String,
        size: u64,
        sha: String,
        transfer_id: String,
        msg_id: String,
        group: Option<GroupRef>,
        update_pkg: bool,
        gate: Option<Arc<FetchGate>>,
    ) -> Result<TransferRun, ServiceError> {
        // v1.0.8 评审：清掉上一轮同 ID 传输残留的对端取消起因——
        // 本轮要约尚未发出，先于本轮到达的起因标记只可能属于上一
        // 轮（已结束/从未开跑的传输被对端取消时无人消费该标记）。
        // 开跑前被取消的组/批量成员走不到这里：队列检查已直接
        // finish_cancelled 收尾。
        self.peer_cancelled.lock().await.remove(&transfer_id);
        if let Ok(mut m) = self.send_active.lock() {
            m.insert(transfer_id.clone(), msg_id.clone());
        }
        let _guard = SendActiveGuard {
            map: self.send_active.clone(),
            transfer_id: transfer_id.clone(),
        };
        // QA 247：登记本轮取消唤醒，守卫随收尾注销（与 send_active 同生命周期）
        let cancel_notify = Arc::new(tokio::sync::Notify::new());
        if let Ok(mut m) = self.send_cancel.lock() {
            m.insert(transfer_id.clone(), cancel_notify.clone());
        }
        let _cancel_guard = SendCancelGuard {
            map: self.send_cancel.clone(),
            transfer_id: transfer_id.clone(),
        };
        self.run_file_transfer_inner(
            session,
            path,
            name,
            size,
            sha,
            transfer_id,
            msg_id,
            group,
            update_pkg,
            gate,
            cancel_notify,
        )
        .await
    }

    /// 戳一下在飞发送的取消唤醒（QA 247）：取消标记置好后调用，
    /// 发送循环无论堵在哪个等待点都会立刻醒来查标记收尾。
    /// notify_one 带一个许可：循环还没挂上等待时戳的这一下也不会丢。
    fn poke_cancel(&self, transfer_id: &str) {
        if let Ok(m) = self.send_cancel.lock() {
            if let Some(n) = m.get(transfer_id) {
                n.notify_one();
            }
        }
    }

    #[allow(clippy::too_many_arguments)]
    async fn run_file_transfer_inner(
        &self,
        session: &Arc<PeerSession>,
        path: &Path,
        name: String,
        size: u64,
        sha: String,
        transfer_id: String,
        msg_id: String,
        group: Option<GroupRef>,
        update_pkg: bool,
        gate: Option<Arc<FetchGate>>,
        cancel_notify: Arc<tokio::sync::Notify>,
    ) -> Result<TransferRun, ServiceError> {
        // 等待对方的已收区间（续传）
        let (tx, mut rx) = oneshot::channel();
        self.accept_waiters
            .lock()
            .await
            .insert(transfer_id.clone(), tx);
        session
            .conn
            .send(&Frame::Control(Control::FileOffer {
                transfer_id: transfer_id.clone(),
                msg_id: msg_id.clone(),
                name: name.clone(),
                size,
                sha256: sha,
                mime: None,
                group,
                update_pkg,
            }))
            .await?;
        // QA 247：等确认期间被取消也要立刻收尾（旧版干等 30 秒超时）；
        // 残留许可的假唤醒查不到标记就继续等，不误判；截止时刻在循环外
        // 钉死（评审指出：循环内重建 timeout 会被假唤醒反复续命）。
        let accept_deadline = tokio::time::Instant::now() + std::time::Duration::from_secs(30);
        let received = loop {
            tokio::select! {
                r = tokio::time::timeout_at(accept_deadline, &mut rx) => {
                    break r
                        .map_err(|_| ServiceError::Other("等待对方接收确认超时".into()))?
                        .map_err(|_| ServiceError::Other("对方接收通道已关闭".into()))?;
                }
                _ = cancel_notify.notified() => {
                    if self.take_cancelled(&transfer_id).await {
                        self.accept_waiters.lock().await.remove(&transfer_id);
                        let peer = self.finish_cancelled(&transfer_id, &msg_id).await;
                        return Ok(TransferRun::Cancelled { peer });
                    }
                }
            }
        };
        if self.take_cancelled(&transfer_id).await {
            let peer = self.finish_cancelled(&transfer_id, &msg_id).await;
            return Ok(TransferRun::Cancelled { peer });
        }
        let missing = missing_ranges(&received, size);
        self.emit(Event::TransferProgress {
            transfer_id: transfer_id.clone(),
            msg_id: msg_id.clone(),
            received: covered_bytes(&received),
            total: size,
        });

        // 按缺失区间流式发送
        let send_started = std::time::Instant::now();
        let mut wire_bytes: u64 = 0; // 实际空中字节（压缩后分片数据之和）
        let mut used_compression = false;
        let mut file = std::fs::File::open(path)?;
        let mut sent_total = covered_bytes(&received);
        // v1.0.4 验后 #1：发送进度改报「已上空」估算，不再按已入队字节。
        // conn.send 返回只代表帧进了出站队列（8 帧深、帧可达 256KB，
        // 慢链路上队列里能堵住近四成文件），旧口径发送端虚高、接收端
        // 按落盘真值走，两边对不上（真机实测发送 34% vs 接收 4%）。
        // 新口径与排空段同一公式：进度 = 已发文件字节 × (1 − 出站滞留
        // / 已发空中字节），由 120ms ticker 在发送全程持续发；ticker
        // 与排空段共用 prog_last 做单调钳制，数字只许前进不许回退。
        let covered0 = covered_bytes(&received);
        let prog_sent = Arc::new(AtomicU64::new(sent_total));
        let prog_wire = Arc::new(AtomicU64::new(0));
        let prog_stop = Arc::new(AtomicBool::new(false));
        let prog_last = Arc::new(AtomicU64::new(covered0));
        struct ProgStopGuard(Arc<AtomicBool>);
        impl Drop for ProgStopGuard {
            fn drop(&mut self) {
                self.0.store(true, Ordering::Relaxed);
            }
        }
        let _prog_guard = ProgStopGuard(prog_stop.clone());
        {
            let events = self.events.clone();
            let conn = session.conn.clone();
            let sent_a = prog_sent.clone();
            let wire_a = prog_wire.clone();
            let stop_a = prog_stop.clone();
            let last_a = prog_last.clone();
            let tid = transfer_id.clone();
            let mid = msg_id.clone();
            tokio::spawn(async move {
                loop {
                    tokio::time::sleep(std::time::Duration::from_millis(120)).await;
                    if stop_a.load(Ordering::Relaxed) {
                        break;
                    }
                    let wire = wire_a.load(Ordering::Relaxed);
                    if wire == 0 {
                        continue;
                    }
                    let sent = sent_a.load(Ordering::Relaxed);
                    let lag = conn.outbound_lag();
                    let frac = 1.0 - (lag as f64 / (wire + 256) as f64).min(1.0);
                    let est = (((sent as f64) * frac) as u64).max(covered0).min(sent);
                    // 发射前再查一次停标记：主流程若在本次计算期间已
                    // 出错返回（断线等），不许抢在失败状态前补一发
                    // 按最后成功值算出的假进度（第三方评审采纳）
                    if stop_a.load(Ordering::Relaxed) {
                        break;
                    }
                    if est > last_a.fetch_max(est, Ordering::Relaxed) {
                        let _ = events.send(Event::TransferProgress {
                            transfer_id: tid.clone(),
                            msg_id: mid.clone(),
                            received: est,
                            total: size,
                        });
                    }
                }
            });
        }
        // 流水线水位门（中继边下边传专用，普通发送为 None）：每片先等
        // 下载水位越过本片末尾再读盘；下载失败/提前结束则停发，之后
        // 照常发 FileDone，让接收端以校验失败定案收尾（不留悬挂传输）。
        let mut producer_err: Option<String> = None;
        'ranges: for (start, end) in missing {
            let mut offset = start;
            file.seek(SeekFrom::Start(start))?;
            while offset < end {
                if self.take_cancelled(&transfer_id).await {
                    let peer = self.finish_cancelled(&transfer_id, &msg_id).await;
                    return Ok(TransferRun::Cancelled { peer });
                }
                let want = ((end - offset) as usize).min(CHUNK_SIZE);
                if let Some(g) = &gate {
                    // QA 247：中继等下载水位同样挂取消唤醒，戳醒后回
                    // 循环顶查标记；真等到/等失败沿原路走。
                    tokio::select! {
                        r = g.wait_ready(offset + want as u64) => {
                            if let Err(e) = r {
                                producer_err = Some(e);
                                break 'ranges;
                            }
                        }
                        _ = cancel_notify.notified() => { continue; }
                    }
                }
                let mut buf = vec![0u8; want];
                file.read_exact(&mut buf)?;
                let (compression, data) = match try_compress(&buf, &name) {
                    Some(c) => (COMP_ZSTD, c),
                    None => (COMP_NONE, buf),
                };
                wire_bytes += data.len() as u64;
                used_compression |= compression != COMP_NONE;
                // QA 247：发片与取消唤醒赛跑——出站队列满时一次 send
                // 要等一整帧上空（慢链路约 2 秒），旧版取消只能等它
                // 发完才在下一片开头被查到；被戳醒就丢弃这次 send
                // 回循环顶查标记（帧是整帧入队、丢弃不撕帧；本片
                // 未推进 offset，重读重发由取消收尾接管）。
                let frame = Frame::Chunk(FileChunk {
                    transfer_id: transfer_id.clone(),
                    offset,
                    compression,
                    data,
                });
                tokio::select! {
                    r = session.conn.send(&frame) => { r?; }
                    _ = cancel_notify.notified() => { continue; }
                }
                offset += want as u64;
                sent_total += want as u64;
                // 进度不再在这里按已入队字节直发：ticker 按已上空
                // 估算持续发（见发送段开头的 #1 口径），这里只喂数。
                prog_sent.store(sent_total, Ordering::Relaxed);
                prog_wire.store(wire_bytes, Ordering::Relaxed);
            }
        }
        if let Some(e) = &producer_err {
            log::log_line(
                "update",
                &format!("中继流水线未发完（{e}），照常发 FileDone 让接收端校验收尾"),
            );
        }
        // 中继流水线：校验和由下载任务边下边算，此刻（全部片已发完、
        // 下载必然已追平）取回随 FileDone 迟到交付；下载失败则不带
        // 值，接收方待定校验和等不到值、必然判失败，收尾干净。
        // 普通发送 gate 为 None，恒不带值（要约已带校验和）。
        let done_sha = match &gate {
            Some(g) => g.wait_done().await.ok(),
            None => None,
        };
        // 等校验结果
        let (vtx, mut vrx) = oneshot::channel();
        self.verify_waiters
            .lock()
            .await
            .insert(transfer_id.clone(), vtx);
        session
            .conn
            .send(&Frame::Control(Control::FileDone {
                transfer_id: transfer_id.clone(),
                sha256: done_sha,
            }))
            .await?;
        // #12 状态语义（v2.6.5，日志定案）：conn.send 返回只代表字节进了
        // 出站队列，BLE 上最后一片的空中尾巴能拖二十多秒——旧版在这里
        // 立刻报「校验中」，把整段发送尾巴记在校验名下（真机实测 277KB
        // 文件 22.4 秒里大半是这种假校验）。从此先等出站真正排空（泵把
        // 字节全部交给无线电，outbound_lag 归零），排空期间持续发真实
        // 进度；排空后才许进「校验中」。
        let mut early_verify: Option<(bool, Option<String>)> = None;
        // QA 264：排空段耗时由排空块产出，与发片/等校验并列三段计时
        let drain_ms = {
            let wire_total = (wire_bytes + 256) as f64; // 加控制帧的大致开销
            let drain_start = std::time::Instant::now();
            let mut drained = false;
            loop {
                // QA 247：排空段每轮查取消——旧版尾段（最后几帧在
                // 队列里慢慢上空）取消完全无响应，只能等排空甚至
                // 等满校验超时。已入队的帧收不回来、照常上空，
                // 本机状态立刻按取消落定，FileCancel 随后到对端。
                if self.take_cancelled(&transfer_id).await {
                    self.verify_waiters.lock().await.remove(&transfer_id);
                    let peer = self.finish_cancelled(&transfer_id, &msg_id).await;
                    return Ok(TransferRun::Cancelled { peer });
                }
                // QA 264：回执若已先到（滞留计数比真实抵达慢半拍时
                // 会有），回执就是抵达的铁证——立刻采用，不许在排空
                // 轮询里干等计数归零；通道已关同理交等待段收尾报错。
                match vrx.try_recv() {
                    Ok(v) => {
                        // 回执到达即证明字节全部抵达：不论校验成败，
                        // 进度都如实补满格（评审整改——失败时停在
                        // 未满格与「已抵达」自相矛盾）。
                        drained = true;
                        early_verify = Some(v);
                        break;
                    }
                    Err(tokio::sync::oneshot::error::TryRecvError::Closed) => {
                        log::log_verbose("files", "排空段发现校验回执通道已关闭，交等待段收尾");
                        break;
                    }
                    Err(tokio::sync::oneshot::error::TryRecvError::Empty) => {}
                }
                let lag = session.conn.outbound_lag();
                if lag == 0 {
                    drained = true;
                    break;
                }
                // 会话已断开/被替换：别干等，交给下面的校验等待收尾报错
                {
                    let guard = self.peer.lock().await;
                    let alive = matches!(&*guard, Some(cur) if Arc::ptr_eq(cur, session));
                    if !alive {
                        break;
                    }
                }
                if drain_start.elapsed() > std::time::Duration::from_secs(120) {
                    log::log_line(
                        "files",
                        &format!("发送排空等待超时（{name}，仍滞留 {lag} 字节），按现状进入等校验"),
                    );
                    break;
                }
                let frac = 1.0 - (lag as f64 / wire_total).min(1.0);
                let aired_est = ((sent_total as f64) * frac) as u64;
                let aired_est = aired_est.max(covered_bytes(&received));
                // 与发送段 ticker 共用单调钳制：排空估算只许前进
                if aired_est > prog_last.fetch_max(aired_est, Ordering::Relaxed) {
                    self.emit(Event::TransferProgress {
                        transfer_id: transfer_id.clone(),
                        msg_id: msg_id.clone(),
                        received: aired_est,
                        total: size,
                    });
                }
                // QA 264：轮询粒度 120→25ms——排空判定晚一步，
                // 「校验中」的起点就晚一步，是纯死等。
                tokio::time::sleep(std::time::Duration::from_millis(25)).await;
            }
            // 排空完成：进度如实落到已发总量（随后进「校验中」）；
            // 会话死亡/超时跳出的不发满格假进度，交给校验等待收尾报错
            if drained {
                prog_last.store(sent_total, Ordering::Relaxed);
                self.emit(Event::TransferProgress {
                    transfer_id: transfer_id.clone(),
                    msg_id: msg_id.clone(),
                    received: sent_total,
                    total: size,
                });
            }
            drain_start.elapsed().as_secs_f64() * 1000.0
        };
        // 出站已真正排空：这才轮到对方校验，状态如实切「校验中」。
        self.emit(Event::TransferState {
            transfer_id: transfer_id.clone(),
            state: "verifying".into(),
            msg_id: msg_id.clone(),
        });
        let verify_wait_t0 = std::time::Instant::now(); // ⑳ 发送端等校验计时
                                                        // QA 247：等校验同样挂取消唤醒——旧版取消在这里要等满
                                                        // 60 秒超时、还误报「校验超时」失败；假唤醒查不到标记
                                                        // 就继续等，截止时刻在循环外钉死、不被唤醒续命。
        let verify_deadline = tokio::time::Instant::now() + std::time::Duration::from_secs(60);
        let early_flag = early_verify.is_some();
        let (ok, verify_reason) = match early_verify {
            // QA 264：排空段已先行收到回执，直接采用；但取消若已先行
            // 登记，仍按取消收尾——与旧版排空段逐轮查取消的口径一致，
            // 不让先行回执把已登记的取消静默吞掉（评审整改）。
            Some(v) => {
                if self.take_cancelled(&transfer_id).await {
                    self.verify_waiters.lock().await.remove(&transfer_id);
                    let peer = self.finish_cancelled(&transfer_id, &msg_id).await;
                    return Ok(TransferRun::Cancelled { peer });
                }
                v
            }
            None => loop {
                tokio::select! {
                    r = tokio::time::timeout_at(verify_deadline, &mut vrx) => {
                        break r
                            .map_err(|_| ServiceError::Other("等待校验结果超时".into()))?
                            .map_err(|_| ServiceError::Other("校验通道已关闭".into()))?;
                    }
                    _ = cancel_notify.notified() => {
                        if self.take_cancelled(&transfer_id).await {
                            self.verify_waiters.lock().await.remove(&transfer_id);
                            let peer = self.finish_cancelled(&transfer_id, &msg_id).await;
                            return Ok(TransferRun::Cancelled { peer });
                        }
                    }
                }
            },
        };
        // 对端落盘失败（字节完整）与哈希不符分开：收尾按
        // save_failed 报，不冒充校验失败。
        let save_failed =
            !ok && verify_reason.as_deref() == Some(bluelink_protocol::VERIFY_REASON_SAVE_FAILED);
        log_line(
            "files",
            &format!(
                "essential: 发送计时 {}（{} 字节）：最后一片发出→收到校验确认 {:.0} ms（发片总耗时 {:.0} ms，排空 {:.0} ms{}）",
                name,
                size,
                verify_wait_t0.elapsed().as_secs_f64() * 1000.0,
                send_started.elapsed().as_secs_f64() * 1000.0,
                drain_ms,
                if early_flag { "，回执先行" } else { "" },
            ),
        );
        Ok(TransferRun::Done {
            ok,
            save_failed,
            wire_bytes,
            used_compression,
            started: send_started,
        })
    }

    /// 发送图片组：多张图片合并为一条消息（v2.6.0）。先把成员清单
    /// （文件 ID/名/大小/哈希）落成一条 ImageGroup 消息，再逐个成员走
    /// 普通文件传输（FileOffer 带 group 归属，接收端据此收进同一条组
    /// 消息）。成员失败不堵后面：全部成功组消息标 Delivered，任一失败
    /// 标 Failed（与多文件队列「单个失败跳过」口径一致）。返回组消息 ID。
    pub async fn send_image_group(&self, paths: &[PathBuf]) -> Result<String, ServiceError> {
        if paths.len() < 2 {
            return Err(ServiceError::Other("图片组至少需要 2 张图片".into()));
        }
        let session = self.session().await?;
        // 先备齐成员清单（文件记录先行落库，清单引用它们的 ID）
        let mut items: Vec<GroupItem> = Vec::with_capacity(paths.len());
        let mut prepared: Vec<(PathBuf, String, u64, String, String, String)> =
            Vec::with_capacity(paths.len());
        for (i, path) in paths.iter().enumerate() {
            let meta = std::fs::metadata(path)?;
            let size = meta.len();
            let name = path
                .file_name()
                .map(|s| s.to_string_lossy().to_string())
                .ok_or_else(|| ServiceError::Other("文件名无效".into()))?;
            let sha = sha256_file(path)?;
            let file_id = new_id();
            self.storage.save_file(&FileMeta {
                id: file_id.clone(),
                name: name.clone(),
                size,
                sha256: sha.clone(),
                path: path.to_string_lossy().to_string(),
                mime: None,
            })?;
            let member_msg_id = new_id();
            items.push(GroupItem {
                msg_id: member_msg_id.clone(),
                file_id,
                name: name.clone(),
                size,
                sha256: sha.clone(),
                idx: i as u32,
            });
            // 成员传输 ID 掺入成员消息 ID 派生：同一张图在组里出现两次也不撞
            let transfer_id =
                derive_transfer_id(&format!("{sha}:{member_msg_id}"), &session.peer.device_id);
            prepared.push((path.clone(), name, size, sha, transfer_id, member_msg_id));
        }
        let group_id = new_id();
        let mut msg = Message {
            id: group_id.clone(),
            conversation_id: session.conversation_id.clone(),
            sender: Sender::Me,
            kind: MessageKind::ImageGroup,
            body: group_manifest_json(&items),
            file_id: None,
            reply_to: None,
            status: MessageStatus::Sending,
            created_at: now_ms(),
            seq: 0,
        };
        msg.seq = self.storage.insert_message(&msg)?;
        self.emit(Event::MessageNew(msg));
        let total = prepared.len() as u32;
        // 全组清单随首个成员的要约带给接收端（v1.0.7）：接收端第一
        // 张到达就知道全组名单与每张大小，计数/总进度不再跳变。
        let manifest: Vec<bluelink_protocol::GroupManifestItem> = items
            .iter()
            .map(|it| bluelink_protocol::GroupManifestItem {
                msg_id: it.msg_id.clone(),
                name: it.name.clone(),
                size: it.size,
                sha256: it.sha256.clone(),
                idx: it.idx,
            })
            .collect();
        let mut failed = 0u32;
        let mut self_cancels = 0u32;
        let mut peer_cancels = 0u32;
        let mut rest = prepared.into_iter().enumerate().peekable();
        while let Some((i, (path, name, size, sha, transfer_id, member_msg_id))) = rest.next() {
            // 组级取消（v1.0.7）：整组取消时剩余成员逐个补 cancelled
            // 终态并停发，不再「只停一张、其余照发」。
            if self.cancelled_groups.lock().await.contains(&group_id) {
                failed += 1;
                self_cancels += 1;
                self.emit(Event::TransferState {
                    transfer_id: transfer_id.clone(),
                    state: "cancelled".into(),
                    msg_id: member_msg_id.clone(),
                });
                for (_, (_, _, _, _, rest_tid, rest_mid)) in rest.by_ref() {
                    failed += 1;
                    self_cancels += 1;
                    self.emit(Event::TransferState {
                        transfer_id: rest_tid,
                        state: "cancelled".into(),
                        msg_id: rest_mid,
                    });
                }
                log::log_line("files", &format!("图片组已整组取消（停在第 {} 张）", i + 1));
                break;
            }
            let tid_done = transfer_id.clone();
            let mid_done = member_msg_id.clone();
            let run = self
                .run_file_transfer(
                    &session,
                    &path,
                    name,
                    size,
                    sha,
                    transfer_id,
                    member_msg_id,
                    Some(GroupRef {
                        group_id: group_id.clone(),
                        index: i as u32,
                        total,
                        items: if i == 0 { Some(manifest.clone()) } else { None },
                    }),
                    false,
                    None,
                )
                .await;
            match run {
                // 成员终态必须逐个发给前端（QA 230）：组环按成员状态
                // 聚合落定，这里不发的话成员永远停在传输内部发的
                // 「校验中」，组环就永远转圈——单发路径有 finish_
                // file_send 发 done，组路径此前漏了这一环。
                Ok(TransferRun::Done { ok: true, .. }) => {
                    self.emit(Event::TransferState {
                        transfer_id: tid_done,
                        state: "done".into(),
                        msg_id: mid_done,
                    });
                }
                Ok(TransferRun::Done { save_failed, .. }) => {
                    failed += 1;
                    self.emit(Event::TransferState {
                        transfer_id: tid_done,
                        state: if save_failed {
                            "save_failed".into()
                        } else {
                            "verify_failed".into()
                        },
                        msg_id: mid_done,
                    });
                }
                Ok(TransferRun::Cancelled { peer }) => {
                    // 取消终态已由 finish_cancelled 发过，这里只按
                    // 起因计数（QA 240：组消息终态要分清取消与失败；
                    // 起因由返回值直接给出，v1.0.8 评审改）
                    failed += 1;
                    if peer {
                        peer_cancels += 1;
                    } else {
                        self_cancels += 1;
                    }
                }
                Err(e) => {
                    failed += 1;
                    // 契约：传输内部在 Err 路径不发终态（取消走
                    // finish_cancelled 发 cancelled 并以 Cancelled
                    // 返回，不经这里），此处补发不会重复（评审 #8）。
                    self.emit(Event::TransferState {
                        transfer_id: tid_done,
                        state: "failed".into(),
                        msg_id: mid_done,
                    });
                    log::log_line(
                        "files",
                        &format!("图片组成员发送失败（第 {} 张）：{e}", i + 1),
                    );
                }
            }
        }
        // 组级取消标记用完即清（组 ID 全局唯一，不会误伤别的组）
        self.cancelled_groups.lock().await.remove(&group_id);
        // QA 240：全员都是取消（无一真失败）时组消息落 Cancelled，
        // 不冒充发送失败；含真失败才落 Failed
        let status = if failed == 0 {
            MessageStatus::Delivered
        } else if self_cancels + peer_cancels == failed {
            MessageStatus::Cancelled
        } else {
            MessageStatus::Failed
        };
        self.storage.update_message_status(&group_id, status)?;
        self.emit(Event::MessageStatus {
            id: group_id.clone(),
            status,
        });
        log::log_line(
            "files",
            &format!("图片组发送结束：共 {total} 张，失败 {failed} 张"),
        );
        Ok(group_id)
    }

    /// 拒收一个文件要约（P0-1 非法字段 / 整组已取消共用）：
    /// 先回 FileCancel 让对端把该成员记入取消集，再回「已全收」的
    /// FileAccept 让对端等待立刻返回、随即自查取消集收尾——顺序
    /// 不能反：对端接收循环逐帧处理，先取消后唤醒才没有竞态。
    /// 不建接收账、不落 .part、不建组行、不碰磁盘。
    async fn reject_file_offer(
        &self,
        session: &Arc<PeerSession>,
        transfer_id: &str,
        size: u64,
    ) -> Result<(), ServiceError> {
        session
            .conn
            .send(&Frame::Control(Control::FileCancel {
                transfer_id: transfer_id.to_string(),
            }))
            .await?;
        let full: Ranges = if size > 0 {
            vec![(0, size)]
        } else {
            Vec::new()
        };
        session
            .conn
            .send(&Frame::Control(Control::FileAccept {
                transfer_id: transfer_id.to_string(),
                received: full,
            }))
            .await?;
        Ok(())
    }

    // 参数与 FileOffer 帧字段一一对应，豁免参数个数检查
    #[allow(clippy::too_many_arguments)]
    async fn on_file_offer(
        &self,
        session: &Arc<PeerSession>,
        transfer_id: String,
        msg_id: String,
        name: String,
        size: u64,
        sha256: String,
        _mime: Option<String>,
        group: Option<GroupRef>,
        update_pkg: bool,
    ) -> Result<(), ServiceError> {
        // P0-1：对端字段先验后用——transfer_id 与 name 都直接决定
        // 落盘路径（.part 路径、最终落地路径），非法值在建接收账、
        // 打开 .part 之前就拒收：记日志、回 FileCancel + 已全收
        // FileAccept（对端等待立刻返回并按取消收尾），不建接收账、
        // 不落 .part、不建组行。会话本身不受影响（故障隔离）。
        if !is_safe_transfer_id(&transfer_id) {
            log::log_line(
                "files",
                &format!("拒绝非法传输 ID 的文件要约：{transfer_id}"),
            );
            self.reject_file_offer(session, &transfer_id, size).await?;
            return Ok(());
        }
        let name = match sanitize_received_filename(&name) {
            Ok(n) => n,
            Err(e) => {
                log::log_line("files", &format!("拒绝非法文件名的文件要约（{name}）：{e}"));
                self.reject_file_offer(session, &transfer_id, size).await?;
                return Ok(());
            }
        };
        // P1-4：对端谎报的 size 直接决定 set_len 预占的磁盘大小，
        // 先验上限再落盘：超限按现成拒收舞步拒收，不建接收账、
        // 不落 .part、不建组行。放在 id/名校验之后、组清单落库
        // 之前——拒收前不留任何半截状态。更新包同样走此口径
        // （官方包远小于上限，正常更新不受影响）。
        if !is_acceptable_file_size(size) {
            log::log_line(
                "files",
                &format!("拒绝超大文件要约：{size} 字节超上限 {MAX_RECV_FILE_SIZE}"),
            );
            self.reject_file_offer(session, &transfer_id, size).await?;
            return Ok(());
        }
        // 整组已取消（v1.0.7）：后续成员要约秒拒。先回 FileCancel
        // 让对端把该成员记入取消集，再回「已全收」的 FileAccept 让
        // 对端等待立刻返回、随即自查取消集收尾——顺序不能反：对端
        // 接收循环逐帧处理，先取消后唤醒才没有竞态。不建接收账、
        // 不落 .part、不建组行。
        if let Some(g) = &group {
            // 先取值再判断（评审 #4）：if 条件里的锁守卫临时量会
            // 活到整个 if 结束，绝不能让它跨住下面的 conn.send。
            let group_cancelled =
                !update_pkg && self.cancelled_groups.lock().await.contains(&g.group_id);
            if group_cancelled {
                self.reject_file_offer(session, &transfer_id, size).await?;
                return Ok(());
            }
        }
        // 首成员要约带全组清单时先按清单建组/补全（v1.0.7）：组
        // 气泡从第一张起就是全组口径，后续成员再逐个回填 file_id。
        // 放在建接收账之前（评审 #14）：清单落库失败就直接报错，
        // 不留半截接收账。
        if let Some(g) = &group {
            if let Some(list) = &g.items {
                self.upsert_group_manifest(session, g, list)?;
            }
        }
        // 恢复已有进度：传输记录 + .part 文件都在才算数
        let part_path = self.download_dir().join(format!("{transfer_id}.part"));
        let mut ranges = self
            .storage
            .load_transfer_ranges(&transfer_id)?
            .unwrap_or_default();
        if !part_path.exists() {
            ranges.clear();
        }
        let file = std::fs::OpenOptions::new()
            .create(true)
            .truncate(false)
            .write(true)
            .open(&part_path)?;
        file.set_len(size)?;
        let file_id = new_id();
        // 增量哈希只对全新传输启用：已有续传区间时前缀内容不在内存里，
        // FileDone 时回退整文件重算（on_file_done 处理）。
        let fresh = ranges.is_empty();
        self.recv_files.lock().await.insert(
            transfer_id.clone(),
            RecvState {
                name: name.clone(),
                total: size,
                sha256: sha256.clone(),
                msg_id: msg_id.clone(),
                file_id: file_id.clone(),
                part_path,
                ranges: ranges.clone(),
                written: covered_bytes(&ranges),
                hasher: if fresh { Some(Sha256::new()) } else { None },
                hashed_upto: 0,
                first_chunk_at: None,
                chunk_count: 0,
                process_ms: 0.0,
                since_save: 0,
                file: None,
                update_pkg,
                group_id: group.as_ref().map(|g| g.group_id.clone()),
            },
        );
        // 更新包不进文件库、不建消息：只走传输账与专用落地（on_file_done）。
        if !update_pkg {
            self.storage.save_file(&FileMeta {
                id: file_id.clone(),
                name: name.clone(),
                size,
                sha256: sha256.clone(),
                path: String::new(),
                mime: None,
            })?;
        }
        match &group {
            // 更新包：无组、无消息，收齐后由 on_file_done 发专用事件
            _ if update_pkg => {}
            // 图片组成员：不单独建消息行，并入组消息清单（首个成员建组）
            Some(g) => {
                self.upsert_group_member(
                    session,
                    g,
                    GroupItem {
                        msg_id: msg_id.clone(),
                        file_id: file_id.clone(),
                        name: name.clone(),
                        size,
                        sha256: sha256.clone(),
                        idx: g.index,
                    },
                )?;
            }
            None => {
                let mut m = Message {
                    id: msg_id,
                    conversation_id: session.conversation_id.clone(),
                    sender: Sender::Peer,
                    kind: MessageKind::File,
                    body: name,
                    file_id: Some(file_id),
                    reply_to: None,
                    status: MessageStatus::Received,
                    created_at: now_ms(),
                    seq: 0,
                };
                m.seq = self.storage.insert_message(&m)?;
                self.emit(Event::MessageNew(m));
            }
        }
        self.storage.save_transfer(
            &transfer_id,
            "",
            "in",
            &session.peer.device_id,
            size,
            &ranges,
            "receiving",
        )?;
        session
            .conn
            .send(&Frame::Control(Control::FileAccept {
                transfer_id,
                received: ranges,
            }))
            .await?;
        Ok(())
    }

    /// 首成员要约携带的全组清单落账（v1.0.7）：组消息不存在时按
    /// 清单整表创建（成员 file_id 留空，各成员要约到达时由
    /// upsert_group_member 回填本机的）；已存在时只补缺失成员，
    /// 不覆盖已有 file_id。
    fn upsert_group_manifest(
        &self,
        session: &Arc<PeerSession>,
        g: &GroupRef,
        list: &[bluelink_protocol::GroupManifestItem],
    ) -> Result<(), ServiceError> {
        let full: Vec<GroupItem> = list
            .iter()
            .map(|it| GroupItem {
                msg_id: it.msg_id.clone(),
                file_id: String::new(),
                name: it.name.clone(),
                size: it.size,
                sha256: it.sha256.clone(),
                idx: it.idx,
            })
            .collect();
        match self.storage.get_message(&g.group_id)? {
            Some(mut gm) => {
                let mut cur = parse_group_manifest(&gm.body);
                let before = cur.len();
                for it in full {
                    if !cur.iter().any(|c| c.msg_id == it.msg_id) {
                        cur.push(it);
                    }
                }
                if cur.len() != before {
                    cur.sort_by_key(|it| it.idx);
                    let body = group_manifest_json(&cur);
                    self.storage.update_message_body(&g.group_id, &body)?;
                    gm.body = body;
                    self.emit(Event::MessageUpdated(gm));
                }
            }
            None => {
                let mut m = Message {
                    id: g.group_id.clone(),
                    conversation_id: session.conversation_id.clone(),
                    sender: Sender::Peer,
                    kind: MessageKind::ImageGroup,
                    body: group_manifest_json(&full),
                    file_id: None,
                    reply_to: None,
                    status: MessageStatus::Received,
                    created_at: now_ms(),
                    seq: 0,
                };
                m.seq = self.storage.insert_message(&m)?;
                self.emit(Event::MessageNew(m));
            }
        }
        Ok(())
    }

    /// 图片组成员到达：把成员并入组消息清单。首个成员创建组消息；
    /// 后续成员只更新 body（rowid/seq 不动，组气泡不跳位），清单按
    /// 成员 idx 排序还原发送顺序。同一成员重复要约（断线重发）时
    /// 刷新其 file_id，不重复追加。
    fn upsert_group_member(
        &self,
        session: &Arc<PeerSession>,
        g: &GroupRef,
        item: GroupItem,
    ) -> Result<(), ServiceError> {
        match self.storage.get_message(&g.group_id)? {
            Some(mut gm) => {
                let mut items = parse_group_manifest(&gm.body);
                if let Some(ex) = items.iter_mut().find(|it| it.msg_id == item.msg_id) {
                    ex.file_id = item.file_id.clone();
                } else {
                    items.push(item);
                    items.sort_by_key(|it| it.idx);
                }
                let body = group_manifest_json(&items);
                self.storage.update_message_body(&g.group_id, &body)?;
                gm.body = body;
                self.emit(Event::MessageUpdated(gm));
            }
            None => {
                let mut m = Message {
                    id: g.group_id.clone(),
                    conversation_id: session.conversation_id.clone(),
                    sender: Sender::Peer,
                    kind: MessageKind::ImageGroup,
                    body: group_manifest_json(&[item]),
                    file_id: None,
                    reply_to: None,
                    status: MessageStatus::Received,
                    created_at: now_ms(),
                    seq: 0,
                };
                m.seq = self.storage.insert_message(&m)?;
                self.emit(Event::MessageNew(m));
            }
        }
        Ok(())
    }

    async fn on_file_chunk(
        &self,
        session: &Arc<PeerSession>,
        chunk: FileChunk,
    ) -> Result<(), ServiceError> {
        let t0 = std::time::Instant::now(); // ⑳ 收片处理计时
        let mut guard = self.recv_files.lock().await;
        let st = guard
            .get_mut(&chunk.transfer_id)
            .ok_or_else(|| ServiceError::Other("收到未知传输的分片".into()))?;
        if st.first_chunk_at.is_none() {
            st.first_chunk_at = Some(t0);
        }
        st.chunk_count += 1;
        let data = if chunk.compression == COMP_NONE {
            chunk.data
        } else {
            match decompress(&chunk.data, chunk.compression) {
                Ok(d) => d,
                Err(e) => {
                    // 故障隔离（v2.6.2 硬规）：单片解压失败只许停在这
                    // 一条文件消息上——立刻收尾回 FileVerify{ok:false}
                    // 让发送端把该条标失败，连接与后续消息全程不受
                    // 影响。旧版在这里 `?` 冒泡后发送端永远等不到
                    // 确认、传输挂死（审计表 #F3）。
                    let tid = chunk.transfer_id.clone();
                    let bad = guard.remove(&tid);
                    drop(guard);
                    if let Some(bad) = bad {
                        let _ = std::fs::remove_file(&bad.part_path);
                        self.emit(Event::TransferState {
                            transfer_id: tid.clone(),
                            state: "verify_failed".into(),
                            msg_id: bad.msg_id.clone(),
                        });
                        log::log_line(
                            "files",
                            &format!(
                                "接收分片解压失败（{}），该文件已判失败、连接保持：{e}",
                                bad.name
                            ),
                        );
                    }
                    let _ = session
                        .conn
                        .send(&Frame::Control(Control::FileVerify {
                            transfer_id: tid,
                            ok: false,
                            reason: None,
                        }))
                        .await;
                    return Ok(());
                }
            }
        };
        // ⑳ .part 句柄常驻（首片打开、整程复用）：逐片 open/close 在
        // 快速链路上是纯浪费，还拖慢接收队列排空、让对方等校验更久。
        // 写盘 IO 失败与解压失败同处置（故障隔离）：该文件判失败并
        // 回执，连接保持——绝不让发送端干等确认（评审+审计补强）。
        if st.file.is_none() {
            match std::fs::OpenOptions::new()
                .read(true)
                .write(true)
                .open(&st.part_path)
            {
                Ok(h) => st.file = Some(h),
                Err(e) => {
                    let tid = chunk.transfer_id.clone();
                    let bad = guard.remove(&tid);
                    drop(guard);
                    if let Some(bad) = bad {
                        let _ = std::fs::remove_file(&bad.part_path);
                        self.emit(Event::TransferState {
                            transfer_id: tid.clone(),
                            state: "verify_failed".into(),
                            msg_id: bad.msg_id.clone(),
                        });
                        log::log_line(
                            "files",
                            &format!(
                                "接收打开半成品失败（{}），该文件已判失败、连接保持：{e}",
                                bad.name
                            ),
                        );
                    }
                    let _ = session
                        .conn
                        .send(&Frame::Control(Control::FileVerify {
                            transfer_id: tid,
                            ok: false,
                            reason: None,
                        }))
                        .await;
                    return Ok(());
                }
            }
        }
        let f = st
            .file
            .as_mut()
            .expect("半成品文件句柄刚打开成功，不可能为 None");
        let io_res = f
            .seek(SeekFrom::Start(chunk.offset))
            .and_then(|_| f.write_all(&data));
        if let Err(e) = io_res {
            let tid = chunk.transfer_id.clone();
            let bad = guard.remove(&tid);
            drop(guard);
            if let Some(bad) = bad {
                let _ = std::fs::remove_file(&bad.part_path);
                self.emit(Event::TransferState {
                    transfer_id: tid.clone(),
                    state: "verify_failed".into(),
                    msg_id: bad.msg_id.clone(),
                });
                log::log_line(
                    "files",
                    &format!(
                        "接收写盘失败（{}），该文件已判失败、连接保持：{e}",
                        bad.name
                    ),
                );
            }
            let _ = session
                .conn
                .send(&Frame::Control(Control::FileVerify {
                    transfer_id: tid,
                    ok: false,
                    reason: None,
                }))
                .await;
            return Ok(());
        }
        st.ranges = merge_ranges(
            [
                st.ranges.clone(),
                vec![(chunk.offset, chunk.offset + data.len() as u64)],
            ]
            .concat(),
        );
        st.written = covered_bytes(&st.ranges);
        // 增量哈希：本片若正好接上已哈希前缀，直接喂内存数据；随后把
        // 前缀之后已落盘的连续区间（乱序先到的片）从磁盘补喂，直到
        // 遇到空缺。任何异常都置 None 回退整文件重算，不影响校验。
        if st.hasher.is_some() {
            let data_len = data.len() as u64;
            if chunk.offset <= st.hashed_upto && chunk.offset + data_len > st.hashed_upto {
                let skip = (st.hashed_upto - chunk.offset) as usize;
                if let Some(h) = st.hasher.as_mut() {
                    h.update(&data[skip..]);
                }
                st.hashed_upto += data_len - skip as u64;
            }
            loop {
                let next_end = st
                    .ranges
                    .iter()
                    .find(|(s, e)| *s <= st.hashed_upto && *e > st.hashed_upto)
                    .map(|(_, e)| *e);
                let Some(end) = next_end else { break };
                let span = (end - st.hashed_upto) as usize;
                let mut buf = vec![0u8; span];
                let read_ok = f
                    .seek(SeekFrom::Start(st.hashed_upto))
                    .and_then(|_| f.read_exact(&mut buf))
                    .is_ok();
                if !read_ok {
                    st.hasher = None;
                    break;
                }
                if let Some(h) = st.hasher.as_mut() {
                    h.update(&buf);
                }
                st.hashed_upto = end;
            }
        }
        st.process_ms += t0.elapsed().as_secs_f64() * 1000.0;
        // ⑳ 续传进度落盘节流：逐片一次 INSERT（各带一次落盘同步）是
        // 收片处理的大头，改成每 32 片落一次；崩溃时最多丢最近 32 片
        // （8 MB）的续传进度、重连后补发，换取整程排空速度。
        st.since_save += 1;
        let save_due = st.since_save >= 32;
        if save_due {
            st.since_save = 0;
        }
        let (tid, written, total, ranges, mid) = (
            chunk.transfer_id.clone(),
            st.written,
            st.total,
            st.ranges.clone(),
            st.msg_id.clone(),
        );
        drop(guard);
        if save_due {
            self.storage
                .save_transfer(&tid, "", "in", "", total, &ranges, "receiving")?;
        }
        self.emit(Event::TransferProgress {
            transfer_id: tid,
            msg_id: mid,
            received: written,
            total,
        });
        Ok(())
    }

    async fn on_file_done(
        &self,
        session: &Arc<PeerSession>,
        transfer_id: String,
        done_sha: Option<String>,
    ) -> Result<(), ServiceError> {
        let done_t0 = std::time::Instant::now(); // ⑳ 「收完→发出确认」计时
                                                 // 先给本方界面一个「校验中」状态，别让进度条在 100% 干挂着
        let mid = self
            .recv_files
            .lock()
            .await
            .get(&transfer_id)
            .map(|st| st.msg_id.clone())
            .unwrap_or_default();
        self.emit(Event::TransferState {
            transfer_id: transfer_id.clone(),
            state: "verifying".into(),
            msg_id: mid,
        });
        let mut st = self
            .recv_files
            .lock()
            .await
            .remove(&transfer_id)
            .ok_or_else(|| ServiceError::Other("完成信号对应未知传输".into()))?;
        // 增量哈希覆盖全文件时直接比对摘要，免去整文件重读（大文件
        // 这一步原来要数秒）；否则（续传/乱序补片/中途异常）回退现行
        // 整文件重算，校验强度不降。
        let verify_t0 = std::time::Instant::now();
        // 摘要计算失败（读盘/任务异常）与校验不符同处置：判该文件
        // 失败、照常回执，绝不让发送端干等（故障隔离，审计补强）。
        let digest_res: Result<(String, &'static str), String> =
            if st.hasher.is_some() && st.hashed_upto == st.total {
                let digest = format!(
                    "{:x}",
                    st.hasher
                        .take()
                        .expect("hasher 已判 is_some，不可能为 None")
                        .finalize()
                );
                Ok((digest, "增量哈希"))
            } else {
                // 整文件重算挪出接收循环：大文件要读数秒，堵在循环里
                // 会让心跳与其它帧都读不到（v2.5.2 实测撞出：校验期
                // 会话被自家心跳误判死亡）。spawn_blocking 里算。
                let part = st.part_path.clone();
                match tokio::task::spawn_blocking(move || sha256_file(&part)).await {
                    Ok(Ok(d)) => Ok((d, "整文件重算")),
                    Ok(Err(e)) => Err(format!("读取半成品算摘要失败：{e}")),
                    Err(e) => Err(format!("校验任务失败：{e}")),
                }
            };
        let (actual, verify_how) = match digest_res {
            Ok(v) => v,
            Err(why) => {
                drop(st.file.take());
                let _ = std::fs::remove_file(&st.part_path);
                self.emit(Event::TransferState {
                    transfer_id: transfer_id.clone(),
                    state: "verify_failed".into(),
                    msg_id: st.msg_id.clone(),
                });
                log::log_line(
                    "files",
                    &format!(
                        "接收收尾失败（{}），该文件已判失败、连接保持：{why}",
                        st.name
                    ),
                );
                let _ = session
                    .conn
                    .send(&Frame::Control(Control::FileVerify {
                        transfer_id,
                        ok: false,
                        reason: None,
                    }))
                    .await;
                return Ok(());
            }
        };
        let verify_ms = verify_t0.elapsed().as_secs_f64() * 1000.0;
        // 中继流水线的要约校验和是待定的（st.sha256 为空）：以随
        // FileDone 迟到的值为准；待定又没等到值，一律判失败不放行。
        // 普通文件要约已带校验和，迟到值不参与（恒以要约的为准）。
        let ok = if st.sha256.is_empty() {
            done_sha.as_deref() == Some(actual.as_str())
        } else {
            actual == st.sha256
        };
        // 先放掉常驻 .part 句柄再 rename：Windows 上句柄开着改名靠
        // 共享标志兜底，显式释放把这条风险摘掉（flush 已在写片时完成）。
        drop(st.file.take());
        // #13 按日分夹：落地进接收目录下以接收日期命名的子文件夹
        // （自动创建）；半成品 .part 仍留在接收目录根下不挪窝。
        // 中继更新包例外：落更新暂存目录、文件名只取末段（防对端给的
        // 名字带路径穿越），且不走消息/文件库回写，只把传输账收尾。
        // P0-1：落盘前再净化一次（纵深防御：RecvState.name 理论上
        // 已在要约处净化过，这里防任何旁路构造出的脏名字）；更新包
        // 分支与常规分支共用同一套净化函数。常规分支名字非法时绝不
        // 落盘（占位路径不用于任何 IO，下面 ok 置 false 后跳过落盘）。
        let mut name_rejected = false;
        let (land_dir, final_path, land_root) = if st.update_pkg {
            let fname = sanitize_received_filename(&st.name)
                .unwrap_or_else(|_| "update-package.bin".to_string());
            let dir = self.updates_dir.clone();
            let p = dir.join(fname);
            (dir.clone(), p, dir)
        } else {
            match sanitize_received_filename(&st.name) {
                Ok(fname) => {
                    let dir = self.download_dir().join(receive_date_dir_name(now_ms()));
                    let p = dir.join(fname);
                    (dir, p, self.download_dir())
                }
                Err(e) => {
                    log::log_line(
                        "files",
                        &format!("接收文件名非法，拒绝落盘（{}）：{e}", st.name),
                    );
                    name_rejected = true;
                    let dir = self.download_dir().join(receive_date_dir_name(now_ms()));
                    let p = dir.join(".rejected");
                    (dir, p, self.download_dir())
                }
            }
        };
        // rename/落库失败同判该文件失败（不冒泡挂死发送端），但与
        // 哈希不符分开记 land_failed：字节是好的、只是没存下去，
        // 前端要报「保存失败」而不是冒充「校验失败」，且半成品要
        // 留着供下次续传（v1.0.7 真机实证：中继更新包落盘跨盘失败
        // 被报成校验失败，用户连重试三轮全灭）。
        let mut ok = ok;
        let mut land_failed = false;
        if name_rejected {
            // P0-1：名字非法，字节再好也绝不落盘，按保存失败处理，
            // 半成品保留待续传（与其它落盘失败同一口径）。
            ok = false;
            land_failed = true;
        }
        if ok {
            // 落盘与回写分开记账（评审 #2）：移动失败才是「半成品
            // 保留待续传」；移动成功但回写失败时终点已有一份无记录
            // 的完整文件，下面 Err 分支会删掉它，保证 land_failed
            // 的现场干净（终点无完整副本、半成品该留的留）。
            let mut moved_ok = false;
            let landed = std::fs::create_dir_all(&land_dir)
                .and_then(|_| {
                    // P0-1 落盘前最后核对：终点父目录规范化后必须等于
                    // 落盘目录，且落盘目录必须在允许根目录内（常规文件
                    // 是接收目录、更新包是更新暂存目录）；净化已保证
                    // 文件名不含分隔符，这里是纵深防御的第二道锁。
                    let root = std::fs::canonicalize(&land_root)?;
                    let land = std::fs::canonicalize(&land_dir)?;
                    if !land.starts_with(&root) {
                        return Err(std::io::Error::other("落盘目录越出允许范围"));
                    }
                    let parent = final_path
                        .parent()
                        .ok_or_else(|| std::io::Error::other("落盘路径无父目录"))?;
                    let parent_c = std::fs::canonicalize(parent)?;
                    if parent_c != land {
                        return Err(std::io::Error::other("落盘终点父目录与落盘目录不一致"));
                    }
                    move_file_land(&st.part_path, &final_path)
                })
                .and_then(|_| {
                    moved_ok = true;
                    if st.update_pkg {
                        // 更新包：传输账标完成即可（无消息/文件记录可回写）
                        self.storage
                            .save_transfer(
                                &transfer_id,
                                "",
                                "in",
                                &session.peer.device_id,
                                st.total,
                                &vec![(0, st.total)],
                                "done",
                            )
                            .map_err(std::io::Error::other)
                    } else {
                        // ⑳ 三笔回写（消息状态/落地路径/传输收尾）合并成一个
                        // 事务，只剩一次提交落盘——文件菜单靠落地路径定位。
                        self.storage
                            .finish_received_file(
                                &st.msg_id,
                                &st.file_id,
                                &final_path.to_string_lossy(),
                                &transfer_id,
                                &session.peer.device_id,
                                st.total,
                                &st.ranges,
                            )
                            .map_err(std::io::Error::other)
                    }
                });
            if let Err(e) = landed {
                if moved_ok {
                    // 文件已就位但回写失败：删掉这份无记录的完整
                    // 副本，免得终点残留与「保存失败待重试」对不上。
                    if let Err(de) = std::fs::remove_file(&final_path) {
                        log::log_line("files", &format!("回写失败后清理已落盘文件失败：{de}"));
                    }
                }
                log::log_line(
                    "files",
                    &format!("接收落盘失败（{}），该文件已判失败、连接保持：{e}", st.name),
                );
                ok = false;
                land_failed = true;
            }
        }
        if ok {
            if !st.update_pkg {
                // P0-2：刚落地的文件记入 asset 白名单（改了保存目录后旧文件仍可预览）。
                self.register_asset_path(&final_path);
            }
            self.emit(Event::TransferState {
                transfer_id: transfer_id.clone(),
                state: "done".into(),
                msg_id: st.msg_id.clone(),
            });
            if st.update_pkg {
                // 更新包就位：应用层接手验签与安装确认（签名未验，
                // 事件注释已写明，应用层绝不可跳过验签直接装）。
                self.emit(Event::UpdatePackageReady {
                    transfer_id: transfer_id.clone(),
                    path: final_path.to_string_lossy().to_string(),
                    name: st.name.clone(),
                    size: st.total,
                });
            }
            log::log_line(
                "files",
                &format!(
                    "接收完成：{}（{} 字节，校验：{}）→ {}",
                    st.name,
                    st.total,
                    verify_how,
                    final_path.display()
                ),
            );
        } else if land_failed {
            // 字节已校验通过、只是没存下去：报 save_failed 与校验
            // 失败分开；半成品保留原地，下次重发同一文件时按既有
            // 区间直接续传，不必从零再传一遍。
            self.emit(Event::TransferState {
                transfer_id: transfer_id.clone(),
                state: "save_failed".into(),
                msg_id: st.msg_id.clone(),
            });
            log::log_line(
                "files",
                &format!("接收落盘失败，半成品已保留待续传：{}", st.name),
            );
        } else {
            let _ = std::fs::remove_file(&st.part_path);
            self.emit(Event::TransferState {
                transfer_id: transfer_id.clone(),
                state: "verify_failed".into(),
                msg_id: st.msg_id.clone(),
            });
            log::log_line("files", &format!("接收校验失败，已删除半成品：{}", st.name));
        }
        // ⑳ 分段计时落日志：收片跨度（首片→FileDone 被处理）、收片处理
        // 累计、校验耗时、收完→确认总耗时。发送端另有一条等校验日志，
        // 两边相减即帧在接收队列里排队被嚼的时间。
        let span_ms = st
            .first_chunk_at
            .map(|t| t.elapsed().as_secs_f64() * 1000.0)
            .unwrap_or(0.0);
        log_line(
            "files",
            &format!(
                "essential: 接收计时 {}（{} 字节，{} 片）：收片跨度 {:.0} ms，收片处理累计 {:.0} ms，校验（{}）{:.0} ms，收完→发出确认 {:.0} ms",
                st.name,
                st.total,
                st.chunk_count,
                span_ms,
                st.process_ms,
                verify_how,
                verify_ms,
                done_t0.elapsed().as_secs_f64() * 1000.0,
            ),
        );
        session
            .conn
            .send(&Frame::Control(Control::FileVerify {
                transfer_id,
                ok,
                reason: if land_failed {
                    Some(bluelink_protocol::VERIFY_REASON_SAVE_FAILED.to_string())
                } else {
                    None
                },
            }))
            .await?;
        Ok(())
    }

    // ---------- 中继更新（内网机经外网机代下安装包） ----------

    /// 流水线取包：下载与蓝牙回传重叠进行（边下边传，总耗时取两段
    /// 的大者而非相加——v1.0.5 装版实报中继更新慢，定案优化）。
    /// 要约（FileOffer）要赶在下载完成前发出：总长取下载响应头；
    /// 校验和那时还没算出，要约先空着、由下载任务边下边算、随
    /// FileDone 迟到交付（接收方待定校验和、等到值才验）。这套只
    /// 对自报 relay_update_v2 的接收方启用（握手能力位把关）：旧版
    /// 接收方看不懂空校验和，返回 Err 让调用方回退串行老路。回执
    /// （版本+签名）在开传前就发给请求方，与串行路同一份 latest
    /// 快照，不存在版本/签名错位。
    async fn serve_update_fetch_pipelined(
        &self,
        session: &Arc<PeerSession>,
        req_id: &str,
        platform: &str,
    ) -> Result<(), ServiceError> {
        if !session.peer_relay_update_v2 {
            return Err(ServiceError::Other(
                "对端不支持中继流水线（版本较旧）".into(),
            ));
        }
        let t0 = std::time::Instant::now();
        let (info, dl) = Self::fetch_latest_update(platform)
            .await
            .map_err(ServiceError::Other)?;
        let fname = dl
            .rsplit('/')
            .next()
            .filter(|s| !s.is_empty())
            .unwrap_or("update-package.bin")
            .to_string();
        std::fs::create_dir_all(&self.updates_dir)
            .map_err(|e| ServiceError::Other(format!("建更新暂存目录失败：{e}")))?;
        let tmp = self.updates_dir.join(format!(".relay-{req_id}.tmp"));
        let (gate, dl_handle, total) = self
            .start_update_download(&dl, &tmp)
            .await
            .map_err(ServiceError::Other)?;
        if let Err(e) = session
            .conn
            .send(&Frame::Control(Control::UpdateFetchResult {
                req_id: req_id.to_string(),
                ok: true,
                error: None,
                version: Some(info.version.clone()),
                signature: Some(info.signature.clone()),
            }))
            .await
        {
            dl_handle.abort();
            let _ = tokio::time::timeout(std::time::Duration::from_secs(5), dl_handle).await;
            let _ = std::fs::remove_file(&tmp);
            return Err(ServiceError::Other(format!("回取包应答失败：{e}")));
        }
        // 传输 ID 由「版本+签名」派生（要约时校验和还不存在）：签名
        // 覆盖包内容，同版本同签名必是同一个包，接收方已有的 .part
        // 续传才接得上；同号换包签名必变、ID 跟着变，不会拼错包
        let transfer_id = derive_transfer_id(
            &format!("{}:{}", info.version, info.signature),
            &session.peer.device_id,
        );
        let msg_id = format!("update:{req_id}");
        let run = self
            .run_file_transfer(
                session,
                &tmp,
                fname,
                total,
                String::new(), // 校验和待定：随 FileDone 迟到交付
                transfer_id,
                msg_id,
                None,
                true,
                Some(gate),
            )
            .await;
        // 下载任务此时应已收尾；传输先失败时靠 abort 停下未完的下载。
        // abort 只是标记取消，须等任务真结束再删文件：Windows 上句柄
        // 未释放时删不掉、会留残包（评审整改）；等满 5 秒仍未结束就
        // 先删，删不掉记日志留痕，不无声吞掉。
        dl_handle.abort();
        let _ = tokio::time::timeout(std::time::Duration::from_secs(5), dl_handle).await;
        // 传完即删（与串行路同口径）：无论成败都不在本机留缓存包
        if let Err(e) = std::fs::remove_file(&tmp) {
            log::log_line(
                "update",
                &format!("中继暂存包删除失败（可能残留 {}）：{e}", tmp.display()),
            );
        }
        match run {
            Ok(TransferRun::Done { ok: true, .. }) => log::log_line(
                "update",
                &format!(
                    "essential: 中继取包完成（流水线）：{}，全程 {:.1} 秒",
                    info.version,
                    t0.elapsed().as_secs_f64()
                ),
            ),
            Ok(_) => log::log_line("update", "中继回传更新包未成功收尾（流水线）"),
            Err(e) => log::log_line("update", &format!("中继回传更新包失败（流水线）：{e}")),
        }
        Ok(())
    }

    /// 流水线下载：起一个后台任务把更新包流式落盘并推进水位门，
    /// 立即返回（水位门、任务句柄、总字节数）。拿不到可靠总长
    /// （无 Content-Length 或超上限）直接报错，调用方回退串行。
    async fn start_update_download(
        &self,
        url: &str,
        tmp_path: &Path,
    ) -> Result<(Arc<FetchGate>, tokio::task::JoinHandle<()>, u64), String> {
        const MAX_PKG_BYTES: u64 = 200 * 1024 * 1024;
        let client = Self::update_http_client();
        let mut resp = client
            .get(url)
            .send()
            .await
            .map_err(|e| format!("下载更新包失败：{e}"))?;
        if !resp.status().is_success() {
            return Err(format!("下载更新包失败：服务器返回 {}", resp.status()));
        }
        let total = resp
            .content_length()
            .filter(|n| *n > 0 && *n <= MAX_PKG_BYTES)
            .ok_or_else(|| "更新包缺少可靠总长，无法流水线".to_string())?;
        let (tx, rx) = tokio::sync::watch::channel(GateSnap::default());
        let gate = Arc::new(FetchGate {
            rx: tokio::sync::Mutex::new(rx),
        });
        let tmp = tmp_path.to_path_buf();
        let handle = tokio::spawn(async move {
            use tokio::io::AsyncWriteExt as _;
            let t0 = std::time::Instant::now();
            let mut snap = GateSnap::default();
            let run = async {
                let mut file = tokio::fs::File::create(&tmp)
                    .await
                    .map_err(|e| format!("建更新暂存文件失败：{e}"))?;
                let mut got: u64 = 0;
                let mut hasher = Sha256::new();
                while let Some(chunk) = resp
                    .chunk()
                    .await
                    .map_err(|e| format!("下载更新包中断：{e}"))?
                {
                    got += chunk.len() as u64;
                    if got > MAX_PKG_BYTES {
                        return Err("更新包大小异常（超过 200 MB），已中止".to_string());
                    }
                    hasher.update(&chunk);
                    file.write_all(&chunk)
                        .await
                        .map_err(|e| format!("写更新包失败：{e}"))?;
                    // 必须逐片 flush 再推进水位：tokio 的 File 内部带
                    // 写缓冲，不冲刷字节可能还停在缓冲里、没落到 OS，
                    // 发送侧按水位读盘会读到文件尾之外（实测教训）
                    file.flush()
                        .await
                        .map_err(|e| format!("写更新包失败：{e}"))?;
                    snap.ready = got;
                    let _ = tx.send(snap.clone());
                }
                file.flush()
                    .await
                    .map_err(|e| format!("写更新包失败：{e}"))?;
                // 流提前结束（已下字节 ≠ 响应头总长）按失败处理：不许
                // 带着半包校验和收尾，发送侧据此不带值发 FileDone，
                // 接收方待定校验和等不到值、干净判失败（评审整改）
                if got != total {
                    return Err(format!("下载更新包不完整：已下 {got} / 共 {total} 字节"));
                }
                Ok::<(u64, String), String>((got, format!("{:x}", hasher.finalize())))
            }
            .await;
            match run {
                Ok((got, sha_hex)) => {
                    let secs = t0.elapsed().as_secs_f64();
                    log::log_line(
                        "update",
                        &format!(
                            "essential: 中继代下完成（流水线）：{got} 字节，耗时 {secs:.1} 秒，均速 {:.0} KB/s",
                            if secs > 0.0 { got as f64 / secs / 1024.0 } else { 0.0 }
                        ),
                    );
                    snap.ready = snap.ready.max(got);
                    snap.done = true;
                    snap.sha256 = Some(sha_hex);
                    let _ = tx.send(snap);
                }
                Err(e) => {
                    log::log_line("update", &format!("中继代下失败（流水线）：{e}"));
                    snap.done = true;
                    snap.error = Some(e);
                    let _ = tx.send(snap);
                }
            }
        });
        Ok((gate, handle, total))
    }

    /// 中继代取/代下用的 HTTP 客户端：若环境里设了 HTTPS_PROXY 则
    /// 显式沿用（部分网络环境只能经代理出网）；没设时 reqwest 默认
    /// 认系统代理（system-proxy 特性，读 Windows 系统代理设置——
    /// 只开系统代理模式的 Clash 也能同路）。根证书除内置集外再并
    /// 入系统证书库——经企业代理出网时对端证书常由企业 CA 签发，
    /// 只认内置集会误判连不上。
    fn update_http_client() -> reqwest::Client {
        let mut builder = reqwest::Client::builder()
            .tls_built_in_native_certs(true)
            // 总超时与取包等待者（十分钟）对齐，防慢速连接无限挂起
            .timeout(std::time::Duration::from_secs(600))
            .connect_timeout(std::time::Duration::from_secs(30));
        if let Ok(p) = std::env::var("HTTPS_PROXY").or_else(|_| std::env::var("https_proxy")) {
            if let Ok(proxy) = reqwest::Proxy::all(&p) {
                builder = builder.proxy(proxy);
            }
        }
        builder.build().unwrap_or_else(|_| reqwest::Client::new())
    }

    /// 代取最新版更新信息：拉更新端点的 latest.json，按平台键取出
    /// 版本号、说明、下载地址与签名。端点与应用内更新（updater 插件）
    /// 同一地址——GitHub 最新正式版，草稿不会被推送到这里。
    async fn fetch_latest_update(platform: &str) -> Result<(RelayUpdateInfo, String), String> {
        const ENDPOINT: &str =
            "https://github.com/123zpc/BlueLink-Refactor/releases/latest/download/latest.json";
        let client = Self::update_http_client();
        let resp = client
            .get(ENDPOINT)
            .send()
            .await
            .map_err(|e| format!("连不上更新服务器：{e}"))?;
        if !resp.status().is_success() {
            return Err(format!("更新服务器返回 {}", resp.status()));
        }
        let v: serde_json::Value = resp
            .json()
            .await
            .map_err(|e| format!("更新信息解析失败：{e}"))?;
        let version = v
            .get("version")
            .and_then(|x| x.as_str())
            .unwrap_or_default()
            .to_string();
        if version.is_empty() {
            return Err("更新信息缺少版本号".into());
        }
        let notes = v
            .get("notes")
            .and_then(|x| x.as_str())
            .unwrap_or_default()
            .to_string();
        let entry = v
            .get("platforms")
            .and_then(|p| p.get(platform))
            .ok_or_else(|| format!("更新信息里没有本平台（{platform}）的安装包"))?;
        let dl = entry
            .get("url")
            .and_then(|x| x.as_str())
            .unwrap_or_default()
            .to_string();
        let signature = entry
            .get("signature")
            .and_then(|x| x.as_str())
            .unwrap_or_default()
            .to_string();
        if dl.is_empty() || signature.is_empty() {
            return Err("更新信息不完整（缺下载地址或签名）".into());
        }
        // 下载地址只认官方仓库域名：更新信息虽经 HTTPS 取回，多一道
        // 前缀校验防将来端点/内容被篡改时把下载引去别处（终局还有验签）
        if !dl.starts_with("https://github.com/") {
            return Err("更新信息里的下载地址不是官方地址，已拒绝".into());
        }
        Ok((
            RelayUpdateInfo {
                version,
                notes,
                signature,
            },
            dl,
        ))
    }

    /// 把最新版安装包下载到更新暂存目录，返回本地路径与本次取包所据
    /// 的更新信息（文件名取下载地址末段）。整体读入内存再落盘：安装
    /// 包十几 MB 可接受，换来失败时不留半截文件；落盘先写临时名再
    /// 改名，防半写文件被当完整包。大小上限 200 MB：官方包远小于此，
    /// 超限视为异常来源、直接拒绝（防异常响应打爆内存/磁盘）。
    async fn download_update_package(
        &self,
        platform: &str,
        req_id: &str,
    ) -> Result<(PathBuf, RelayUpdateInfo), String> {
        const MAX_PKG_BYTES: u64 = 200 * 1024 * 1024;
        let (info, dl) = Self::fetch_latest_update(platform).await?;
        let fname = dl
            .rsplit('/')
            .next()
            .filter(|s| !s.is_empty())
            .unwrap_or("update-package.bin")
            .to_string();
        // 计时只算包体下载本身（不含前面的 latest.json 请求，均速才准）
        let dl_t0 = std::time::Instant::now();
        let client = Self::update_http_client();
        let resp = client
            .get(&dl)
            .send()
            .await
            .map_err(|e| format!("下载更新包失败：{e}"))?;
        if !resp.status().is_success() {
            return Err(format!("下载更新包失败：服务器返回 {}", resp.status()));
        }
        if let Some(n) = resp.content_length() {
            if n > MAX_PKG_BYTES {
                return Err("更新包大小异常（超过 200 MB），已拒绝下载".into());
            }
        }
        let bytes = resp
            .bytes()
            .await
            .map_err(|e| format!("下载更新包中断：{e}"))?;
        if bytes.len() as u64 > MAX_PKG_BYTES {
            return Err("更新包大小异常（超过 200 MB），已拒绝".into());
        }
        std::fs::create_dir_all(&self.updates_dir)
            .map_err(|e| format!("建更新暂存目录失败：{e}"))?;
        let path = self.updates_dir.join(&fname);
        let tmp = self.updates_dir.join(format!(".relay-{req_id}.tmp"));
        std::fs::write(&tmp, &bytes).map_err(|e| format!("写更新包失败：{e}"))?;
        std::fs::rename(&tmp, &path).map_err(|e| format!("落更新包失败：{e}"))?;
        let secs = dl_t0.elapsed().as_secs_f64();
        log::log_line(
            "update",
            &format!(
                "essential: 中继代下完成（串行）：{} 字节，耗时 {secs:.1} 秒，均速 {:.0} KB/s",
                bytes.len(),
                if secs > 0.0 {
                    bytes.len() as f64 / secs / 1024.0
                } else {
                    0.0
                }
            ),
        );
        Ok((path, info))
    }

    /// 中继更新·被请求方处理查版本：代取最新版信息后回给请求方。
    async fn serve_update_check(
        &self,
        session: Arc<PeerSession>,
        req_id: String,
        platform: String,
    ) -> Result<(), ServiceError> {
        let (ok, version, notes, signature, error) =
            match Self::fetch_latest_update(&platform).await {
                Ok((info, _url)) => (
                    true,
                    Some(info.version),
                    Some(info.notes),
                    Some(info.signature),
                    None,
                ),
                Err(e) => (false, None, None, None, Some(e)),
            };
        session
            .conn
            .send(&Frame::Control(Control::UpdateCheckResult {
                req_id,
                ok,
                version,
                notes,
                signature,
                error,
            }))
            .await?;
        Ok(())
    }

    /// 中继更新·被请求方处理取包：下载安装包 → 回「已就绪」→ 经文件
    /// 通道（update_pkg 标记）发给请求方 → 无论成败删本地临时包
    /// （外网机不留缓存，用户定案）。包本体的到达与完整性由文件传输
    /// 自身的进度/校验事件负责，本函数只管下载阶段的成败回执。
    async fn serve_update_fetch(
        &self,
        session: Arc<PeerSession>,
        req_id: String,
        platform: String,
    ) -> Result<(), ServiceError> {
        // 先走流水线（边下边传）；前置条件备不齐（对端能力位/总长）
        // 才回退下面的串行老路。流水线一旦开传就不再回退（回执已发、
        // 传输已起），成败都由它自己的日志与传输事件收尾。
        match self
            .serve_update_fetch_pipelined(&session, &req_id, &platform)
            .await
        {
            Ok(()) => return Ok(()),
            Err(e) => log::log_line("update", &format!("中继流水线不可用（{e}），回退串行下载")),
        }
        let serial_t0 = std::time::Instant::now();
        let (tmp, info) = match self.download_update_package(&platform, &req_id).await {
            Ok(v) => v,
            Err(e) => {
                log::log_line("update", &format!("中继代下更新包失败：{e}"));
                let _ = session
                    .conn
                    .send(&Frame::Control(Control::UpdateFetchResult {
                        req_id,
                        ok: false,
                        error: Some(e),
                        version: None,
                        signature: None,
                    }))
                    .await;
                return Ok(());
            }
        };
        log::log_line(
            "update",
            &format!("中继代下更新包完成：{}，开始经蓝牙回传", tmp.display()),
        );
        if let Err(e) = session
            .conn
            .send(&Frame::Control(Control::UpdateFetchResult {
                req_id: req_id.clone(),
                ok: true,
                error: None,
                // 与下载同一次快照的版本与签名随应答回传，请求方据此
                // 核对所示版本、并以这份签名验包（评审补强：防两次
                // 请求间发布变化导致签名与包错位）
                version: Some(info.version.clone()),
                signature: Some(info.signature.clone()),
            }))
            .await
        {
            let _ = std::fs::remove_file(&tmp);
            return Err(ServiceError::Other(format!("回取包应答失败：{e}")));
        }
        let name = tmp
            .file_name()
            .map(|s| s.to_string_lossy().to_string())
            .unwrap_or_default();
        let size = std::fs::metadata(&tmp).map(|m| m.len()).unwrap_or(0);
        let sha = sha256_file(&tmp)?;
        let transfer_id = derive_transfer_id(&sha, &session.peer.device_id);
        let msg_id = format!("update:{req_id}");
        let run = self
            .run_file_transfer(
                &session,
                &tmp,
                name,
                size,
                sha,
                transfer_id,
                msg_id,
                None,
                true,
                None,
            )
            .await;
        // 传完即删：成功、失败、被取消都删，不在本机留缓存包
        let _ = std::fs::remove_file(&tmp);
        match run {
            Ok(TransferRun::Done { ok: true, .. }) => log::log_line(
                "update",
                &format!(
                    "essential: 中继取包完成（串行）：{}，全程 {:.1} 秒",
                    info.version,
                    serial_t0.elapsed().as_secs_f64()
                ),
            ),
            Ok(_) => log::log_line("update", "中继回传更新包未成功收尾（串行）"),
            Err(e) => log::log_line("update", &format!("中继回传更新包失败：{e}")),
        }
        Ok(())
    }

    /// 当前对端的中继更新能力：（对端名、对端版本、是否支持中继）。
    /// 未连接时返回 None。应用层据此做检查更新的分流提示。
    pub async fn peer_update_caps(&self) -> Option<(String, String, bool)> {
        let session = self.peer.lock().await.clone()?;
        Some((
            session.peer.name.clone(),
            session.peer_app_version.clone(),
            session.peer_relay_update,
        ))
    }

    /// 中继更新·请求方查版本：请当前对端代取最新版信息。
    pub async fn relay_update_check(
        &self,
        platform: &str,
    ) -> Result<RelayUpdateInfo, ServiceError> {
        let session = self.session().await?;
        let req_id = new_id();
        let (tx, rx) = oneshot::channel();
        self.update_check_waiters
            .lock()
            .await
            .insert(req_id.clone(), tx);
        if let Err(e) = session
            .conn
            .send(&Frame::Control(Control::UpdateCheckRequest {
                req_id: req_id.clone(),
                platform: platform.to_string(),
            }))
            .await
        {
            self.update_check_waiters.lock().await.remove(&req_id);
            return Err(ServiceError::Other(format!("发送中继查版本请求失败：{e}")));
        }
        match tokio::time::timeout(std::time::Duration::from_secs(120), rx).await {
            Ok(Ok(Ok(info))) => Ok(info),
            Ok(Ok(Err(msg))) => Err(ServiceError::Other(msg)),
            Ok(Err(_)) => {
                self.update_check_waiters.lock().await.remove(&req_id);
                Err(ServiceError::Other("对端连接已断开".into()))
            }
            Err(_) => {
                self.update_check_waiters.lock().await.remove(&req_id);
                Err(ServiceError::Other("对端取更新信息超时".into()))
            }
        }
    }

    /// 中继更新·请求方取包：请对端下载安装包并经文件通道回传。
    /// 返回（req_id, 对端本次取包实际所据的版本, 签名）；包的进度走
    /// 传输事件（msg_id 为 update:{req_id}），到达走
    /// UpdatePackageReady 事件，应用层据此推进更新框。
    pub async fn relay_update_fetch(
        &self,
        platform: &str,
    ) -> Result<(String, Option<String>, Option<String>), ServiceError> {
        let session = self.session().await?;
        let req_id = new_id();
        let (tx, rx) = oneshot::channel();
        self.update_fetch_waiters
            .lock()
            .await
            .insert(req_id.clone(), tx);
        if let Err(e) = session
            .conn
            .send(&Frame::Control(Control::UpdateFetchRequest {
                req_id: req_id.clone(),
                platform: platform.to_string(),
            }))
            .await
        {
            self.update_fetch_waiters.lock().await.remove(&req_id);
            return Err(ServiceError::Other(format!("发送中继取包请求失败：{e}")));
        }
        // 对端下载十几 MB 需要时间：给足十分钟，超时按失败处理
        match tokio::time::timeout(std::time::Duration::from_secs(600), rx).await {
            Ok(Ok(Ok((version, signature)))) => Ok((req_id, version, signature)),
            Ok(Ok(Err(msg))) => Err(ServiceError::Other(msg)),
            Ok(Err(_)) => {
                self.update_fetch_waiters.lock().await.remove(&req_id);
                Err(ServiceError::Other("对端连接已断开".into()))
            }
            Err(_) => {
                self.update_fetch_waiters.lock().await.remove(&req_id);
                Err(ServiceError::Other("对端下载更新包超时".into()))
            }
        }
    }

    /// 更新暂存目录（应用层校验待装包路径、清理无主包时用）。
    pub fn updates_dir(&self) -> PathBuf {
        self.updates_dir.clone()
    }

    // ---------- 存储与文件 ----------
    /// 设置页存储区：聊天记录占用走数据库统计，文件/缓存走下载目录实测。
    pub fn storage_stats(&self) -> StorageStats {
        let (chat_count, chat_bytes) = self.storage.message_stats().unwrap_or((0, 0));
        let mut files_bytes = 0u64;
        let mut files_count = 0u64;
        let mut cache_bytes = 0u64;
        if let Ok(rd) = std::fs::read_dir(self.download_dir()) {
            for e in rd.flatten() {
                let Ok(md) = e.metadata() else { continue };
                if md.is_dir() {
                    // #13 按日分夹后，落地文件在日期子目录里，统计要跟下去
                    if let Ok(sub) = std::fs::read_dir(e.path()) {
                        for se in sub.flatten() {
                            let Ok(smd) = se.metadata() else { continue };
                            if smd.is_file() {
                                files_bytes += smd.len();
                                files_count += 1;
                            }
                        }
                    }
                    continue;
                }
                if !md.is_file() {
                    continue;
                }
                if e.file_name().to_string_lossy().ends_with(".part") {
                    cache_bytes += md.len();
                } else {
                    files_bytes += md.len();
                    files_count += 1;
                }
            }
        }
        StorageStats {
            chat_count,
            chat_bytes,
            files_bytes,
            files_count,
            cache_bytes,
        }
    }

    /// 清理缓存：删掉已不在接收中的 .part 半成品文件，返回释放字节数。
    pub async fn clean_cache(&self) -> u64 {
        let active: HashSet<String> = self.recv_files.lock().await.keys().cloned().collect();
        let mut freed = 0u64;
        if let Ok(rd) = std::fs::read_dir(self.download_dir()) {
            for e in rd.flatten() {
                let name = e.file_name().to_string_lossy().to_string();
                let Some(tid) = name.strip_suffix(".part") else {
                    continue;
                };
                if active.contains(tid) {
                    continue;
                }
                let size = e.metadata().map(|m| m.len()).unwrap_or(0);
                if std::fs::remove_file(e.path()).is_ok() {
                    freed += size;
                }
            }
        }
        freed
    }

    /// 清空全部聊天记录（设置页存储区，二次确认后调用）。
    pub fn clear_chat_history(&self) -> Result<(), ServiceError> {
        self.storage.clear_all_messages()?;
        Ok(())
    }

    /// 按范围清空聊天记录（v2.6.5，#14；v1.0.2 ④ 加删文件选项）：range
    /// = "24h" | "7d" | "30d" | "all"。只清范围内的消息，范围外不动。
    /// delete_files=true 时，先按托管边界删磁盘文件、再清消息记录：
    /// 只删范围内消息关联的、位于应用托管边界内的实体文件——数据目录
    /// （默认下载目录的父目录，含 downloads/ 与 ai-att/）或当前下载
    /// 目录内；数据目录外的用户自有文件绝不碰（与改名功能的托管边界
    /// 同口径，并多认当前下载目录——用户改过保存目录后收到的文件也
    /// 在托管内）。同一份文件记录若还被范围外的消息引用，跳过不删。
    /// 返回（删除消息条数，删除文件个数）。
    pub fn clear_chat_history_range(
        &self,
        range: &str,
        delete_files: bool,
    ) -> Result<(u64, u64), ServiceError> {
        let now = now_ms();
        let cutoff = match range {
            "all" => None,
            "24h" => Some(now - 24 * 3600 * 1000),
            "7d" => Some(now - 7 * 24 * 3600 * 1000),
            "30d" => Some(now - 30 * 24 * 3600 * 1000),
            other => return Err(ServiceError::Other(format!("未知的清理范围：{other}"))),
        };
        let deleted_files = if delete_files {
            self.delete_files_in_range(cutoff)?
        } else {
            0
        };
        let n = self.storage.clear_messages_range(cutoff)?;
        log::log_line(
            "storage",
            &format!(
                "已按范围清空聊天记录（范围 {range}，共删除 {n} 条消息，相关文件 {deleted_files} 个）"
            ),
        );
        Ok((n, deleted_files))
    }

    /// 托管边界（v1.0.2 ④）：数据目录与当前下载目录，规范化后去重。
    /// 收到文件、AI 附件副本、暂存文档都在数据目录内；用户改过保存
    /// 目录后，当前下载目录也可能在数据目录外，两处都认。
    fn managed_roots(&self) -> Vec<PathBuf> {
        let mut roots = vec![self.download_dir()];
        // 数据目录（默认下载目录的父目录）也认；但父目录若是文件系统根
        // （如 "/" 或盘符根），starts_with 恒真等于无边界，直接跳过
        // （第三方评审：default_download_dir 为 "/x" 时 parent 是 "/"）。
        if let Some(parent) = self
            .default_download_dir
            .parent()
            .filter(|p| p.parent().is_some())
        {
            roots.push(parent.to_path_buf());
        }
        let mut canon: Vec<PathBuf> = roots
            .into_iter()
            .map(|p| {
                std::fs::canonicalize(&p).unwrap_or_else(|_| {
                    // 目录不存在时按词法规范化（去掉 . 与多余分隔符）
                    let mut out = PathBuf::new();
                    for c in p.components() {
                        use std::path::Component;
                        match c {
                            Component::CurDir => {}
                            Component::ParentDir => {
                                out.pop();
                            }
                            other => out.push(other.as_os_str()),
                        }
                    }
                    out
                })
            })
            .collect();
        canon.sort();
        canon.dedup();
        canon
    }

    /// 路径是否在托管边界内（v1.0.2 ④）：存在的文件规范化后比对；
    /// 已不在磁盘的按词法绝对路径比对（记录路径失效时仍按边界判定）。
    fn path_is_managed(&self, path: &str, roots: &[PathBuf]) -> bool {
        let p = PathBuf::from(path);
        let abs = if p.is_absolute() {
            p.clone()
        } else {
            std::env::current_dir().unwrap_or_default().join(p)
        };
        let norm = std::fs::canonicalize(&abs).unwrap_or(abs);
        roots.iter().any(|r| norm.starts_with(r))
    }

    /// 删范围内的关联文件（v1.0.2 ④）：先收集候选、逐项过托管边界与
    /// 范围外引用检查，磁盘删完再回删记录；边界外、被范围外消息引用、
    /// 磁盘删除失败的一律跳过（只记日志，不让单文件失败拖垮整次清理）。
    /// 返回实际删除的文件个数。
    fn delete_files_in_range(&self, cutoff_ms: Option<i64>) -> Result<u64, ServiceError> {
        let roots = self.managed_roots();
        let cands = self.storage.clear_file_candidates_range(cutoff_ms)?;
        let mut file_ids = Vec::new();
        let mut ai_att_files: Vec<(String, String)> = Vec::new();
        let mut deleted = 0u64;
        // 同一份文件可能被两条消息引用（直发 + 图片组各挂一次），
        // 候选里会出现两次——只删、只计一次，不虚增 toast 里的个数。
        let mut seen: std::collections::HashSet<&str> = std::collections::HashSet::new();
        for (fid, path, mid) in &cands {
            if !self.path_is_managed(path, &roots) {
                continue;
            }
            if let Some(id) = fid {
                if !seen.insert(id.as_str()) {
                    continue;
                }
                if self.storage.file_referenced_outside_range(id, cutoff_ms)? {
                    continue;
                }
            }
            match std::fs::remove_file(path) {
                Ok(()) => {}
                Err(e) if e.kind() == std::io::ErrorKind::NotFound => {}
                Err(e) => {
                    log::log_line(
                        "storage",
                        &format!("清理相关文件失败（已跳过）：{path} {e}"),
                    );
                    continue;
                }
            }
            deleted += 1;
            if let Some(id) = fid {
                file_ids.push(id.clone());
            } else {
                // AI 附件按 (message_id, path) 回删（第三方评审）：只登记
                // 磁盘确已删除的那一份，同消息其他附件的登记行不受影响。
                ai_att_files.push((mid.clone(), path.clone()));
            }
        }
        self.storage
            .delete_cleared_files(&file_ids, &ai_att_files)?;
        Ok(deleted)
    }

    /// 删单会话内的关联文件（v1.0.2 ④）：口径与范围版一致，作用域改为
    /// 整个会话（不分时间）。返回实际删除的文件个数。
    fn delete_files_in_conversation(&self, conv_id: &str) -> Result<u64, ServiceError> {
        let roots = self.managed_roots();
        let cands = self.storage.clear_file_candidates_conversation(conv_id)?;
        let mut file_ids = Vec::new();
        let mut ai_att_files: Vec<(String, String)> = Vec::new();
        let mut deleted = 0u64;
        // 同上：同一 file_id 在候选里出现多次时只删、只计一次。
        let mut seen: std::collections::HashSet<&str> = std::collections::HashSet::new();
        for (fid, path, mid) in &cands {
            if !self.path_is_managed(path, &roots) {
                continue;
            }
            if let Some(id) = fid {
                if !seen.insert(id.as_str()) {
                    continue;
                }
                if self
                    .storage
                    .file_referenced_outside_conversation(id, conv_id)?
                {
                    continue;
                }
            }
            match std::fs::remove_file(path) {
                Ok(()) => {}
                Err(e) if e.kind() == std::io::ErrorKind::NotFound => {}
                Err(e) => {
                    log::log_line(
                        "storage",
                        &format!("清理相关文件失败（已跳过）：{path} {e}"),
                    );
                    continue;
                }
            }
            deleted += 1;
            if let Some(id) = fid {
                file_ids.push(id.clone());
            } else {
                ai_att_files.push((mid.clone(), path.clone()));
            }
        }
        self.storage
            .delete_cleared_files(&file_ids, &ai_att_files)?;
        Ok(deleted)
    }

    /// #8（v2.6.6）：查看器内手动改名——用户给出的文件名+后缀即该
    /// 文件的最终身份：落库（消息正文与文件记录同步改），之后不再
    /// 被自动识别重猜。磁盘实体只对应用托管文件真改名（位于本机
    /// 数据目录内：接收文件在 downloads、暂存文档在 outbox；冲突
    /// 自动加 (n) 去重）；用户自有原文件（发送时引用、路径在数据
    /// 目录外）绝不碰磁盘、只改应用内身份。返回最终生效的文件名。
    pub fn rename_message_file(
        &self,
        message_id: &str,
        new_name: &str,
    ) -> Result<String, ServiceError> {
        let name = new_name.trim();
        if name.is_empty() {
            return Err(ServiceError::Other("文件名不能为空".into()));
        }
        // Windows 侧补强（评审）：`:` 可拼出 C:foo 驱动器相对路径
        // 跳出目标目录；尾随点/空格与保留名（CON/NUL/COM1…）会让
        // fs::rename 失败或行为异常，一并拒绝。
        let stem_up = name.split('.').next().unwrap_or("").to_ascii_uppercase();
        let reserved = matches!(
            stem_up.as_str(),
            "CON"
                | "PRN"
                | "AUX"
                | "NUL"
                | "COM1"
                | "COM2"
                | "COM3"
                | "COM4"
                | "COM5"
                | "COM6"
                | "COM7"
                | "COM8"
                | "COM9"
                | "LPT1"
                | "LPT2"
                | "LPT3"
                | "LPT4"
                | "LPT5"
                | "LPT6"
                | "LPT7"
                | "LPT8"
                | "LPT9"
        );
        if name.len() > 160
            || name.contains('/')
            || name.contains('\\')
            || name
                .chars()
                .any(|c| c.is_control() || ":*?\"<>|".contains(c))
            || name == "."
            || name == ".."
            || name.ends_with('.')
            || name.ends_with(' ')
            || reserved
        {
            return Err(ServiceError::Other("文件名不合法".into()));
        }
        let msg = self
            .storage
            .get_message(message_id)?
            .ok_or_else(|| ServiceError::Other("消息不存在".into()))?;
        let file_id = msg
            .file_id
            .clone()
            .ok_or_else(|| ServiceError::Other("该消息没有关联文件".into()))?;
        let mut meta = self
            .storage
            .get_file(&file_id)?
            .ok_or_else(|| ServiceError::Other("文件记录不存在".into()))?;
        let mut final_name = name.to_string();
        let mut renamed_from: Option<PathBuf> = None;
        let old_path = PathBuf::from(&meta.path);
        // 应用托管判定：路径在本机数据目录内（downloads/outbox 等）
        let data_root = self
            .default_download_dir
            .parent()
            .map(|p| p.to_path_buf())
            .unwrap_or_else(|| self.download_dir());
        if !meta.path.is_empty() && old_path.starts_with(&data_root) && old_path.is_file() {
            if let Some(dir) = old_path.parent() {
                let mut target = dir.join(name);
                if target != old_path && target.exists() {
                    // 冲突去重：stem (n).ext
                    let (stem, ext) = match name.rfind('.') {
                        Some(i) if i > 0 => (&name[..i], &name[i + 1..]),
                        _ => (name, ""),
                    };
                    let mut n = 1u32;
                    loop {
                        let cand = if ext.is_empty() {
                            format!("{stem} ({n})")
                        } else {
                            format!("{stem} ({n}).{ext}")
                        };
                        target = dir.join(&cand);
                        if !target.exists() {
                            final_name = cand;
                            break;
                        }
                        n += 1;
                        if n > 999 {
                            return Err(ServiceError::Other("同名文件过多，改名失败".into()));
                        }
                    }
                }
                if target != old_path {
                    std::fs::rename(&old_path, &target)?;
                    renamed_from = Some(old_path.clone());
                    meta.path = target.to_string_lossy().to_string();
                }
            }
        }
        meta.name = final_name.clone();
        // 落库与磁盘改名尽量原子（评审补强）：任一落库失败就把
        // 磁盘名改回去，不许留下「磁盘新名、记录旧名」的孤儿。
        let db = (|| -> Result<(), ServiceError> {
            self.storage.save_file(&meta)?;
            self.storage.update_message_body(message_id, &final_name)?;
            Ok(())
        })();
        if let Err(e) = db {
            if let Some(from) = &renamed_from {
                let _ = std::fs::rename(&meta.path, from);
            }
            return Err(e);
        }
        log::log_line(
            "files",
            &format!(
                "文件已改名（查看器手动定名）：{} → {}",
                msg.body, final_name
            ),
        );
        Ok(final_name)
    }

    /// 在接收目录里定位一个已落地文件：根目录优先，其次按日分夹
    /// （#13 的 YYYY-MM-DD 子目录）。记录路径失效时的兜底定位用。
    fn find_received_file(&self, name: &str) -> Option<PathBuf> {
        let root = self.download_dir();
        let direct = root.join(name);
        if direct.exists() {
            return Some(direct);
        }
        if let Ok(rd) = std::fs::read_dir(&root) {
            // 日期目录按名倒序（最新日期优先）：同名文件多日各一份时
            // 取最近的那份（第三方评审采纳：read_dir 顺序不定）
            let mut dirs: Vec<PathBuf> = rd
                .flatten()
                .map(|e| e.path())
                .filter(|p| p.is_dir())
                .filter(|p| {
                    let dn = p.file_name().unwrap_or_default().to_string_lossy();
                    dn.len() == 10
                        && dn.as_bytes().get(4) == Some(&b'-')
                        && dn.as_bytes().get(7) == Some(&b'-')
                        && dn.chars().filter(|c| *c != '-').all(|c| c.is_ascii_digit())
                })
                .collect();
            dirs.sort();
            for p in dirs.iter().rev() {
                let cand = p.join(name);
                if cand.exists() {
                    return Some(cand);
                }
            }
        }
        None
    }

    /// 一条文件消息对应的本地文件信息（文件菜单用）：路径优先取记录值，
    /// 接收文件记录缺失时按下载目录 + 文件名兜底定位。
    pub fn file_info(&self, message_id: &str) -> Result<Option<MessageFileInfo>, ServiceError> {
        let Some(m) = self.storage.get_message(message_id)? else {
            return Ok(None);
        };
        let Some(file_id) = m.file_id else {
            return Ok(None);
        };
        let Some(meta) = self.storage.get_file(&file_id)? else {
            return Ok(None);
        };
        let recorded = PathBuf::from(&meta.path);
        let path = if !meta.path.is_empty() && recorded.exists() {
            Some(recorded)
        } else if let Some(found) = self.find_received_file(&meta.name) {
            Some(found)
        } else if !meta.path.is_empty() {
            Some(recorded)
        } else {
            None
        };
        let exists = path.as_ref().map(|p| p.exists()).unwrap_or(false);
        Ok(Some(MessageFileInfo {
            name: meta.name,
            size: meta.size,
            path: path.map(|p| p.to_string_lossy().to_string()),
            exists,
        }))
    }

    /// 图片组的全部成员文件信息（组气泡缩略图/图片查看器/保存全部
    /// 用）：按清单顺序逐个定位本地路径，定位口径与 file_info 一致
    /// （记录路径优先，缺失时按下载目录 + 文件名兜底）。
    pub fn group_files(&self, message_id: &str) -> Result<Vec<MessageFileInfo>, ServiceError> {
        let Some(m) = self.storage.get_message(message_id)? else {
            return Ok(Vec::new());
        };
        let mut out = Vec::new();
        for it in parse_group_manifest(&m.body) {
            let Some(meta) = self.storage.get_file(&it.file_id)? else {
                continue;
            };
            let recorded = PathBuf::from(&meta.path);
            let path = if !meta.path.is_empty() && recorded.exists() {
                Some(recorded)
            } else if let Some(found) = self.find_received_file(&meta.name) {
                Some(found)
            } else if !meta.path.is_empty() {
                Some(recorded)
            } else {
                None
            };
            let exists = path.as_ref().map(|p| p.exists()).unwrap_or(false);
            out.push(MessageFileInfo {
                name: meta.name,
                size: meta.size,
                path: path.map(|p| p.to_string_lossy().to_string()),
                exists,
            });
        }
        Ok(out)
    }

    /// 「保存全部图片」：把组内已落盘的图片按发送顺序复制到目标
    /// 目录，命名为 1、2、3…（保留各自扩展名，序号与组内位置对齐，
    /// 缺失的成员跳过不占号错位）。返回（成功数， 总数）。
    pub fn save_group_images(
        &self,
        message_id: &str,
        dir: &Path,
    ) -> Result<(usize, usize), ServiceError> {
        let files = self.group_files(message_id)?;
        std::fs::create_dir_all(dir)?;
        let mut ok = 0usize;
        for (i, f) in files.iter().enumerate() {
            if !f.exists {
                continue;
            }
            let Some(src) = &f.path else { continue };
            let ext = Path::new(&f.name)
                .extension()
                .map(|e| format!(".{}", e.to_string_lossy()))
                .unwrap_or_default();
            let dst = dir.join(format!("{}{}", i + 1, ext));
            if std::fs::copy(src, &dst).is_ok() {
                ok += 1;
            }
        }
        Ok((ok, files.len()))
    }

    // ---------- AI ----------
    /// 确保存在 AI 会话，返回会话 ID。
    pub fn ensure_ai_conversation(&self) -> Result<String, ServiceError> {
        let id = "ai-default".to_string();
        self.storage.create_conversation(&Conversation {
            id: id.clone(),
            kind: ConversationKind::Ai,
            peer_device_id: None,
            title: "AI 助手".into(),
            draft: String::new(),
            last_read_id: None,
            created_at: now_ms(),
        })?;
        Ok(id)
    }

    /// ㉕ 新建一条 AI 会话：id 以 ai- 开头（定位链路按前缀识别 AI 会话），
    /// 标题默认「新会话」，用户可改名。ai-default「AI 助手」不受影响。
    pub fn create_ai_conversation(
        &self,
        title: Option<String>,
    ) -> Result<Conversation, ServiceError> {
        let conv = Conversation {
            id: format!("ai-{}", new_id()),
            kind: ConversationKind::Ai,
            peer_device_id: None,
            title: title
                .map(|t| t.trim().to_string())
                .filter(|t| !t.is_empty())
                .unwrap_or_else(|| "新会话".into()),
            draft: String::new(),
            last_read_id: None,
            created_at: now_ms(),
        };
        self.storage.create_conversation(&conv)?;
        Ok(conv)
    }

    /// ㉕ AI 会话改名并持久化：只许改 Ai 类会话（设备会话名是对方设备名，
    /// 不归用户改）。
    pub fn rename_ai_conversation(&self, conv_id: &str, title: &str) -> Result<(), ServiceError> {
        // v2.6.6 #10② 双保险：默认会话「AI 助手」不可改名（前端已禁用
        // 入口，这里再拦一道，报错文案与前端提示同口径）
        if conv_id == "ai-default" {
            return Err(ServiceError::Other("默认会话「AI 助手」不能改名".into()));
        }
        let title = title.trim();
        if title.is_empty() {
            return Err(ServiceError::Other("会话名不能为空".into()));
        }
        let conv = self
            .storage
            .list_conversations()?
            .into_iter()
            .find(|c| c.id == conv_id)
            .ok_or_else(|| ServiceError::Other("会话不存在".into()))?;
        if conv.kind != ConversationKind::Ai {
            return Err(ServiceError::Other("只能给 AI 会话改名".into()));
        }
        self.storage.rename_conversation(conv_id, title)?;
        Ok(())
    }

    /// 删除一条 AI 会话（v2.6.2，#3）：连同全部消息一并清除、重启
    /// 不复活。默认会话「AI 助手」（ai-default）不可删——问AI 的固定
    /// 落点在它，删了会让落点悬空；设备会话不归这里管。
    pub fn delete_ai_conversation(&self, conv_id: &str) -> Result<(), ServiceError> {
        if conv_id == "ai-default" {
            return Err(ServiceError::Other("默认会话「AI 助手」不能删除".into()));
        }
        let conv = self
            .storage
            .list_conversations()?
            .into_iter()
            .find(|c| c.id == conv_id)
            .ok_or_else(|| ServiceError::Other("会话不存在".into()))?;
        if conv.kind != ConversationKind::Ai {
            return Err(ServiceError::Other("只能删除 AI 会话".into()));
        }
        self.storage.delete_conversation(conv_id)?;
        log::log_line(
            "ai",
            &format!("已删除 AI 会话「{}」（含全部消息）", conv.title),
        );
        Ok(())
    }

    /// 清空一条 AI 会话的全部聊天记录（v2.6.6，#10②；v1.0.2 ④ 加删
    /// 文件选项，与设置页范围清空同口径）：会话保留、只清消息。默认会
    /// 话「AI 助手」**放行**——这是它唯一允许的编辑操作（不可删/不可
    /// 改名/不可移动，记录可清）。delete_files=true 时连同本会话消息
    /// 关联的托管边界内实体文件（主要是 ai-att/ 下的附件副本）一并删除。
    /// 返回（删除消息条数，删除文件个数）。
    pub fn clear_ai_conversation_messages(
        &self,
        conv_id: &str,
        delete_files: bool,
    ) -> Result<(u64, u64), ServiceError> {
        let conv = self
            .storage
            .list_conversations()?
            .into_iter()
            .find(|c| c.id == conv_id)
            .ok_or_else(|| ServiceError::Other("会话不存在".into()))?;
        if conv.kind != ConversationKind::Ai {
            return Err(ServiceError::Other("只能清空 AI 会话的记录".into()));
        }
        let deleted_files = if delete_files {
            self.delete_files_in_conversation(conv_id)?
        } else {
            0
        };
        let n = self.storage.clear_conversation_messages(conv_id)?;
        log::log_line(
            "ai",
            &format!(
                "已清空 AI 会话「{}」的聊天记录 {n} 条，相关文件 {deleted_files} 个",
                conv.title
            ),
        );
        Ok((n, deleted_files))
    }

    /// ㉕ 解析 AI 页当前打开的会话：前端传了就校验必须是已存在的 Ai
    /// 会话，没传（或问AI 等固定落点）用 ai-default「AI 助手」。
    fn resolve_ai_conversation(&self, conv_id: Option<String>) -> Result<String, ServiceError> {
        match conv_id {
            None => self.ensure_ai_conversation(),
            Some(id) => {
                let conv = self
                    .storage
                    .list_conversations()?
                    .into_iter()
                    .find(|c| c.id == id);
                match conv {
                    Some(c) if c.kind == ConversationKind::Ai => Ok(id),
                    _ => Err(ServiceError::Other("AI 会话不存在".into())),
                }
            }
        }
    }

    /// 在 AI 会话里提问：走「默认 AI」来源（本机配置 / 连接设备的 AI / 自动）。
    /// ㉕ 起跟随 AI 页当前打开的会话（conversation_id），不传则落 ai-default。
    pub async fn ai_send(
        self: &Arc<Self>,
        text: &str,
        thinking: Option<bool>,
        conversation_id: Option<String>,
        attachments: Vec<AiAttachmentIn>,
        cancel: Option<CancelToken>,
    ) -> Result<Message, ServiceError> {
        let conv_id = self.resolve_ai_conversation(conversation_id)?;
        self.ai_push_and_answer(&conv_id, text, thinking, &attachments, cancel)
            .await
    }

    /// 聊天页「问AI」：把某条聊天消息作为上下文发给默认 AI，问答落在 AI 会话里
    /// （用户消息带出处标题，方便在 AI 页接着追问）。
    pub async fn ai_ask_message(
        self: &Arc<Self>,
        conv_id: &str,
        msg_id: &str,
        thinking: Option<bool>,
        extra: Option<String>,
        cancel: Option<CancelToken>,
    ) -> Result<Message, ServiceError> {
        let orig = self
            .storage
            .get_message(msg_id)?
            .ok_or_else(|| ServiceError::Other("要问 AI 的消息不存在".into()))?;
        let title = self
            .storage
            .list_conversations()?
            .into_iter()
            .find(|c| c.id == conv_id)
            .map(|c| c.title)
            .unwrap_or_else(|| "聊天".into());
        let ai_conv = self.ensure_ai_conversation()?;
        // ㉒：引用消息只作上下文；用户补了自己的问题时一并组装，
        // 没补（extra 为空）则按引用原文问（旧行为兜底）。
        let extra = extra.unwrap_or_default();
        let extra = extra.trim();
        let body = if extra.is_empty() {
            format!("【来自与「{title}」的聊天】\n{}", orig.body)
        } else {
            format!(
                "【来自与「{title}」的聊天】\n{}\n\n【我的问题】\n{}",
                orig.body, extra
            )
        };
        log_line(
            "ai",
            &format!(
                "essential: 问AI 发起（引用消息 {}，带补充问题={}）",
                msg_id,
                !extra.is_empty()
            ),
        );
        self.ai_push_and_answer(&ai_conv, &body, thinking, &[], cancel)
            .await
    }

    /// 聊天框 @AI 提问：问题与回答都落在当前聊天会话里（仅本机保存，不发给对方），
    /// 来源由前端 @ 选择决定（本机 / 对方设备 / 默认）。
    pub async fn chat_ask_ai(
        self: &Arc<Self>,
        conv_id: &str,
        source: AiSource,
        text: &str,
        thinking: Option<bool>,
        cancel: Option<CancelToken>,
    ) -> Result<Message, ServiceError> {
        let mut q = Message {
            id: new_id(),
            conversation_id: conv_id.to_string(),
            sender: Sender::Me,
            kind: MessageKind::Text,
            body: text.to_string(),
            file_id: None,
            reply_to: None,
            status: MessageStatus::Sent,
            created_at: now_ms(),
            seq: 0,
        };
        let qid = q.id.clone();
        q.seq = self.storage.insert_message(&q)?;
        self.emit(Event::MessageNew(q));
        // @ 选择「默认」时按设置里的默认来源走（未设置则自动）
        let source = if source == AiSource::Auto {
            self.default_ai_source()
        } else {
            source
        };
        let msgs = vec![ChatMessage {
            role: "user".into(),
            content: text.to_string(),
        }];
        let opts = AiCallOptions {
            thinking,
            ..Default::default()
        };
        let outcome = self
            .chat_core_src(&msgs, None, source, &opts, cancel)
            .await?;
        if outcome.thinking_applied == Some(false) {
            self.emit(Event::AiThinkingNote);
        }
        let mut a = Message {
            id: new_id(),
            conversation_id: conv_id.to_string(),
            sender: Sender::Ai,
            kind: MessageKind::Text,
            body: outcome.text,
            file_id: None,
            reply_to: Some(qid),
            status: MessageStatus::Received,
            created_at: now_ms(),
            seq: 0,
        };
        a.seq = self.storage.insert_message(&a)?;
        self.emit(Event::MessageNew(a.clone()));
        Ok(a)
    }

    /// 聊天里 @AI 回答的重新生成（v2.6.1 补齐 ⑭）：按回答消息定位它
    /// 引用的问题，删掉旧回答、用默认来源重新提问，新回答挂回原问题。
    /// 动作记 essential 日志——「点了没反应」必须能凭日志分辨是没发出还是在等。
    pub async fn chat_regenerate_ai(
        self: &Arc<Self>,
        answer_msg_id: &str,
        thinking: Option<bool>,
        cancel: Option<CancelToken>,
    ) -> Result<Message, ServiceError> {
        let answer = self
            .storage
            .get_message(answer_msg_id)?
            .ok_or_else(|| ServiceError::Other("要重新生成的回答不存在".into()))?;
        if answer.sender != Sender::Ai {
            return Err(ServiceError::Other("只能重新生成 AI 的回答".into()));
        }
        let qid = answer
            .reply_to
            .clone()
            .ok_or_else(|| ServiceError::Other("这条回答没有对应的问题，无法重新生成".into()))?;
        let question = self
            .storage
            .get_message(&qid)?
            .ok_or_else(|| ServiceError::Other("原问题已不存在，无法重新生成".into()))?;
        log::log_line(
            "ai",
            &format!(
                "重新生成（聊天 @AI 回答）：已发出新请求（会话 {}）",
                answer.conversation_id
            ),
        );
        let msgs = vec![ChatMessage {
            role: "user".into(),
            content: question.body.clone(),
        }];
        let opts = AiCallOptions {
            thinking,
            ..Default::default()
        };
        let source = self.default_ai_source();
        // 先生成、新答到手再删旧答：生成失败时原回答不丢
        let outcome = self
            .chat_core_src(&msgs, None, source, &opts, cancel)
            .await?;
        self.storage.delete_message(answer_msg_id)?;
        if outcome.thinking_applied == Some(false) {
            self.emit(Event::AiThinkingNote);
        }
        let mut a = Message {
            id: new_id(),
            conversation_id: answer.conversation_id.clone(),
            sender: Sender::Ai,
            kind: MessageKind::Text,
            body: outcome.text,
            file_id: None,
            reply_to: Some(qid),
            status: MessageStatus::Received,
            created_at: now_ms(),
            seq: 0,
        };
        a.seq = self.storage.insert_message(&a)?;
        self.emit(Event::MessageNew(a.clone()));
        Ok(a)
    }

    /// ㉓ 上下文组装（发送端一处，本机与对端转发两条路共用）：按 token
    /// 预算从最新往旧装历史、装满为止；最新一条无条件完整保留（最新
    /// 一轮不许截断）。被预算丢弃的老内容先摘要成一段纪要（见
    /// ai_summary_for），纪要作为 system 注记放最前面。
    /// AI 文本附件展开（v1.0.1）：把一条消息变成送模型的完整内容——
    /// 正文之后逐个拼「附件：文件名 + 代码块包裹的内容」。本机调用与
    /// 对方转发共用 assemble_ai_context 的组装结果，附件内容随问题走
    /// 既有通道、不另传文件实体。附件文件缺失时给占位说明，不静默丢。
    fn ai_content_of(m: &Message, att_map: &HashMap<String, Vec<AiAttachment>>) -> String {
        let Some(list) = att_map.get(&m.id) else {
            return m.body.clone();
        };
        let mut s = m.body.clone();
        for a in list {
            let content = std::fs::read_to_string(&a.path)
                .unwrap_or_else(|_| "（附件内容文件缺失）".to_string());
            if !s.is_empty() {
                s.push_str("\n\n");
            }
            s.push_str(&format!("附件：{}\n```\n{}\n```", a.name, content));
        }
        s
    }

    async fn assemble_ai_context(
        self: &Arc<Self>,
        conv_id: &str,
    ) -> Result<Vec<ChatMessage>, ServiceError> {
        let all = self.storage.list_messages(conv_id, None, 100_000)?;
        // 附件按消息分组（没有附件的会话这里是空表，行为与旧版一致）
        let mut att_map: HashMap<String, Vec<AiAttachment>> = HashMap::new();
        for r in self.storage.ai_attachments_for_conversation(conv_id)? {
            att_map.entry(r.message_id.clone()).or_default().push(r);
        }
        let expanded: Vec<String> = all
            .iter()
            .map(|m| Self::ai_content_of(m, &att_map))
            .collect();
        let bodies: Vec<&str> = expanded.iter().map(|s| s.as_str()).collect();
        let kept_from = ai_kept_from(&bodies);
        let dropped = &all[..kept_from];
        let kept = &all[kept_from..];
        let kept_tokens: usize = expanded[kept_from..]
            .iter()
            .map(|b| estimate_tokens(b) + 4)
            .sum();
        log_line(
            "ai",
            &format!(
                "essential: 上下文组装（会话 {conv_id}）：共 {} 条，保留 {} 条（估算 {kept_tokens} token），丢弃 {} 条走摘要",
                all.len(),
                kept.len(),
                dropped.len()
            ),
        );
        let mut out: Vec<ChatMessage> = Vec::new();
        if !dropped.is_empty() {
            if let Some(summary) = self.ai_summary_for(conv_id, dropped, &att_map).await {
                out.push(ChatMessage {
                    role: "system".into(),
                    content: format!("此前对话摘要：{summary}"),
                });
            }
        }
        for (i, m) in kept.iter().enumerate() {
            out.push(ChatMessage {
                role: if m.sender == Sender::Ai {
                    "assistant".into()
                } else {
                    "user".into()
                },
                content: expanded[kept_from + i].clone(),
            });
        }
        Ok(out)
    }

    /// ㉓ 被预算丢弃的老内容摘要：纪要按会话存 settings（覆盖水位
    /// ai_summary_upto_<会话> + 正文 ai_summary_text_<会话>）。已有纪要
    /// 只覆盖到水位时，把旧纪要与新丢弃段合并重摘一次；没有新丢弃段
    /// 直接用旧纪要。任何失败都退化（用旧纪要或纯截断），不阻塞发送。
    async fn ai_summary_for(
        self: &Arc<Self>,
        conv_id: &str,
        dropped: &[Message],
        att_map: &HashMap<String, Vec<AiAttachment>>,
    ) -> Option<String> {
        let upto_key = format!("ai_summary_upto_{conv_id}");
        let text_key = format!("ai_summary_text_{conv_id}");
        let old_upto: i64 = self
            .storage
            .get_setting(&upto_key)
            .ok()
            .flatten()
            .and_then(|s| s.parse().ok())
            .unwrap_or(0);
        let old_text = self
            .storage
            .get_setting(&text_key)
            .ok()
            .flatten()
            .unwrap_or_default();
        let max_seq = dropped.iter().map(|m| m.seq).max().unwrap_or(0);
        if max_seq <= old_upto {
            return if old_text.is_empty() {
                None
            } else {
                Some(old_text)
            };
        }
        let mut src = String::new();
        if !old_text.is_empty() {
            src.push_str(&format!("【已有摘要】{old_text}\n"));
        }
        for m in dropped.iter().filter(|m| m.seq > old_upto) {
            let who = if m.sender == Sender::Ai {
                "AI"
            } else {
                "用户"
            };
            src.push_str(&format!("{who}：{}\n", Self::ai_content_of(m, att_map)));
        }
        let prompt = format!(
            "请把下面这段对话压缩成一段不超过 {} 字的中文纪要，只保留后续对话需要知道的事实、话题与结论，不要寒暄、不要分点罗列，写成连贯的一段话：\n\n{src}",
            AI_SUMMARY_MAX_CHARS
        );
        let msgs = vec![ChatMessage {
            role: "user".into(),
            content: prompt,
        }];
        let opts = AiCallOptions::default();
        let source = self.default_ai_source();
        // on_delta=None：摘要调用不往界面推流式增量，安静地一次拿全；
        // 内部调用不接用户取消（None），与旧行为一致
        match self.chat_core_src(&msgs, None, source, &opts, None).await {
            Ok(outcome) => {
                let mut text = outcome.text.trim().to_string();
                if text.chars().count() > AI_SUMMARY_MAX_CHARS {
                    text = text.chars().take(AI_SUMMARY_MAX_CHARS).collect();
                }
                if text.is_empty() {
                    return if old_text.is_empty() {
                        None
                    } else {
                        Some(old_text)
                    };
                }
                let _ = self.storage.set_setting(&upto_key, &max_seq.to_string());
                let _ = self.storage.set_setting(&text_key, &text);
                log_line(
                    "ai",
                    &format!(
                        "essential: 历史摘要已更新（会话 {conv_id}，覆盖至 seq {max_seq}，{} 字）",
                        text.chars().count()
                    ),
                );
                Some(text)
            }
            Err(e) => {
                log_line(
                    "ai",
                    &format!("essential: 历史摘要生成失败，退化为纯截断：{e}"),
                );
                if old_text.is_empty() {
                    None
                } else {
                    Some(old_text)
                }
            }
        }
    }

    /// 把一条用户消息写入 AI 会话并生成回复（AI 页提问与「问AI」共用）。
    async fn ai_push_and_answer(
        self: &Arc<Self>,
        conv_id: &str,
        text: &str,
        thinking: Option<bool>,
        attachments: &[AiAttachmentIn],
        cancel: Option<CancelToken>,
    ) -> Result<Message, ServiceError> {
        // AI 文本附件第二道闸（v1.0.1）：前端已验，这里防绕过——
        // 单件/总量/件数任一超限整条拒绝，绝不静默截断。
        if !attachments.is_empty() {
            if attachments.len() > AI_ATT_MAX_COUNT {
                return Err(ServiceError::Other(format!(
                    "附件最多 {AI_ATT_MAX_COUNT} 个"
                )));
            }
            let total: usize = attachments.iter().map(|a| a.content.len()).sum();
            if total > AI_ATT_MAX_TOTAL {
                return Err(ServiceError::Other("附件总大小超过 512 KB 上限".into()));
            }
            if let Some(a) = attachments
                .iter()
                .find(|a| a.content.len() > AI_ATT_MAX_SINGLE)
            {
                return Err(ServiceError::Other(format!(
                    "附件「{}」超过 512 KB 上限",
                    a.name
                )));
            }
        }
        let conv_id = conv_id.to_string();
        let mut user_msg = Message {
            id: new_id(),
            conversation_id: conv_id.clone(),
            sender: Sender::Me,
            kind: MessageKind::Text,
            body: text.to_string(),
            file_id: None,
            reply_to: None,
            status: MessageStatus::Sent,
            created_at: now_ms(),
            seq: 0,
        };
        user_msg.seq = self.storage.insert_message(&user_msg)?;
        // AI 文本附件落盘 + 登记（v1.0.1）：内容副本存数据目录
        // ai-att/<消息 id>/ 下，重启后文件片与「点开看内容」靠它；
        // 消息正文只留用户输入的文字，内容在组装上下文时才拼入。
        if !attachments.is_empty() {
            let dir = self
                .default_download_dir
                .parent()
                .map(|p| p.join("ai-att").join(&user_msg.id))
                .unwrap_or_else(|| PathBuf::from("ai-att").join(&user_msg.id));
            std::fs::create_dir_all(&dir)?;
            for (i, a) in attachments.iter().enumerate() {
                let base = a
                    .name
                    .replace(['/', '\\'], "_")
                    .trim()
                    .trim_start_matches('.')
                    .to_string();
                let base = if base.is_empty() {
                    format!("附件{}", i + 1)
                } else {
                    base
                };
                let path = dir.join(format!("{}-{}", i + 1, base));
                std::fs::write(&path, &a.content)?;
                self.storage.insert_ai_attachment(
                    &user_msg.id,
                    &a.name,
                    a.content.len() as i64,
                    &path.to_string_lossy(),
                )?;
            }
            log_line(
                "ai",
                &format!(
                    "essential: AI 文本附件已登记（消息 {}，{} 个）",
                    user_msg.id,
                    attachments.len()
                ),
            );
        }
        self.emit(Event::MessageNew(user_msg));

        // ㉓ 组装上下文：token 预算（24K）+ 老内容摘要，不再固定最近 20 条
        let msgs = self.assemble_ai_context(&conv_id).await?;

        let opts = AiCallOptions {
            thinking,
            ..Default::default()
        };
        let full = self.chat_anywhere(&conv_id, &msgs, &opts, cancel).await?;

        let mut ai_msg = Message {
            id: new_id(),
            conversation_id: conv_id.clone(),
            sender: Sender::Ai,
            kind: MessageKind::Text,
            body: full,
            file_id: None,
            reply_to: None,
            status: MessageStatus::Received,
            created_at: now_ms(),
            seq: 0,
        };
        ai_msg.seq = self.storage.insert_message(&ai_msg)?;
        self.emit(Event::AiDone {
            conversation_id: conv_id,
            message: ai_msg.clone(),
        });
        Ok(ai_msg)
    }

    /// 重新生成最后一条 AI 回复：删掉旧回复，用同一上下文再生成一条。
    /// 动作记 essential 日志（⑭）：用户点了之后是真发出了请求还是卡在半路，
    /// 凭日志可查，不靠猜。
    pub async fn ai_regenerate(
        self: &Arc<Self>,
        thinking: Option<bool>,
        conversation_id: Option<String>,
        cancel: Option<CancelToken>,
    ) -> Result<Message, ServiceError> {
        log::log_line("ai", "重新生成（AI 页）：已发出新请求");
        // ㉕ 跟随 AI 页当前打开的会话重新生成，不传则落 ai-default
        let conv_id = self.resolve_ai_conversation(conversation_id)?;
        let history = self.storage.list_messages(&conv_id, None, 50)?;
        // 找到并删除最后一条 AI 回复
        if let Some(last_ai) = history.iter().rev().find(|m| m.sender == Sender::Ai) {
            self.storage.delete_message(&last_ai.id)?;
        }
        let history = self.storage.list_messages(&conv_id, None, 20)?;
        if !history.iter().any(|m| m.sender == Sender::Me) {
            return Err(ServiceError::Other("还没有提问过，无法重新生成".into()));
        }
        // ㉓ 重新生成同口径：token 预算组装 + 老内容摘要
        let msgs = self.assemble_ai_context(&conv_id).await?;
        let opts = AiCallOptions {
            thinking,
            ..Default::default()
        };
        let full = self.chat_anywhere(&conv_id, &msgs, &opts, cancel).await?;
        let mut ai_msg = Message {
            id: new_id(),
            conversation_id: conv_id.clone(),
            sender: Sender::Ai,
            kind: MessageKind::Text,
            body: full,
            file_id: None,
            reply_to: None,
            status: MessageStatus::Received,
            created_at: now_ms(),
            seq: 0,
        };
        ai_msg.seq = self.storage.insert_message(&ai_msg)?;
        self.emit(Event::AiDone {
            conversation_id: conv_id,
            message: ai_msg.clone(),
        });
        Ok(ai_msg)
    }

    /// AI 调用核心：本机配置优先（按配置的流式开关走流式/整段），
    /// 否则经已连接设备代理转发；两条路的增量都交给 on_delta（可为空）。
    /// 默认 AI 来源（用户 2026-11-18 要求：默认 AI 可选本机配置或连接设备的 AI）。
    /// 设置键 ai_default_source = local / peer；未设置 = Auto（本机优先、否则经对端转发）。
    fn default_ai_source(&self) -> AiSource {
        match self
            .storage
            .get_setting("ai_default_source")
            .ok()
            .flatten()
            .as_deref()
        {
            Some("local") => AiSource::Local,
            Some("peer") => AiSource::Peer,
            _ => AiSource::Auto,
        }
    }

    /// 按指定来源提问：Local 只走本机配置、Peer 只走对端转发、Auto 本机优先否则转发。
    /// opts 是请求级选项（思考开关/网关透传参数），随请求走、端到端不落配置。
    /// 路由决定与失败都记 essential 日志（v2.6.1 补可见性：此前 AI 请求在
    /// 普通模式日志里零记录，TRAE 422 一类问题无据可查）。日志只记模型名
    /// 与错误原文（错误文案本身不含密钥），绝不记密钥与提示词全文。
    async fn chat_core_src(
        &self,
        msgs: &[ChatMessage],
        on_delta: Option<&mut (dyn FnMut(&str) + Send)>,
        source: AiSource,
        opts: &AiCallOptions,
        cancel: Option<CancelToken>,
    ) -> Result<AiOutcome, ServiceError> {
        let cfg = self.ai_cfg.lock().await.clone();
        if source != AiSource::Peer {
            if let Some(cfg) = cfg.filter(|c| c.is_ready()) {
                log::log_line(
                    "ai",
                    &format!(
                        "AI 请求路由：本机接口（模型 {}，{} 条消息）",
                        cfg.model,
                        msgs.len()
                    ),
                );
                let client = AiClient::new(cfg.clone());
                let applied_of = |applied: bool| opts.thinking.map(|_| applied);
                if cfg.stream {
                    let mut cb = on_delta;
                    let (full, applied, usage, reasoning) = client
                        .chat_stream_opts(msgs, opts, cancel.as_ref(), |d| {
                            if let Some(f) = cb.as_deref_mut() {
                                f(d);
                            }
                        })
                        .await
                        .map_err(|e| {
                            // 用户主动停止不记成失败（FF07-4）
                            if matches!(e, bluelink_ai::AiError::Cancelled) {
                                log::log_line("ai", "AI 请求已取消（本机接口）");
                            } else {
                                log::log_line("ai", &format!("AI 请求失败（本机接口）：{e}"));
                            }
                            e
                        })?;
                    return Ok(AiOutcome {
                        text: full,
                        thinking_applied: applied_of(applied),
                        tool_calls: None,
                        finish_reason: None,
                        usage,
                        // 思考正文随结果带回（QA 282，A2 数据通路）；
                        // AI 页界面呈现保持现状、不展示思考
                        reasoning,
                        id: None,
                        model: None,
                        system_fingerprint: None,
                    });
                }
                let (full, applied, usage, reasoning) = client
                    .chat_once_opts(msgs, opts, cancel.as_ref())
                    .await
                    .map_err(|e| {
                        // 用户主动停止不记成失败（FF07-4）
                        if matches!(e, bluelink_ai::AiError::Cancelled) {
                            log::log_line("ai", "AI 请求已取消（本机接口）");
                        } else {
                            log::log_line("ai", &format!("AI 请求失败（本机接口）：{e}"));
                        }
                        e
                    })?;
                if let Some(f) = on_delta {
                    f(&full);
                }
                return Ok(AiOutcome {
                    text: full,
                    thinking_applied: applied_of(applied),
                    tool_calls: None,
                    finish_reason: None,
                    usage,
                    reasoning,
                    id: None,
                    model: None,
                    system_fingerprint: None,
                });
            }
            if source == AiSource::Local {
                return Err(bluelink_ai::AiError::NotConfigured.into());
            }
        }
        if source != AiSource::Local {
            if self.is_connected().await {
                log::log_line(
                    "ai",
                    &format!("AI 请求路由：经对方设备转发（{} 条消息）", msgs.len()),
                );
                return self
                    .proxy_to_peer(msgs, on_delta, opts, cancel)
                    .await
                    .map_err(|e| {
                        // 用户主动停止不记成失败（FF07-4）
                        if matches!(e, ServiceError::Ai(bluelink_ai::AiError::Cancelled)) {
                            log::log_line("ai", "AI 请求已取消（对端转发）");
                        } else {
                            log::log_line("ai", &format!("AI 请求失败（对端转发）：{e}"));
                        }
                        e
                    });
            }
            if source == AiSource::Peer {
                return Err(ServiceError::NotConnected);
            }
        }
        Err(bluelink_ai::AiError::NotConfigured.into())
    }

    /// AI 页的一轮调用：增量同步转成 AiChunk 事件推给前端。
    /// 思考开关带了却没生效时经 AiThinkingNote 事件让前端如实提示。
    async fn chat_anywhere(
        self: &Arc<Self>,
        conv_id: &str,
        msgs: &[ChatMessage],
        opts: &AiCallOptions,
        cancel: Option<CancelToken>,
    ) -> Result<String, ServiceError> {
        let node = self.clone();
        let cid = conv_id.to_string();
        let mut cb = move |d: &str| {
            node.emit(Event::AiChunk {
                conversation_id: cid.clone(),
                delta: d.to_string(),
            });
        };
        // AI 页提问遵循「默认 AI」设置（本机 / 对方设备 / 自动）
        let source = self.default_ai_source();
        let outcome = self
            .chat_core_src(msgs, Some(&mut cb), source, opts, cancel)
            .await?;
        if outcome.thinking_applied == Some(false) {
            self.emit(Event::AiThinkingNote);
        }
        Ok(outcome.text)
    }

    /// 本地 API 网关入口：供本机其他软件经 OpenAI 兼容接口调用（见应用层本地 API 服务）。
    /// 路由与 AI 页一致：本机配置优先，否则经已连接设备转发；请求里带的模型名仅作参考，
    /// 实际模型以真正调用上游一侧的配置为准（/v1/models 如实返回该模型名）。
    /// opts 透传调用方软件给的 temperature/max_tokens/top_p（见 local_api 解析）。
    pub async fn gateway_chat(
        &self,
        msgs: &[RichMessage],
        opts: &AiCallOptions,
        on_delta: &mut (dyn FnMut(&str) + Send),
        cancel: Option<CancelToken>,
    ) -> Result<AiOutcome, ServiceError> {
        // 正文增量口径保留（QA 282 前既有调用方）：内部走事件版，
        // 只把正文增量转交 on_delta
        let mut sink = |ev: AiStreamEvent| {
            if let AiStreamEvent::Text(t) = ev {
                on_delta(&t);
            }
        };
        self.gateway_chat_events(msgs, opts, &mut sink, cancel)
            .await
    }

    /// 网关事件版入口（QA 282）：正文/思考/工具分片/响应元信息以
    /// AiStreamEvent 随到随发，本地 API 出口据此逐片写出（思考正文
    /// 与工具分片不再等收尾整段补发）。
    pub async fn gateway_chat_events(
        &self,
        msgs: &[RichMessage],
        opts: &AiCallOptions,
        on_event: &mut (dyn FnMut(AiStreamEvent) + Send),
        cancel: Option<CancelToken>,
    ) -> Result<AiOutcome, ServiceError> {
        log::log_line("api", &format!("本地 API 网关请求：{} 条消息", msgs.len()));
        let outcome = self
            .gateway_core(msgs, on_event, opts, cancel)
            .await
            .map_err(|e| {
                // 用户主动停止不记成失败（FF07-4 同口径）
                if matches!(e, ServiceError::Ai(bluelink_ai::AiError::Cancelled)) {
                    log::log_line("api", "本地 API 网关请求已取消");
                } else {
                    log::log_line("api", &format!("本地 API 网关请求失败：{e}"));
                }
                e
            })?;
        Ok(outcome)
    }

    /// 网关富消息路由（v2.6.2，#13）：与 chat_core_src 的 Auto 路由同构
    /// （本机配置优先、否则经对端转发），但全程保留消息完整形态
    /// （tool_calls / tool_call_id / content 原样），并在真正调用上游
    /// 的一侧经 normalize_messages 规范化——压平链路曾把 TRAE 的
    /// 工具调用历史变成上游硬拒的形态，长历史必 422 即源于此。
    async fn gateway_core(
        &self,
        msgs: &[RichMessage],
        on_event: &mut (dyn FnMut(AiStreamEvent) + Send),
        opts: &AiCallOptions,
        cancel: Option<CancelToken>,
    ) -> Result<AiOutcome, ServiceError> {
        let cfg = self.ai_cfg.lock().await.clone();
        if let Some(cfg) = cfg.filter(|c| c.is_ready()) {
            log::log_line(
                "ai",
                &format!(
                    "AI 网关请求路由：本机接口（模型 {}，{} 条消息）",
                    cfg.model,
                    msgs.len()
                ),
            );
            let client = AiClient::new(cfg.clone());
            let applied_of = |applied: bool| opts.thinking.map(|_| applied);
            if cfg.stream {
                let out = client
                    .chat_rich_stream_events(msgs, opts, cancel.as_ref(), |ev| {
                        on_event(match ev {
                            bluelink_ai::RichStreamEvent::Text(t) => AiStreamEvent::Text(t),
                            bluelink_ai::RichStreamEvent::Reasoning(r) => {
                                AiStreamEvent::Reasoning(r)
                            }
                            bluelink_ai::RichStreamEvent::ToolCallFragment(f) => {
                                AiStreamEvent::ToolCallFragment(f)
                            }
                            bluelink_ai::RichStreamEvent::Meta {
                                id,
                                model,
                                system_fingerprint,
                            } => AiStreamEvent::Meta {
                                id,
                                model,
                                system_fingerprint,
                            },
                        });
                    })
                    .await
                    .map_err(|e| {
                        // 用户主动停止不记成失败（FF07-4 同口径）
                        if matches!(e, bluelink_ai::AiError::Cancelled) {
                            log::log_line("ai", "AI 网关请求已取消（本机接口）");
                        } else {
                            log::log_line("ai", &format!("AI 网关请求失败（本机接口）：{e}"));
                        }
                        e
                    })?;
                return Ok(AiOutcome {
                    text: out.text,
                    thinking_applied: applied_of(out.thinking_applied),
                    tool_calls: out.tool_calls,
                    finish_reason: out.finish_reason,
                    usage: out.usage,
                    reasoning: out.reasoning,
                    id: out.id,
                    model: out.model,
                    system_fingerprint: out.system_fingerprint,
                });
            }
            let out = client
                .chat_rich_once_opts(msgs, opts, cancel.as_ref())
                .await
                .map_err(|e| {
                    // 用户主动停止不记成失败（FF07-4 同口径）
                    if matches!(e, bluelink_ai::AiError::Cancelled) {
                        log::log_line("ai", "AI 网关请求已取消（本机接口）");
                    } else {
                        log::log_line("ai", &format!("AI 网关请求失败（本机接口）：{e}"));
                    }
                    e
                })?;
            // 非流式配置：由完整结果合成事件序列（思考→正文→逐个
            // 工具分片），出口侧与流式同形态拼装（QA 282）
            if out.id.is_some() || out.model.is_some() || out.system_fingerprint.is_some() {
                on_event(AiStreamEvent::Meta {
                    id: out.id.clone(),
                    model: out.model.clone(),
                    system_fingerprint: out.system_fingerprint.clone(),
                });
            }
            if !out.reasoning.is_empty() {
                on_event(AiStreamEvent::Reasoning(out.reasoning.clone()));
            }
            if !out.text.is_empty() {
                on_event(AiStreamEvent::Text(out.text.clone()));
            }
            if let Some(calls) = out.tool_calls.as_ref().and_then(|c| c.as_array()) {
                for (i, call) in calls.iter().enumerate() {
                    let mut frag = call.clone();
                    // 元素不是对象就不是合法工具调用（无处安放
                    // index、出口也拼不起来）：跳过不发（评审
                    // QA 282）
                    let Some(obj) = frag.as_object_mut() else {
                        continue;
                    };
                    if obj.get("index").is_none() {
                        obj.insert("index".to_string(), serde_json::Value::from(i as u64));
                    }
                    on_event(AiStreamEvent::ToolCallFragment(frag));
                }
            }
            return Ok(AiOutcome {
                text: out.text,
                thinking_applied: applied_of(out.thinking_applied),
                tool_calls: out.tool_calls,
                finish_reason: out.finish_reason,
                usage: out.usage,
                reasoning: out.reasoning,
                id: out.id,
                model: out.model,
                system_fingerprint: out.system_fingerprint,
            });
        }
        if self.is_connected().await {
            log::log_line(
                "ai",
                &format!("AI 网关请求路由：经对方设备转发（{} 条消息）", msgs.len()),
            );
            return self
                .proxy_to_peer_rich_events(msgs, on_event, opts, cancel)
                .await
                .map_err(|e| {
                    // 用户主动停止不记成失败（FF07-4 同口径）
                    if matches!(e, ServiceError::Ai(bluelink_ai::AiError::Cancelled)) {
                        log::log_line("ai", "AI 网关请求已取消（对端转发）");
                    } else {
                        log::log_line("ai", &format!("AI 网关请求失败（对端转发）：{e}"));
                    }
                    e
                });
        }
        Err(bluelink_ai::AiError::NotConfigured.into())
    }

    /// 转发等待循环（proxy_to_peer 与 proxy_to_peer_rich 共用，QA 277）：
    /// 增量回调、Done 收尾之外有三条退出保险——调用方取消（摘等待者
    /// 并发 AiProxyCancel 请宿主停生成）、总超时兜底（超时出口同样
    /// 发取消帧，FF08-4）、通道被断开结算关闭（没等到 Done 就断开
    /// = 明确报错，绝不把半截正文当成功，更不许无限期挂死）。任一
    /// 出口都摘除等待者，本 future 被外部 abort/drop 时由 RAII
    /// 守卫兜底摘除（FF08-3）。
    /// QA 282：返回完整 AiOutcome（思考全文与响应元信息在内）；
    /// on_event 给定时，思考/元信息随到随发，工具调用在 Done 时
    /// 逐个补发为分片事件（蓝牙上不逐片拆，见 AiStreamEvent 注）；
    /// 宿主带回上游错误原样（error_status 在场）时重建 UpstreamRaw，
    /// 让本地 API 出口能把状态码与错误体原样回给调用方（A3）。
    #[allow(clippy::too_many_arguments)]
    async fn wait_proxy_reply(
        &self,
        session: &Arc<PeerSession>,
        request_id: &str,
        rx: &mut tokio::sync::mpsc::Receiver<ProxyRecv>,
        mut on_delta: Option<&mut (dyn FnMut(&str) + Send)>,
        mut on_event: Option<&mut (dyn FnMut(AiStreamEvent) + Send)>,
        cancel: Option<CancelToken>,
        wait_timeout: std::time::Duration,
    ) -> Result<AiOutcome, ServiceError> {
        let mut outcome = AiOutcome {
            text: String::new(),
            thinking_applied: None,
            tool_calls: None,
            finish_reason: None,
            usage: None,
            reasoning: String::new(),
            id: None,
            model: None,
            system_fingerprint: None,
        };
        let cancel_wait = async {
            match &cancel {
                Some(t) => t.cancelled().await,
                None => std::future::pending::<()>().await,
            }
        };
        tokio::pin!(cancel_wait);
        let deadline = tokio::time::sleep(wait_timeout);
        tokio::pin!(deadline);
        // RAII 兜底（FF08-3）：本 future 被 abort/drop 时下方尾部
        // 摘除跑不到，守卫负责摘等待者；正常路径仍走尾部摘除。
        let _waiter_guard = ProxyWaiterGuard {
            waiters: self.proxy_waiters.clone(),
            request_id: request_id.to_string(),
        };
        // 取消与总超时两个出口都要通知宿主停生成（FF08-4）。
        let mut notify_cancel = false;
        let result: Result<(), ServiceError> = loop {
            let item = tokio::select! {
                biased;
                _ = &mut cancel_wait => {
                    notify_cancel = true;
                    break Err(bluelink_ai::AiError::Cancelled.into());
                }
                item = rx.recv() => match item {
                    Some(i) => i,
                    None => break Err(ServiceError::Other(
                        "连接已断开，AI 回复未完成".into(),
                    )),
                },
                // deadline 放最后（FF08-5）：与 Done 同一轮询周期
                // 就绪时，让已完整到达的回复胜出，不误报超时。
                _ = &mut deadline => {
                    notify_cancel = true;
                    break Err(ServiceError::Other("等待对方 AI 回复超时".into()));
                }
            };
            match item {
                ProxyRecv::Delta(delta) => {
                    if let Some(f) = on_delta.as_deref_mut() {
                        f(&delta);
                    }
                    if let Some(f) = on_event.as_deref_mut() {
                        f(AiStreamEvent::Text(delta.clone()));
                    }
                    outcome.text.push_str(&delta);
                }
                ProxyRecv::Reasoning(r) => {
                    if let Some(f) = on_event.as_deref_mut() {
                        f(AiStreamEvent::Reasoning(r.clone()));
                    }
                    outcome.reasoning.push_str(&r);
                }
                ProxyRecv::Meta {
                    id,
                    model,
                    system_fingerprint,
                } => {
                    if id.is_some() {
                        outcome.id = id.clone();
                    }
                    if model.is_some() {
                        outcome.model = model.clone();
                    }
                    if system_fingerprint.is_some() {
                        outcome.system_fingerprint = system_fingerprint.clone();
                    }
                    if let Some(f) = on_event.as_deref_mut() {
                        f(AiStreamEvent::Meta {
                            id,
                            model,
                            system_fingerprint,
                        });
                    }
                }
                ProxyRecv::Done {
                    error,
                    thinking_applied: applied,
                    tool_calls: tc,
                    finish_reason: fr,
                    usage: u,
                    error_status,
                    error_body,
                    error_retry_after,
                    response_id,
                    model,
                    system_fingerprint,
                } => {
                    outcome.thinking_applied = applied;
                    outcome.tool_calls = tc;
                    outcome.finish_reason = fr;
                    outcome.usage = u;
                    if response_id.is_some() {
                        outcome.id = response_id;
                    }
                    if model.is_some() {
                        outcome.model = model;
                    }
                    if system_fingerprint.is_some() {
                        outcome.system_fingerprint = system_fingerprint;
                    }
                    // 工具调用补发为分片事件（QA 282）：逐个带 index，
                    // 出口侧与直连路径同形态拼装
                    if let (Some(f), Some(calls)) = (
                        on_event.as_deref_mut(),
                        outcome.tool_calls.as_ref().and_then(|c| c.as_array()),
                    ) {
                        for (i, call) in calls.iter().enumerate() {
                            let mut frag = call.clone();
                            if frag.get("index").is_none() {
                                if let Some(obj) = frag.as_object_mut() {
                                    obj.insert(
                                        "index".to_string(),
                                        serde_json::Value::from(i as u64),
                                    );
                                }
                            }
                            f(AiStreamEvent::ToolCallFragment(frag));
                        }
                    }
                    if let Some(status) = error_status {
                        // 上游错误原样重建（A3）：正文缺失时用宿主的
                        // 文案垫底，仍按上游错误形态回出口
                        break Err(bluelink_ai::AiError::UpstreamRaw {
                            status,
                            body: error_body.or(error).unwrap_or_default(),
                            retry_after: error_retry_after,
                        }
                        .into());
                    }
                    if let Some(e) = error {
                        break Err(ServiceError::Other(e));
                    }
                    break Ok(());
                }
            }
        };
        self.proxy_waiters.lock().await.remove(request_id);
        if notify_cancel {
            // 尽力通知宿主停生成：旧版宿主不识此帧、按坏帧丢弃，
            // 生成跑完但无害；新版宿主据此立刻中止上游（QA 277）。
            // 发送套超时（FF08-2）：写通道被大传输占满时裸 send
            // 能无限阻塞，发不出去就放弃通知，绝不陪等收尾。
            let _ = tokio::time::timeout(
                AI_PROXY_CANCEL_SEND_TIMEOUT,
                session.conn.send(&Frame::Control(Control::AiProxyCancel {
                    request_id: request_id.to_string(),
                })),
            )
            .await;
        }
        result.map(|_| outcome)
    }

    /// 富消息版对端转发：消息经 serde 原样过线（字段一个不少），
    /// 接收与等待逻辑与 proxy_to_peer 相同。
    async fn proxy_to_peer_rich_events(
        &self,
        msgs: &[RichMessage],
        on_event: &mut (dyn FnMut(AiStreamEvent) + Send),
        opts: &AiCallOptions,
        cancel: Option<CancelToken>,
    ) -> Result<AiOutcome, ServiceError> {
        let session = self.session().await?;
        let request_id = new_id();
        let (tx, mut rx) = tokio::sync::mpsc::channel::<ProxyRecv>(64);
        self.proxy_waiters
            .lock()
            .await
            .insert(request_id.clone(), tx);
        let payload: Vec<serde_json::Value> = msgs
            .iter()
            .map(|m| serde_json::to_value(m).unwrap_or(serde_json::Value::Null))
            .collect();
        // 发送失败必须先摘掉 waiter 再返回（评审修正）：旧版 `?` 直接
        // 冒泡，proxy_waiters 里永久残留一条死等者，失败一次漏一条。
        if let Err(e) = session
            .conn
            .send(&Frame::Control(Control::AiProxyRequest {
                request_id: request_id.clone(),
                messages: payload,
                model: None,
                thinking: opts.thinking,
                temperature: opts.temperature,
                max_tokens: opts.max_tokens,
                top_p: opts.top_p,
                // 工具声明随帧带给对端（QA 276）；旧版对端忽略该字段、
                // 按纯文本回复，本侧据 Done 里有无 tool_calls 如实退化
                tools: opts.tools.clone(),
                tool_choice: opts.tool_choice.clone(),
                // 调用方参数底稿随帧（QA 282，A1）：新版宿主据此组装
                // 上游请求体，长尾参数经转发不丢；旧版宿主忽略
                params: opts.passthrough.clone(),
            }))
            .await
        {
            self.proxy_waiters.lock().await.remove(&request_id);
            return Err(e.into());
        }
        let outcome = self
            .wait_proxy_reply(
                &session,
                &request_id,
                &mut rx,
                None,
                Some(on_event),
                cancel,
                AI_PROXY_WAIT_TIMEOUT,
            )
            .await?;
        // 纯工具调用回复正文可为空：正文、工具调用与思考都空才算
        // 对方没给出东西（只有思考也是有效输出，评审 QA 282）
        if outcome.text.is_empty() && outcome.tool_calls.is_none() && outcome.reasoning.is_empty() {
            return Err(ServiceError::Other("对方未能提供 AI 代理".into()));
        }
        Ok(outcome)
    }

    /// 本机当前生效的 AI 模型名（本地接口 /v1/models 用）：本机配置优先，
    /// 未配置时返回网关占位名（经对端转发时实际模型在对端）。
    pub async fn gateway_model(&self) -> String {
        let cfg = self.ai_cfg.lock().await.clone();
        match cfg.filter(|c| c.is_ready()) {
            Some(c) => c.model,
            None => "bluelink-proxy".to_string(),
        }
    }

    /// 经对端代理提问：响应帧由 handle_ai_proxy_frame 转入等待通道，增量同步回调。
    /// opts（思考开关/网关参数）随 AiProxyRequest 一起带给对端、对端原样用。
    async fn proxy_to_peer(
        &self,
        msgs: &[ChatMessage],
        on_delta: Option<&mut (dyn FnMut(&str) + Send)>,
        opts: &AiCallOptions,
        cancel: Option<CancelToken>,
    ) -> Result<AiOutcome, ServiceError> {
        let session = self.session().await?;
        let request_id = new_id();
        let (tx, mut rx) = tokio::sync::mpsc::channel::<ProxyRecv>(64);
        self.proxy_waiters
            .lock()
            .await
            .insert(request_id.clone(), tx);
        let payload: Vec<serde_json::Value> = msgs
            .iter()
            .map(|m| serde_json::json!({"role": m.role, "content": m.content}))
            .collect();
        // 发送失败必须先摘掉 waiter 再返回（评审修正）：旧版 `?` 直接
        // 冒泡，proxy_waiters 里永久残留一条死等者，失败一次漏一条。
        if let Err(e) = session
            .conn
            .send(&Frame::Control(Control::AiProxyRequest {
                request_id: request_id.clone(),
                messages: payload,
                model: None,
                thinking: opts.thinking,
                temperature: opts.temperature,
                max_tokens: opts.max_tokens,
                top_p: opts.top_p,
                // 纯文本路径不发起工具调用（QA 276）：恒不带
                tools: None,
                tool_choice: None,
                // 纯文本路径无调用方底稿（QA 282）：恒不带
                params: None,
            }))
            .await
        {
            self.proxy_waiters.lock().await.remove(&request_id);
            return Err(e.into());
        }
        let outcome = self
            .wait_proxy_reply(
                &session,
                &request_id,
                &mut rx,
                on_delta,
                None,
                cancel,
                AI_PROXY_WAIT_TIMEOUT,
            )
            .await?;
        if outcome.text.is_empty() && outcome.reasoning.is_empty() {
            return Err(ServiceError::Other("对方未能提供 AI 代理".into()));
        }
        Ok(AiOutcome {
            tool_calls: None,
            finish_reason: None,
            ..outcome
        })
    }

    async fn handle_ai_proxy_frame(&self, c: Control) {
        match c {
            Control::AiProxyChunk {
                request_id,
                delta,
                reasoning,
                response_id,
                model,
                system_fingerprint,
            } => {
                let has_meta =
                    response_id.is_some() || model.is_some() || system_fingerprint.is_some();
                // 全空分片不入等待通道（转发端已滤空片，这里再防一手
                // 混版对端）；QA 282 起带思考或元信息的分片即使正文
                // 为空也必须入通道，不许按旧口径整片丢弃。
                if delta.is_empty() && reasoning.is_none() && !has_meta {
                    return;
                }
                if let Some(tx) = self.proxy_waiters.lock().await.get(&request_id) {
                    if has_meta {
                        let _ = tx
                            .send(ProxyRecv::Meta {
                                id: response_id,
                                model,
                                system_fingerprint,
                            })
                            .await;
                    }
                    if let Some(r) = reasoning {
                        let _ = tx.send(ProxyRecv::Reasoning(r)).await;
                    }
                    if !delta.is_empty() {
                        let _ = tx.send(ProxyRecv::Delta(delta)).await;
                    }
                }
            }
            Control::AiProxyDone {
                request_id,
                error,
                thinking_applied,
                tool_calls,
                finish_reason,
                usage,
                error_status,
                error_body,
                error_retry_after,
                response_id,
                model,
                system_fingerprint,
            } => {
                if let Some(tx) = self.proxy_waiters.lock().await.get(&request_id) {
                    let _ = tx
                        .send(ProxyRecv::Done {
                            error,
                            thinking_applied,
                            tool_calls,
                            finish_reason,
                            // 帧里是 JSON 对象，在此解析成结构化用量；
                            // 形态不对（旧版/异常宿主）按没给处理，不编数
                            usage: usage.as_ref().and_then(bluelink_ai::AiUsage::parse),
                            error_status,
                            error_body,
                            error_retry_after,
                            response_id,
                            model,
                            system_fingerprint,
                        })
                        .await;
                }
            }
            _ => {}
        }
    }

    /// 今日转发统计的存储键：按 UTC+8 日期分桶（本应用以国内时区为准）。
    fn proxy_day_key() -> String {
        let days = (now_ms() + 8 * 3600 * 1000) / 86_400_000;
        format!("proxy_day_{days}")
    }

    /// 今日已转发统计（次数, 约 tokens；tokens 按字符数粗估，中文约 1 字 1 token）。
    pub fn proxy_today_stats(&self) -> (u64, u64) {
        let raw = self
            .storage
            .get_setting(&Self::proxy_day_key())
            .ok()
            .flatten()
            .unwrap_or_default();
        let mut it = raw.split(',');
        let n = it.next().and_then(|s| s.parse().ok()).unwrap_or(0);
        let c = it.next().and_then(|s| s.parse().ok()).unwrap_or(0);
        (n, c)
    }

    fn add_proxy_stats(&self, chars: u64) {
        let (n, c) = self.proxy_today_stats();
        let _ = self
            .storage
            .set_setting(&Self::proxy_day_key(), &format!("{},{}", n + 1, c + chars));
    }

    /// 宿主侧：替无网对端调用本机 AI 并流式回传。
    /// 前置门槛：本机用户须在设置里开启「AI 转发」许可（默认关）——花的是本机密钥额度；
    /// 未开启时明确回绝，让对方界面能如实提示。
    /// opts 是请求方随帧带来的请求级选项（思考开关/网关参数），原样用于组装
    /// 上游请求；全程记 essential 日志（v2.6.1 补可见性：到达/路由/上游结果，
    /// 只记条数与状态，绝不记密钥与内容全文）。
    async fn serve_ai_proxy(
        &self,
        session: Arc<PeerSession>,
        request_id: String,
        messages: Vec<serde_json::Value>,
        opts: &AiCallOptions,
        cancel: CancelToken,
    ) -> Result<(), ServiceError> {
        log::log_line(
            "ai",
            &format!(
                "收到 AI 转发请求：{} 条消息（对方 {}）",
                messages.len(),
                session.peer.name
            ),
        );
        let allowed = self
            .storage
            .get_setting("ai_proxy_allow")
            .map(|v| v.as_deref() == Some("1"))
            .unwrap_or(false);
        if !allowed {
            log::log_line("ai", "AI 转发请求被拒：本机未开启 AI 转发许可");
            session
                .conn
                .send(&Frame::Control(Control::AiProxyDone {
                    request_id,
                    error: Some(
                        "对方未开启 AI 转发许可：请让对方在设置的「AI 转发」里打开允许开关".into(),
                    ),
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
                }))
                .await?;
            return Ok(());
        }
        let cfg = self.ai_cfg.lock().await.clone();
        let Some(cfg) = cfg.filter(|c| c.is_ready()) else {
            log::log_line("ai", "AI 转发请求被拒：本机未配置 AI");
            session
                .conn
                .send(&Frame::Control(Control::AiProxyDone {
                    request_id,
                    error: Some("对方未配置 AI".into()),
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
                }))
                .await?;
            return Ok(());
        };
        // 富消息解析（v2.6.2，#13）：tool_calls/tool_call_id/content
        // 原样保留，规范化在 AiClient 组装请求体时统一做；解析不出的
        // 退回 role+文本的宽容形态，绝不因一条坏消息拒整段请求。
        let msgs: Vec<RichMessage> = messages
            .iter()
            .map(|v| {
                serde_json::from_value::<RichMessage>(v.clone()).unwrap_or_else(|_| {
                    RichMessage::text(
                        v.get("role").and_then(|r| r.as_str()).unwrap_or("user"),
                        &bluelink_ai::rich_content_text(v.get("content")),
                    )
                })
            })
            .collect();
        let prompt_chars: u64 = msgs
            .iter()
            .map(|m| {
                bluelink_ai::rich_content_text(m.content.as_ref())
                    .chars()
                    .count() as u64
            })
            .sum();
        let client = AiClient::new(cfg.clone());
        // 事件先入通道、由转发任务顺序发出，保证分片先于 Done 到达
        // （不能逐段 spawn，会乱序）。QA 282：通道承载事件版——
        // 正文/思考增量各成一帧，响应元信息附在首个出站分片上。
        enum HostFwd {
            Text(String),
            Reasoning(String),
            Meta {
                id: Option<String>,
                model: Option<String>,
                system_fingerprint: Option<String>,
            },
        }
        // 无界通道（评审 QA 282）：事件回调是同步的、转发任务受
        // 蓝牙发送速度限制，有界通道满时 try_send 会静默丢增量；
        // 无界的内存占用与响应全文同量级（客户端本就全量累积）
        let (tx, mut rx) = tokio::sync::mpsc::unbounded_channel::<HostFwd>();
        let conn_fwd = session.conn.clone();
        let rid_fwd = request_id.clone();
        let forwarder = tokio::spawn(async move {
            // 元信息待附着：Meta 事件先到、先攒着，附在首个出站分片
            // 上（同一响应内恒定）；全程无分片时只随 Done 带回
            let mut pending_meta: Option<(Option<String>, Option<String>, Option<String>)> = None;
            while let Some(item) = rx.recv().await {
                let (delta, reasoning) = match item {
                    HostFwd::Meta {
                        id,
                        model,
                        system_fingerprint,
                    } => {
                        pending_meta = Some((id, model, system_fingerprint));
                        continue;
                    }
                    HostFwd::Text(t) => (t, None),
                    HostFwd::Reasoning(r) => {
                        // 空思考增量按无增量处理：Some("") 会绕过
                        // 下面的全空片判定、白占一帧并抢走待附着的
                        // 元信息（评审 QA 282）
                        (String::new(), if r.is_empty() { None } else { Some(r) })
                    }
                };
                // 全空分片不转发：上游流式首片常只有角色、内容为空，
                // 转发空片纯属浪费帧（请求侧对全空片亦整片丢弃）
                if delta.is_empty() && reasoning.is_none() {
                    continue;
                }
                let (mid, mmodel, mfp) = pending_meta.take().unwrap_or((None, None, None));
                let _ = conn_fwd
                    .send(&Frame::Control(Control::AiProxyChunk {
                        request_id: rid_fwd.clone(),
                        delta,
                        reasoning,
                        response_id: mid,
                        model: mmodel,
                        system_fingerprint: mfp,
                    }))
                    .await;
            }
        });
        let result = client
            .chat_rich_stream_events(&msgs, opts, Some(&cancel), |ev| {
                match ev {
                    bluelink_ai::RichStreamEvent::Text(t) => {
                        let _ = tx.send(HostFwd::Text(t));
                    }
                    bluelink_ai::RichStreamEvent::Reasoning(r) => {
                        let _ = tx.send(HostFwd::Reasoning(r));
                    }
                    bluelink_ai::RichStreamEvent::Meta {
                        id,
                        model,
                        system_fingerprint,
                    } => {
                        let _ = tx.send(HostFwd::Meta {
                            id,
                            model,
                            system_fingerprint,
                        });
                    }
                    // 工具调用不在蓝牙上逐片拆（QA 276 既有设计）：
                    // 整段随 Done 回传，请求侧在 Done 时逐个补发
                    bluelink_ai::RichStreamEvent::ToolCallFragment(_) => {}
                }
            })
            .await;
        drop(tx);
        let _ = forwarder.await;
        // Done 组装（QA 282）：成功带元信息权威值；上游错误带状态码
        // 与正文原样，请求方据此重建上游错误回本地 API 调用方（A3）
        let mut done = Control::AiProxyDone {
            request_id,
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
        match &result {
            Ok(out) => {
                self.add_proxy_stats(prompt_chars + out.text.chars().count() as u64);
                log::log_line(
                    "ai",
                    &format!(
                        "AI 转发完成：上游模型 {}，回答 {} 字",
                        cfg.model,
                        out.text.chars().count()
                    ),
                );
                if let Control::AiProxyDone {
                    thinking_applied,
                    tool_calls,
                    finish_reason,
                    usage,
                    response_id,
                    model,
                    system_fingerprint,
                    ..
                } = &mut done
                {
                    *thinking_applied = opts.thinking.map(|_| out.thinking_applied);
                    // 工具调用整段随 Done 回传（QA 276）；旧版请求方
                    // 忽略该字段、退化为纯文本，不假装成功
                    *tool_calls = out.tool_calls.clone();
                    *finish_reason = out.finish_reason.clone();
                    // 上游真实用量随 Done 回传（QA 280/282 底稿口径）；
                    // 上游没给则不带，请求方出口如实不回用量
                    *usage = out.usage.as_ref().map(|u| u.to_json());
                    *response_id = out.id.clone();
                    *model = out.model.clone();
                    *system_fingerprint = out.system_fingerprint.clone();
                }
            }
            Err(bluelink_ai::AiError::Cancelled) => {
                // 对方点了停止（AiProxyCancel 帧）或会话已断开：生成
                // 已中止、不计统计；Done 照常回（对方多半已不再等，
                // 帧层无等待者时自动丢弃，无害）。
                log::log_line("ai", "AI 转发已取消：对方停止了本次生成");
                if let Control::AiProxyDone { error, .. } = &mut done {
                    *error = Some("对方已取消本次生成".into());
                }
            }
            Err(bluelink_ai::AiError::UpstreamRaw {
                status,
                body,
                retry_after,
            }) => {
                // 上游错误原样随 Done 带回（A3）：error 文案保留给
                // 旧版请求方与日志，正文与状态码给新版请求方重建
                let brief: String = body.chars().take(120).collect();
                log::log_line("ai", &format!("AI 转发失败：上游 {status} {brief}"));
                if let Control::AiProxyDone {
                    error,
                    error_status,
                    error_body,
                    error_retry_after,
                    ..
                } = &mut done
                {
                    *error = Some(format!("对方 AI 上游返回错误（HTTP {status}）：{brief}"));
                    *error_status = Some(*status);
                    *error_body = Some(body.clone());
                    *error_retry_after = retry_after.clone();
                }
            }
            Err(e) => {
                // 上游错误原文截断后记日志（文案含状态码、不含密钥）
                let brief: String = e.to_string().chars().take(120).collect();
                log::log_line("ai", &format!("AI 转发失败：上游返回 {brief}"));
                if let Control::AiProxyDone { error, .. } = &mut done {
                    *error = Some(e.to_string());
                }
            }
        };
        session.conn.send(&Frame::Control(done)).await?;
        Ok(())
    }
}

#[cfg(test)]
mod compression_tests {
    use super::*;

    #[test]
    fn zstd分片压缩往返一致() {
        let data = "可压缩的文本内容，用于验证 zstd 往返。"
            .repeat(200)
            .into_bytes();
        let packed = try_compress(&data, "记录.txt").expect("文本应可压缩");
        assert!(packed.len() < data.len());
        let back = decompress(&packed, COMP_ZSTD).unwrap();
        assert_eq!(back, data);
    }

    #[test]
    fn 已知压缩格式跳过压缩() {
        let data = vec![7u8; 4096];
        assert!(try_compress(&data, "归档.zip").is_none());
        assert!(try_compress(&data, "照片.JPG").is_none());
        assert!(try_compress(&data, "文档.pdf").is_none());
    }

    #[test]
    fn 压完变大则直传() {
        // 随机数据压不动 → 返回 None 走直传
        let mut x: u32 = 0x12345678;
        let data: Vec<u8> = (0..2048)
            .map(|_| {
                x = x.wrapping_mul(1664525).wrapping_add(1013904223);
                (x >> 24) as u8
            })
            .collect();
        assert!(try_compress(&data, "随机.bin").is_none());
    }

    #[test]
    fn 旧版zlib标志干净失败并提示升级() {
        let err = decompress(b"whatever", COMP_ZLIB_LEGACY).unwrap_err();
        let msg = format!("{err}");
        assert!(
            msg.contains("旧版") && msg.contains("升级"),
            "提示原文：{msg}"
        );
    }

    #[test]
    fn 未知压缩标志干净失败() {
        let err = decompress(b"whatever", 9).unwrap_err();
        assert!(format!("{err}").contains("不认识的压缩算法"));
    }
}

#[cfg(test)]
mod announce_send_tests {
    use super::*;

    fn temp_node(name: &str) -> (Arc<Node>, PathBuf) {
        let base =
            std::env::temp_dir().join(format!("bl-announce-test-{}-{}", name, std::process::id()));
        let _ = std::fs::remove_dir_all(&base);
        let node = Node::new(&base, "测试机").expect("建节点");
        node.storage
            .create_conversation(&Conversation {
                id: "conv-t".to_string(),
                kind: ConversationKind::Peer,
                peer_device_id: Some("peer-dev".to_string()),
                title: "对端".to_string(),
                draft: String::new(),
                last_read_id: None,
                created_at: 0,
            })
            .unwrap();
        (node, base)
    }

    fn test_session() -> Arc<PeerSession> {
        let (conn, _peer_conn) = bluelink_transport::loopback_pair();
        Arc::new(PeerSession {
            conn: Arc::new(conn),
            peer: Device {
                device_id: "peer-dev".to_string(),
                name: "对端".to_string(),
                code: "000000".to_string(),
                last_seen: 0,
            },
            conversation_id: "conv-t".to_string(),
            last_inbound_ms: AtomicU64::new(0),
            peer_goodbye: AtomicBool::new(false),
            peer_app_version: String::new(),
            peer_relay_update: false,
            peer_relay_update_v2: false,
        })
    }

    /// QA 267 两段式顺序：宣布返回时消息已落库（Sending）、文件
    /// 记录已在且哈希为空（回写只发生在补全段，与后台算没算完
    /// 无关）；补全后哈希回写、传输 ID 按哈希+对端派生。
    #[tokio::test]
    async fn 宣布先落库上屏补全才回写哈希() {
        let (node, base) = temp_node("顺序");
        let file = base.join("安装包.exe");
        std::fs::write(&file, b"fake-installer-bytes").unwrap();
        let session = test_session();
        let ann = node
            .announce_file_send(&session, &file)
            .await
            .expect("宣布");
        let msg = node
            .storage
            .get_message(&ann.msg_id)
            .unwrap()
            .expect("消息已落库");
        assert_eq!(msg.status, MessageStatus::Sending);
        assert_eq!(msg.kind, MessageKind::File);
        let file_id = msg.file_id.clone().expect("消息带文件 ID");
        assert_eq!(file_id, ann.file_id);
        let meta = node
            .storage
            .get_file(&file_id)
            .unwrap()
            .expect("文件记录已落库");
        assert_eq!(meta.sha256, "", "宣布段不回写哈希");
        assert_eq!(meta.size, 20);
        let prep = node.complete_file_send(&session, ann).await.expect("补全");
        let want_sha = sha256_file(&file).unwrap();
        assert_eq!(prep.sha, want_sha);
        assert_eq!(prep.transfer_id, derive_transfer_id(&want_sha, "peer-dev"));
        let meta = node.storage.get_file(&file_id).unwrap().unwrap();
        assert_eq!(meta.sha256, want_sha, "补全段已回写哈希");
        let _ = std::fs::remove_dir_all(&base);
    }

    /// QA 267 失败收尾：源路径是目录（元数据可读、内容永远读不出，
    /// 失败与机器速度无关）→ 补全报错；按发送失败收尾后消息落
    /// Failed，文件记录保留（重发还能凭路径重试）。
    #[tokio::test]
    async fn 哈希失败消息落失败且记录保留() {
        let (node, base) = temp_node("失败");
        let file = base.join("读不出的.bin");
        std::fs::create_dir(&file).unwrap();
        let session = test_session();
        let ann = node
            .announce_file_send(&session, &file)
            .await
            .expect("宣布");
        let msg_id = ann.msg_id.clone();
        let file_id = ann.file_id.clone();
        let err = node.complete_file_send(&session, ann).await;
        assert!(err.is_err(), "目录读不出内容，哈希必须失败");
        node.fail_file_send_before_start(&msg_id, None);
        let msg = node.storage.get_message(&msg_id).unwrap().unwrap();
        assert_eq!(msg.status, MessageStatus::Failed);
        assert!(
            node.storage.get_file(&file_id).unwrap().is_some(),
            "文件记录保留，重发可凭路径重试"
        );
        let _ = std::fs::remove_dir_all(&base);
    }
}

#[cfg(test)]
mod group_save_tests {
    use super::*;

    // 「保存全部图片」：按组内顺序存为 1、2、3…（保留原扩展名）；
    // 成员文件缺失时跳过且不补号错位（第 2 张缺失 → 只有 1.jpg 与 3.jpg）。
    #[test]
    fn 保存全部图片按序命名且缺失不补号() {
        let base = std::env::temp_dir().join(format!("bl-group-test-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&base);
        let node = Node::new(&base, "测试机").expect("建节点");
        let dl = node.download_dir();
        std::fs::create_dir_all(&dl).unwrap();
        let mut items = Vec::new();
        for (i, name) in ["a.jpg", "b.png", "c.jpg"].iter().enumerate() {
            let fid = format!("file-{i}");
            let p = dl.join(name);
            if i != 1 {
                std::fs::write(&p, format!("data-{i}")).unwrap();
            }
            node.storage
                .save_file(&FileMeta {
                    id: fid.clone(),
                    name: name.to_string(),
                    size: 6,
                    sha256: String::new(),
                    path: p.to_string_lossy().to_string(),
                    mime: None,
                })
                .unwrap();
            items.push(GroupItem {
                msg_id: format!("m-{i}"),
                file_id: fid,
                name: name.to_string(),
                size: 6,
                sha256: String::new(),
                idx: i as u32,
            });
        }
        node.storage
            .create_conversation(&Conversation {
                id: "conv-1".to_string(),
                kind: ConversationKind::Peer,
                peer_device_id: None,
                title: "对端".to_string(),
                draft: String::new(),
                last_read_id: None,
                created_at: 0,
            })
            .unwrap();
        node.storage
            .insert_message(&Message {
                id: "g1".to_string(),
                conversation_id: "conv-1".to_string(),
                sender: Sender::Peer,
                kind: MessageKind::ImageGroup,
                body: group_manifest_json(&items),
                file_id: None,
                reply_to: None,
                status: MessageStatus::Received,
                created_at: 0,
                seq: 0,
            })
            .unwrap();
        let out = base.join("out");
        let (ok, total) = node.save_group_images("g1", &out).expect("保存");
        assert_eq!((ok, total), (2, 3));
        assert!(out.join("1.jpg").exists());
        assert!(!out.join("2.png").exists(), "缺失成员不落盘也不补号");
        assert!(out.join("3.jpg").exists());
        assert_eq!(
            std::fs::read_to_string(out.join("3.jpg")).unwrap(),
            "data-2",
            "序号与内容对应组内顺序"
        );
        let _ = std::fs::remove_dir_all(&base);
    }
}

#[cfg(test)]
mod clear_files_tests {
    use super::*;

    fn temp_node(name: &str) -> (Arc<Node>, PathBuf) {
        let base =
            std::env::temp_dir().join(format!("bl-clear-test-{}-{}", name, std::process::id()));
        let _ = std::fs::remove_dir_all(&base);
        let node = Node::new(&base, name).expect("建节点");
        (node, base)
    }

    fn add_file_msg(node: &Node, conv: &str, mid: &str, fid: &str, path: &Path, created_at: i64) {
        node.storage
            .save_file(&FileMeta {
                id: fid.to_string(),
                name: path
                    .file_name()
                    .unwrap_or_default()
                    .to_string_lossy()
                    .to_string(),
                size: 4,
                sha256: String::new(),
                path: path.to_string_lossy().to_string(),
                mime: None,
            })
            .unwrap();
        node.storage
            .insert_message(&Message {
                id: mid.to_string(),
                conversation_id: conv.to_string(),
                sender: Sender::Peer,
                kind: MessageKind::File,
                body: "文件.txt".to_string(),
                file_id: Some(fid.to_string()),
                reply_to: None,
                status: MessageStatus::Received,
                created_at,
                seq: 0,
            })
            .unwrap();
    }

    fn add_conv(node: &Node, id: &str, kind: ConversationKind) {
        node.storage
            .create_conversation(&Conversation {
                id: id.to_string(),
                kind,
                peer_device_id: None,
                title: "会话".to_string(),
                draft: String::new(),
                last_read_id: None,
                created_at: 0,
            })
            .unwrap();
    }

    /// ④ 范围清空 + 删文件：下载目录内的删磁盘+删记录，数据目录外的
    /// 用户文件不动，范围外的消息及其文件不动；不勾删文件时磁盘全不动。
    #[test]
    fn 范围清空删文件只动托管内且只动范围内() {
        let (node, base) = temp_node("范围");
        let dl = node.download_dir();
        std::fs::create_dir_all(&dl).unwrap();
        // 数据目录外的用户文件（与 base 同级、另一棵树）
        let outside = std::env::temp_dir().join(format!("bl-clear-outside-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&outside);
        std::fs::create_dir_all(&outside).unwrap();
        let outside_file = outside.join("用户自有.txt");
        std::fs::write(&outside_file, "别碰我").unwrap();
        add_conv(&node, "c1", ConversationKind::Peer);
        let now = now_ms();
        // 范围内（近 24h）：托管内文件 + 目录外文件各一
        let in_file = dl.join("在内.txt");
        std::fs::write(&in_file, "删我").unwrap();
        add_file_msg(&node, "c1", "m-in", "f-in", &in_file, now);
        add_file_msg(&node, "c1", "m-out", "f-out", &outside_file, now);
        // 范围外（30 天前）：托管内文件，应保留
        let old_file = dl.join("旧文件.txt");
        std::fs::write(&old_file, "留我").unwrap();
        add_file_msg(
            &node,
            "c1",
            "m-old",
            "f-old",
            &old_file,
            now - 30 * 24 * 3600 * 1000,
        );
        // 不勾：只清记录、不动磁盘
        let (n, f) = node.clear_chat_history_range("24h", false).unwrap();
        assert_eq!((n, f), (2, 0));
        assert!(in_file.exists(), "不勾删文件时磁盘文件必须保留");
        // 勾上：范围内的托管内文件删、目录外文件留、范围外文件留
        // 注意：上一轮已把 m-in/m-out 的消息删掉，需重建一轮再测勾选
        add_file_msg(&node, "c1", "m-in2", "f-in", &in_file, now);
        add_file_msg(&node, "c1", "m-out2", "f-out", &outside_file, now);
        let (n, f) = node.clear_chat_history_range("24h", true).unwrap();
        assert_eq!((n, f), (2, 1), "只删 1 个托管内文件");
        assert!(!in_file.exists(), "托管内文件应已删除");
        assert!(outside_file.exists(), "数据目录外的用户文件绝不碰");
        assert!(old_file.exists(), "范围外的文件不动");
        assert!(
            node.storage.get_file("f-in").unwrap().is_none(),
            "已删文件的记录应回删"
        );
        assert!(
            node.storage.get_file("f-out").unwrap().is_some(),
            "未删文件的记录保留"
        );
        assert!(
            node.storage.get_file("f-old").unwrap().is_some(),
            "范围外文件的记录保留"
        );
        let _ = std::fs::remove_dir_all(&base);
        let _ = std::fs::remove_dir_all(&outside);
    }

    fn add_group_msg(
        node: &Node,
        conv: &str,
        mid: &str,
        items: &[(String, String)],
        shared_fid: &str,
        created_at: i64,
    ) {
        // items: (file_id, msg_id)；shared_fid 非空时追加为最后一项。
        let mut arr: Vec<serde_json::Value> = items
            .iter()
            .enumerate()
            .map(|(idx, (fid, mid2))| {
                serde_json::json!({"msg_id": mid2, "file_id": fid, "name": "图.png", "size": 2, "sha256": "", "idx": idx})
            })
            .collect();
        if !shared_fid.is_empty() {
            let idx = arr.len();
            arr.push(serde_json::json!({"msg_id": format!("{mid}-shared"), "file_id": shared_fid, "name": "共享.png", "size": 2, "sha256": "", "idx": idx}));
        }
        let body = serde_json::json!({"v": 1, "items": arr}).to_string();
        node.storage
            .insert_message(&Message {
                id: mid.to_string(),
                conversation_id: conv.to_string(),
                sender: Sender::Peer,
                kind: MessageKind::ImageGroup,
                body,
                file_id: None,
                reply_to: None,
                status: MessageStatus::Received,
                created_at,
                seq: 0,
            })
            .unwrap();
    }

    /// ④ 图片组补漏：组消息 file_id 为 NULL，图在 body JSON 的 items
    /// 里——范围清空勾选删文件时整组图都要删；范围外组里的图、
    /// 被范围外组共享的图不动（守卫同样要认组 JSON 里的引用）。
    #[test]
    fn 范围清空删文件含图片组() {
        let (node, base) = temp_node("图片组");
        let dl = node.download_dir();
        std::fs::create_dir_all(&dl).unwrap();
        add_conv(&node, "c1", ConversationKind::Peer);
        let now = now_ms();
        let mut items: Vec<(String, String)> = Vec::new();
        for i in 0..4 {
            let p = dl.join(format!("g{i}.png"));
            std::fs::write(&p, "图").unwrap();
            let fid = format!("gf-{i}");
            node.storage
                .save_file(&FileMeta {
                    id: fid.clone(),
                    name: format!("g{i}.png"),
                    size: 2,
                    sha256: String::new(),
                    path: p.to_string_lossy().to_string(),
                    mime: None,
                })
                .unwrap();
            items.push((fid, format!("gm-{i}")));
        }
        let shared = dl.join("共享.png");
        std::fs::write(&shared, "共享").unwrap();
        node.storage
            .save_file(&FileMeta {
                id: "gf-shared".to_string(),
                name: "共享.png".to_string(),
                size: 2,
                sha256: String::new(),
                path: shared.to_string_lossy().to_string(),
                mime: None,
            })
            .unwrap();
        // 范围内的组（含 4 张图 + 共享图）；范围外的组（30 天前）同样挂着共享图
        add_group_msg(&node, "c1", "g-now", &items, "gf-shared", now);
        add_group_msg(
            &node,
            "c1",
            "g-old",
            &[],
            "gf-shared",
            now - 30 * 24 * 3600 * 1000,
        );
        let (n, f) = node.clear_chat_history_range("24h", true).unwrap();
        assert_eq!(
            (n, f),
            (1, 4),
            "只删范围内组的 4 张图，共享图因范围外引用保留"
        );
        for i in 0..4 {
            assert!(!dl.join(format!("g{i}.png")).exists(), "组内图应已删除");
            assert!(
                node.storage.get_file(&format!("gf-{i}")).unwrap().is_none(),
                "组内图记录应回删"
            );
        }
        assert!(shared.exists(), "被范围外组共享的图不动");
        assert!(
            node.storage.get_file("gf-shared").unwrap().is_some(),
            "共享图记录保留"
        );
        let _ = std::fs::remove_dir_all(&base);
    }

    /// ④ 单会话清空 + 删文件：AI 会话的 ai-att 副本（数据目录内）
    /// 随清空删除；另一会话的附件不动。
    #[test]
    fn 单会话清空删文件只动本会话附件() {
        let (node, base) = temp_node("单会话");
        add_conv(&node, "ai-1", ConversationKind::Ai);
        add_conv(&node, "ai-2", ConversationKind::Ai);
        for (conv, mid) in [("ai-1", "am-1"), ("ai-2", "am-2")] {
            node.storage
                .insert_message(&Message {
                    id: mid.to_string(),
                    conversation_id: conv.to_string(),
                    sender: Sender::Me,
                    kind: MessageKind::Text,
                    body: "问题".to_string(),
                    file_id: None,
                    reply_to: None,
                    status: MessageStatus::Sent,
                    created_at: now_ms(),
                    seq: 0,
                })
                .unwrap();
            let dir = base.join("ai-att").join(mid);
            std::fs::create_dir_all(&dir).unwrap();
            let p = dir.join("附件.txt");
            std::fs::write(&p, "附件内容").unwrap();
            node.storage
                .insert_ai_attachment(mid, "附件.txt", 12, &p.to_string_lossy())
                .unwrap();
        }
        let (n, f) = node.clear_ai_conversation_messages("ai-1", true).unwrap();
        assert_eq!((n, f), (1, 1));
        assert!(
            !base.join("ai-att").join("am-1").join("附件.txt").exists(),
            "本会话附件副本应删除"
        );
        assert!(
            base.join("ai-att").join("am-2").join("附件.txt").exists(),
            "另一会话附件不动"
        );
        assert_eq!(
            node.storage.list_ai_attachments("am-1").unwrap().len(),
            0,
            "已删附件的登记行应回删"
        );
        let _ = std::fs::remove_dir_all(&base);
    }

    /// ④ 回归（第三方评审，严重）：「全部」清空 + 删文件曾几乎一个文件
    /// 都删不掉——范围外引用守卫在 cutoff=None 时恒真。修后守卫直接
    /// 返回 false（全部消息都会被删，不存在范围外引用）。
    #[test]
    fn 全部清空删文件不再被守卫挡住() {
        let (node, base) = temp_node("全部");
        let dl = node.download_dir();
        std::fs::create_dir_all(&dl).unwrap();
        add_conv(&node, "c1", ConversationKind::Peer);
        let now = now_ms();
        let f1 = dl.join("全1.txt");
        let f2 = dl.join("全2.txt");
        std::fs::write(&f1, "一").unwrap();
        std::fs::write(&f2, "二").unwrap();
        add_file_msg(&node, "c1", "m-1", "f-1", &f1, now);
        add_file_msg(&node, "c1", "m-2", "f-2", &f2, now);
        let (n, f) = node.clear_chat_history_range("all", true).unwrap();
        assert_eq!((n, f), (2, 2), "全部清空应删掉两个托管内文件");
        assert!(!f1.exists() && !f2.exists(), "磁盘文件应已删除");
        assert!(node.storage.get_file("f-1").unwrap().is_none());
        assert!(node.storage.get_file("f-2").unwrap().is_none());
        let _ = std::fs::remove_dir_all(&base);
    }

    /// ④ 回归（第三方评审，严重）：一条消息挂两个 AI 附件，其中一个
    /// 磁盘删除失败时，登记行须按 (message_id, path) 精确回删——旧版
    /// 按 message_id 整行删会把失败那个附件的登记行也删掉，留下孤儿文件。
    /// 用「附件路径是个目录」模拟删除失败（remove_file 删不动目录）。
    #[test]
    fn 同消息多附件其一删失败时登记行按路径回删() {
        let (node, base) = temp_node("多附件");
        add_conv(&node, "ai-1", ConversationKind::Ai);
        node.storage
            .insert_message(&Message {
                id: "am-1".to_string(),
                conversation_id: "ai-1".to_string(),
                sender: Sender::Me,
                kind: MessageKind::Text,
                body: "问题".to_string(),
                file_id: None,
                reply_to: None,
                status: MessageStatus::Sent,
                created_at: now_ms(),
                seq: 0,
            })
            .unwrap();
        let dir = base.join("ai-att").join("am-1");
        std::fs::create_dir_all(&dir).unwrap();
        let good = dir.join("好附件.txt");
        std::fs::write(&good, "附件内容").unwrap();
        let bad = dir.join("坏目录");
        std::fs::create_dir_all(&bad).unwrap();
        node.storage
            .insert_ai_attachment("am-1", "好附件.txt", 12, &good.to_string_lossy())
            .unwrap();
        node.storage
            .insert_ai_attachment("am-1", "坏目录", 0, &bad.to_string_lossy())
            .unwrap();
        let (n, f) = node.clear_ai_conversation_messages("ai-1", true).unwrap();
        assert_eq!((n, f), (1, 1), "只计一次成功删除");
        assert!(!good.exists(), "能删的附件应删除");
        assert!(bad.exists(), "删不动的目录原样保留");
        let left = node.storage.list_ai_attachments("am-1").unwrap();
        assert_eq!(left.len(), 1, "只回删成功那份的登记行");
        assert_eq!(left[0].path, bad.to_string_lossy(), "失败附件的登记行保留");
        let _ = std::fs::remove_dir_all(&base);
    }
}

#[cfg(test)]
mod reconnect_tests {
    use super::*;
    use std::sync::atomic::AtomicBool;

    #[test]
    fn 冻结时长估计只认六十秒以上墙钟跳变() {
        // QA 311：正常运行两拍间隔 200ms，顺延量为零
        assert_eq!(
            freeze_gap(
                std::time::Duration::from_millis(200),
                std::time::Duration::from_millis(200)
            ),
            std::time::Duration::ZERO
        );
        // 时钟微调/采样抖动（跳变 59 秒）不误判冻结
        assert_eq!(
            freeze_gap(
                std::time::Duration::from_secs(64),
                std::time::Duration::from_secs(5)
            ),
            std::time::Duration::ZERO
        );
        // 冻结 30 分钟：墙钟多走 1805 秒，限时顺延 1800 秒
        assert_eq!(
            freeze_gap(
                std::time::Duration::from_secs(1805),
                std::time::Duration::from_secs(5)
            ),
            std::time::Duration::from_secs(1800)
        );
        // 阈值边界：跳变 59 不报、60 报
        assert_eq!(
            freeze_gap(
                std::time::Duration::from_secs(59),
                std::time::Duration::ZERO
            ),
            std::time::Duration::ZERO
        );
        assert_eq!(
            freeze_gap(
                std::time::Duration::from_secs(60),
                std::time::Duration::ZERO
            ),
            std::time::Duration::from_secs(60)
        );
        // 墙钟往回跳（差为负）不顺延
        assert_eq!(
            freeze_gap(
                std::time::Duration::from_secs(5),
                std::time::Duration::from_secs(65)
            ),
            std::time::Duration::ZERO
        );
    }

    fn temp_node(name: &str) -> Arc<Node> {
        let dir =
            std::env::temp_dir().join(format!("bl-reconnect-test-{}-{}", name, std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        Node::new(&dir, name).expect("建节点")
    }

    /// 自动重连 rig 证据（v2.6.2）：A 经 TCP 连 B 并登记路线与拨号器；
    /// B 侧会话被杀（A 视角为意外中断）后，A 应在退避节奏内自动重连
    /// 成功并在同一会话继续发消息；A 主动断开后则绝不重连。
    #[tokio::test(flavor = "multi_thread", worker_threads = 4)]
    async fn 意外断线自动重连且主动断开不重连() {
        let a = temp_node("重连甲");
        let b = temp_node("重连乙");
        // B 持续监听并接管每条入站连接（模拟对端应用一直在运行）
        let listener = bluelink_transport::listen_tcp("127.0.0.1:0").await.unwrap();
        let port = listener.local_addr().unwrap().port();
        let addr = format!("127.0.0.1:{port}");
        let b_host = b.clone();
        let accept_alive = Arc::new(AtomicBool::new(true));
        let alive2 = accept_alive.clone();
        tokio::spawn(async move {
            while alive2.load(Ordering::Relaxed) {
                match bluelink_transport::accept_tcp(&listener).await {
                    Ok(conn) => {
                        let _ = b_host.attach(conn, true, "").await;
                    }
                    Err(_) => break,
                }
            }
        });
        // A 的拨号器：按 tcp 路线回拨（与应用层拨号器同构的最小版）
        let dialer: ReconnectDialer = Arc::new(|node, target, gen| {
            Box::pin(async move {
                let addr = target
                    .route
                    .strip_prefix("tcp:")
                    .ok_or("路线错误")?
                    .to_string();
                let conn = bluelink_transport::connect_tcp(&addr)
                    .await
                    .map_err(|e| e.to_string())?;
                if !node.reconnect_should_continue(gen) {
                    drop(conn);
                    return Err("已取消".to_string());
                }
                node.attach(conn, false, &target.code)
                    .await
                    .map_err(|e| e.to_string())?;
                Ok(())
            })
        });
        a.set_reconnect_dialer(dialer).await;
        // A 首次连接（登记路线 → attach 消费为重连目标）
        a.set_pending_route(format!("tcp:{addr}")).await;
        let conn = bluelink_transport::connect_tcp(&addr).await.unwrap();
        let code = bluelink_domain::connection_code(&b.device_id);
        a.attach(conn, false, &code).await.unwrap();
        assert!(a.is_connected().await);
        a.send_text("断前消息", None).await.unwrap();
        // B 侧杀掉会话（走 Fault 收尾、不发 Goodbye，模拟进程被杀/
        // 链路被拔）：A 收到 EOF = 意外中断，应触发自动重连。
        // 注：v2.6.6 起不能再用 b.disconnect() 模拟意外——那是用户
        // 主动断开、会先发 Goodbye，A 按 #17 本就不许重连（见下方
        // 双向验证段）。
        let b_session = b.peer.lock().await.clone().expect("B 应有会话");
        b.end_session(&b_session, "测试模拟意外中断", SessionEnd::Fault)
            .await;
        // 退避首拍 2 秒 + 拨号，给足 20 秒观察窗
        let mut reconnected = false;
        for _ in 0..40 {
            tokio::time::sleep(std::time::Duration::from_millis(500)).await;
            if a.is_connected().await && b.is_connected().await {
                reconnected = true;
                break;
            }
        }
        assert!(reconnected, "意外断线后 20 秒内应自动重连成功");
        // 同一会话继续发消息、B 应收到
        a.send_text("重连后消息", None).await.unwrap();
        let mut got = false;
        for _ in 0..20 {
            tokio::time::sleep(std::time::Duration::from_millis(300)).await;
            let msgs = b
                .storage
                .list_messages(&format!("peer-{}", a.device_id), None, 50)
                .unwrap_or_default();
            if msgs.iter().any(|m| m.body == "重连后消息") {
                got = true;
                break;
            }
        }
        assert!(got, "重连后消息应送达对端");
        // A 主动断开：绝不触发重连（等过首拍退避 2 秒再断言）
        a.disconnect().await;
        tokio::time::sleep(std::time::Duration::from_secs(6)).await;
        assert!(!a.is_connected().await, "用户主动断开后不许自动重连");
        // #17 双向验证（v2.6.6，上轮盲区补验）：重新连上后改由 B
        // 用户主动断开——B 的 disconnect 会先发 Goodbye，A 收到后
        // 本次断开必须按「对方主动断开」分类、绝不自动连回。
        a.set_pending_route(format!("tcp:{addr}")).await;
        let conn = bluelink_transport::connect_tcp(&addr).await.unwrap();
        a.attach(conn, false, &code).await.unwrap();
        assert!(a.is_connected().await && b.is_connected().await);
        b.disconnect().await;
        tokio::time::sleep(std::time::Duration::from_secs(6)).await;
        assert!(
            !a.is_connected().await,
            "对方主动断开（Goodbye）后不许自动重连（#17）"
        );
        assert!(!b.is_connected().await);
        accept_alive.store(false, Ordering::Relaxed);
    }
}

#[cfg(test)]
mod clip_state_tests {
    use super::*;

    fn img(w: u32, h: u32, fill: u8) -> ClipContent {
        ClipContent::Image {
            width: w,
            height: h,
            rgba: vec![fill; (w * h * 4) as usize],
        }
    }

    /// #16 核心回归（2026-11-22 双机日志复刻）：A 复制 → 发送；
    /// B 应用后，本机读回的内容经系统格式转换（文字 \n→\r\n、
    /// 图片 alpha 通道翻转）字节已变——B 的监视必须认出这是同步
    /// 来的（SyncEcho、绝不回发）；万一回声仍漏到 A，A 的 apply
    /// 必须按发送登记丢弃（EchoDrop、绝不写入）。
    #[test]
    fn 格式转换回声被状态机拦截() {
        // A：用户复制文字 → 裁决发送 → 登记
        let mut a = ClipGuard::default();
        let text = ClipContent::Text("第一行\n第二行".into());
        assert!(matches!(a.poll_decide(&text, None), ClipPollDecision::Send));
        a.note_sent(text.hash());
        // A 再读到同一内容：无变化
        assert!(matches!(
            a.poll_decide(&text, None),
            ClipPollDecision::Unchanged
        ));

        // B：收到 → 裁决写入 → 登记（回读哈希 = 转换形态的哈希）
        let mut b = ClipGuard::default();
        assert!(matches!(b.apply_decide(&text), ClipApplyDecision::Proceed));
        let readback = ClipContent::Text("第一行\r\n第二行".into());
        b.note_applied(text.clone(), Some(readback.hash()));
        // B 监视读到转换形态：同步回声，不发送
        assert!(matches!(
            b.poll_decide(&readback, None),
            ClipPollDecision::SyncEcho
        ));
        // B 监视读到原形态：同样认得出
        assert!(matches!(
            b.poll_decide(&text, None),
            ClipPollDecision::SyncEcho
        ));

        // 假设回声仍漏回 A：A 按发送登记丢弃，绝不写入（历史不重复）
        assert!(matches!(a.apply_decide(&text), ClipApplyDecision::EchoDrop));
        // A 收到 B 的等价转换形态（线缆哈希不同）：靠基线/应用账判本机已有
        let mut a2 = ClipGuard::default();
        a2.note_applied(text.clone(), Some(text.hash()));
        assert!(matches!(
            a2.apply_decide(&readback),
            ClipApplyDecision::AlreadyLocal
        ));
    }

    /// #16 图片路径：alpha 通道被系统翻转（0↔255）+ 个别字节微差，
    /// 仍判等价；整图行翻转（真差异）不许误认。
    #[test]
    fn 图片格式转换等价判定() {
        let orig = img(4, 3, 7);
        let mut converted = img(4, 3, 7);
        if let ClipContent::Image { rgba, .. } = &mut converted {
            for i in (3..rgba.len()).step_by(4) {
                rgba[i] = 255; // alpha 全翻转
            }
            rgba[0] = 9; // 个别字节微差（预算内）
        }
        assert!(clip_equiv(&orig, &converted));
        let mut b = ClipGuard::default();
        b.note_applied(orig.clone(), Some(converted.hash()));
        assert!(matches!(
            b.poll_decide(&converted, None),
            ClipPollDecision::SyncEcho
        ));

        // 行翻转 = 内容真变了：不许认成同步回声
        let mut flipped = img(4, 3, 7);
        if let ClipContent::Image { rgba, .. } = &mut flipped {
            let row = 4 * 4usize;
            let mut rows: Vec<Vec<u8>> = rgba.chunks(row).map(|c| c.to_vec()).collect();
            rows.reverse();
            *rgba = rows.concat();
            // 填充值全同翻转看不出，改成行间不同填充再翻
            for (ri, r) in rgba.chunks_mut(row).enumerate() {
                for byte in r.iter_mut() {
                    *byte = (ri * 40) as u8;
                }
            }
        }
        let mut orig2 = img(4, 3, 0);
        if let ClipContent::Image { rgba, .. } = &mut orig2 {
            let row = 4 * 4usize;
            for (ri, r) in rgba.chunks_mut(row).enumerate() {
                for byte in r.iter_mut() {
                    *byte = ((2 - ri) * 40) as u8;
                }
            }
        }
        assert!(!clip_equiv(&orig2, &flipped), "行序不同的图片不许判等价");
    }

    /// #16 发送登记有界：挤掉最旧的后，老回声不再拦截（可接受的
    /// 边界），新登记始终有效；用户真新复制永远判 Send。
    #[test]
    fn 发送登记有界且新内容放行() {
        let mut g = ClipGuard::default();
        let mut hashes = Vec::new();
        for i in 0..(CLIP_SENT_CAP + 4) {
            let c = ClipContent::Text(format!("内容{i}"));
            hashes.push(c.hash());
            g.note_sent(c.hash());
        }
        assert_eq!(g.sent.len(), CLIP_SENT_CAP);
        let newest = ClipContent::Text(format!("内容{}", CLIP_SENT_CAP + 3));
        assert!(matches!(
            g.apply_decide(&newest),
            ClipApplyDecision::EchoDrop
        ));
        let fresh = ClipContent::Text("全新内容".into());
        assert!(matches!(
            g.poll_decide(&fresh, None),
            ClipPollDecision::Send
        ));
        assert!(matches!(g.apply_decide(&fresh), ClipApplyDecision::Proceed));
    }

    /// QA 268：大小门按线上字节判（以默认上限 64KB 为例）——文字看
    /// 原始字节（恰好 64KB 可发、+1 超限）；图片看 zstd 压缩后的
    /// 实际发送大小（原始 256KB 的纯色图压后远小于 64KB 不算超，
    /// 压不动的随机数据按原大小判超）。超限分支在 poll 路径里先于
    /// 任何登记 return，已发账不进、手动同步仍可发（结构保证，
    /// 无系统剪贴板不做集成测）。
    #[test]
    fn 自动上限按线上字节判() {
        // 边界：恰好 64KB 可发、+1 超限（字面量钉死数值，防常量被误改）
        assert!(!clip_over_limit(64 * 1024, 64 * 1024));
        assert!(clip_over_limit(64 * 1024 + 1, 64 * 1024));
        // 文字：原始字节即线上字节
        let text_ok = "x".repeat(64 * 1024);
        assert!(!clip_over_limit(text_ok.len(), 64 * 1024));
        let text_big = "x".repeat(64 * 1024 + 1);
        assert!(clip_over_limit(text_big.len(), 64 * 1024));
        // 图片（纯色）：原始 256KB，压缩后按实际发送大小判、不过限
        let (data, algo) = clip_image_payload(vec![7u8; 256 * 1024]);
        assert_eq!(algo, COMP_ZSTD);
        assert!(
            !clip_over_limit(data.len(), 64 * 1024),
            "纯色图压缩后 {} 字节，应按压缩后大小判过",
            data.len()
        );
        // 图片（随机数据压不动）：线上字节仍超 64KB，判超
        let mut rnd = vec![0u8; 80 * 1024];
        let mut s: u32 = 0x1234_5678;
        for b in rnd.iter_mut() {
            s = s.wrapping_mul(1664525).wrapping_add(1013904223);
            *b = (s >> 24) as u8;
        }
        let (data2, _) = clip_image_payload(rnd);
        assert!(clip_over_limit(data2.len(), 64 * 1024));
    }

    /// QA 268 追加：上限设置值的解析与钳制——缺失/空/非法串与 0、
    /// 负数落默认 64KB，范围外正数钳到 [16KB, 2MB] 两端，范围内
    /// 原样（字面量钉死，防范围/默认被误改）。
    #[test]
    fn 上限设置解析与钳制() {
        assert_eq!(parse_clip_max_kb(None), 64);
        assert_eq!(parse_clip_max_kb(Some("")), 64);
        assert_eq!(parse_clip_max_kb(Some("abc")), 64);
        assert_eq!(parse_clip_max_kb(Some("64.5")), 64);
        assert_eq!(parse_clip_max_kb(Some("0")), 64);
        assert_eq!(parse_clip_max_kb(Some("-5")), 64);
        assert_eq!(parse_clip_max_kb(Some("16")), 16);
        assert_eq!(parse_clip_max_kb(Some("64")), 64);
        assert_eq!(parse_clip_max_kb(Some("2048")), 2048);
        assert_eq!(parse_clip_max_kb(Some("1")), 16);
        assert_eq!(parse_clip_max_kb(Some("15")), 16);
        assert_eq!(parse_clip_max_kb(Some("4096")), 2048);
        // 写入侧钳制同口径
        assert_eq!(clamp_clip_max_kb(0), 64);
        assert_eq!(clamp_clip_max_kb(-1), 64);
        assert_eq!(clamp_clip_max_kb(8), 16);
        assert_eq!(clamp_clip_max_kb(99999), 2048);
        // 默认字节常量与标签写法
        assert_eq!(CLIPBOARD_AUTO_MAX_BYTES, 64 * 1024);
        assert_eq!(clip_limit_label(64 * 1024), "64KB");
        assert_eq!(clip_limit_label(128 * 1024), "128KB");
        assert_eq!(clip_limit_label(2 * 1024 * 1024), "2MB");
    }

    /// QA 268 追加：两个上限设置在 Node 上的往返——未设时默认
    /// 64KB；写入后直读即新值（即时生效口径）；越界写入被钳制；
    /// 自动/手动互不串扰。
    #[test]
    fn 上限设置读写往返() {
        let base = std::env::temp_dir().join(format!(
            "bl-clipmax-test-{}-{}",
            std::process::id(),
            "roundtrip"
        ));
        let _ = std::fs::remove_dir_all(&base);
        let node = Node::new(&base, "测试机").expect("建节点");
        assert_eq!(node.clipboard_auto_max_kb(), 64);
        assert_eq!(node.clipboard_manual_max_kb(), 64);
        assert_eq!(node.clipboard_auto_max_bytes(), 64 * 1024);
        assert_eq!(node.clipboard_manual_max_bytes(), 64 * 1024);
        node.set_clipboard_auto_max_kb(128).expect("写自动上限");
        assert_eq!(node.clipboard_auto_max_kb(), 128);
        assert_eq!(node.clipboard_auto_max_bytes(), 128 * 1024);
        assert_eq!(node.clipboard_manual_max_kb(), 64, "自动写入不应动手动");
        node.set_clipboard_manual_max_kb(99999).expect("写手动上限");
        assert_eq!(node.clipboard_manual_max_kb(), 2048, "越界写入应钳到 2MB");
        assert_eq!(node.clipboard_manual_max_bytes(), 2 * 1024 * 1024);
        node.set_clipboard_manual_max_kb(1).expect("写手动上限");
        assert_eq!(node.clipboard_manual_max_kb(), 16, "低于下限应钳到 16KB");
        let _ = std::fs::remove_dir_all(&base);
    }

    /// QA 268 / #18：延后裁决（文字图片共用）——不繁忙直发；繁忙时
    /// 同一内容连延 15 拍（仅第一拍带 first）后强发防饿死，裁决后账
    /// 清零；延后中途换内容计数清零重新让行，不继承旧进度。
    #[test]
    fn 延后裁决让行与防饿死() {
        let mut g = ClipGuard::default();
        let busy = CLIP_DEFER_LAG_BYTES + 1;
        // 不繁忙：直发
        assert!(matches!(g.defer_verdict("h1", 0), ClipDefer::Send));
        // 繁忙：连延 15 拍，第 16 拍强发，账清零
        for i in 1..=CLIP_DEFER_MAX_TICKS {
            match g.defer_verdict("h1", busy) {
                ClipDefer::Defer { first } => {
                    assert_eq!(first, i == 1, "第 {i} 拍的 first 标记不对")
                }
                ClipDefer::Send => panic!("第 {i} 拍应延后"),
            }
        }
        assert!(
            matches!(g.defer_verdict("h1", busy), ClipDefer::Send),
            "连延到上限必须强发"
        );
        assert_eq!(g.clip_defer_count, 0);
        assert!(g.clip_defer_hash.is_none());
        // 延后中途换内容：重新计数，不继承
        assert!(matches!(
            g.defer_verdict("h1", busy),
            ClipDefer::Defer { first: true }
        ));
        assert!(matches!(
            g.defer_verdict("h1", busy),
            ClipDefer::Defer { first: false }
        ));
        assert!(
            matches!(
                g.defer_verdict("h2", busy),
                ClipDefer::Defer { first: true }
            ),
            "换内容应清零重新让行"
        );
        assert_eq!(g.clip_defer_hash.as_deref(), Some("h2"));
        // 繁忙解除：立刻直发并清账
        assert!(matches!(g.defer_verdict("h2", 0), ClipDefer::Send));
        assert_eq!(g.clip_defer_count, 0);
        assert!(g.clip_defer_hash.is_none());
    }
}

#[cfg(test)]
mod clip_bounded_and_batch_tests {
    use super::*;

    /// 任务一核心机制：带截止的调用——快闭包拿到结果，慢闭包在
    /// 预算内返回 None（降级），绝不陪它等完。
    #[test]
    fn 截止包装快慢两路() {
        let fast = call_with_deadline(std::time::Duration::from_millis(500), || 42);
        assert_eq!(fast, Some(42));
        let start = std::time::Instant::now();
        let slow = call_with_deadline(std::time::Duration::from_millis(100), || {
            std::thread::sleep(std::time::Duration::from_secs(2));
            7
        });
        assert_eq!(slow, None, "超时必须降级为 None");
        assert!(
            start.elapsed() < std::time::Duration::from_secs(1),
            "降级必须在预算量级内返回，不能陪慢闭包等完"
        );
    }

    /// 任务一锁审计：锁被长时间持有时，带截止的获取等满即放弃；
    /// 锁空闲时立即拿到。
    #[test]
    fn 带截止锁不无限排队() {
        let m = std::sync::Mutex::new(1);
        let free = lock_with_deadline(&m, std::time::Duration::from_millis(500));
        assert!(free.is_some());
        drop(free);
        let _held = m.lock().unwrap();
        let start = std::time::Instant::now();
        let blocked = lock_with_deadline(&m, std::time::Duration::from_millis(100));
        assert!(blocked.is_none(), "锁被占时等满截止必须放弃");
        assert!(start.elapsed() < std::time::Duration::from_secs(1));
    }

    /// 历史缓冲：相邻同内容不重复记、超容挤最旧、取最新 N 条为
    /// 时间正序（旧→新）。
    #[test]
    fn 历史缓冲去重限容与正序() {
        let mut g = ClipGuard::default();
        let a = ClipContent::Text("甲".into());
        g.note_history(a.clone());
        g.note_history(a.clone()); // 相邻重复：不记第二遍
        assert_eq!(g.history.len(), 1);
        for i in 0..12 {
            g.note_history(ClipContent::Text(format!("条目{i}")));
        }
        assert_eq!(g.history.len(), CLIP_HISTORY_CAP, "超容必须挤最旧");
        let latest3 = g.history_latest(3);
        assert_eq!(latest3.len(), 3);
        assert_eq!(latest3[0], ClipContent::Text("条目9".into()));
        assert_eq!(latest3[2], ClipContent::Text("条目11".into()));
        assert_eq!(g.history_latest(99).len(), CLIP_HISTORY_CAP);
    }

    /// 多条整批：对方按序应用 3 条后，单槽 applied 只剩最后一条。
    /// poll 侧整批账覆盖全部——读到整批中任何一条都是同步回声，
    /// 绝不回发（方向规矩）。apply 侧自复测 #6 起改口径：只有剪
    /// 贴板正装着的那一条（最后一条）判已有，前两条重发到达判
    /// 真更新照常写入——否则原机 A→B→A 时接收机变不回 A。
    #[test]
    fn 整批应用后每条都被回声抑制覆盖() {
        let mut b = ClipGuard::default();
        let items: Vec<ClipContent> = (0..3)
            .map(|i| ClipContent::Text(format!("第{i}条")))
            .collect();
        for it in &items {
            assert!(matches!(b.apply_decide(it), ClipApplyDecision::Proceed));
            b.note_applied(it.clone(), Some(it.hash()));
        }
        // apply 侧（先查，apply_decide 不改状态）：剪贴板停在最后
        // 一条上，它判已有；前两条判真更新
        assert!(
            matches!(b.apply_decide(&items[2]), ClipApplyDecision::AlreadyLocal),
            "剪贴板正装着的整批最后一条应判本机已有"
        );
        for it in &items[..2] {
            assert!(
                matches!(b.apply_decide(it), ClipApplyDecision::Proceed),
                "剪贴板已换内容时整批旧条目 {} 重发到达应照常写入（#6）",
                it.hash()
            );
        }
        // poll 侧：整批中任何一条被读到都是同步回声，绝不回发
        for it in &items {
            assert!(
                matches!(b.poll_decide(it, None), ClipPollDecision::SyncEcho),
                "整批中的 {} 未被 poll 侧回声抑制覆盖",
                it.hash()
            );
        }
    }

    /// 复测 #6+#8 回归（用户定案的方向规矩）：机器1 复制 A、B、A，
    /// 机器2 依次接收——第三份 A 到达时机器2 剪贴板停在 B，必须
    /// 照常写入变回 A；而机器2 上的 A、B 永远不许回发到机器1。
    #[test]
    fn 接收机不回发且原机重发旧内容照常写入() {
        let a = ClipContent::Text("内容A".into());
        let b_content = ClipContent::Text("内容B".into());
        let mut rx = ClipGuard::default();
        // A、B 先后同步到达并写入
        assert!(matches!(rx.apply_decide(&a), ClipApplyDecision::Proceed));
        rx.note_applied(a.clone(), Some(a.hash()));
        assert!(matches!(
            rx.apply_decide(&b_content),
            ClipApplyDecision::Proceed
        ));
        rx.note_applied(b_content.clone(), Some(b_content.hash()));
        // 第三份 A 到达：剪贴板停在 B，判真更新（旧口径凭应用账
        // 里有 A 判已有丢弃——这就是 A→B→A 第三份同步不了的真因）
        assert!(
            matches!(rx.apply_decide(&a), ClipApplyDecision::Proceed),
            "原机重发的 A 被接收侧应用账误吞（#6）"
        );
        rx.note_applied(a.clone(), Some(a.hash()));
        // 写入后剪贴板停在 A：再来一份 A 判已有，不重写
        assert!(matches!(
            rx.apply_decide(&a),
            ClipApplyDecision::AlreadyLocal
        ));
        // 接收机 poll 侧：读到 A、B 都是同步回声，永不回发
        assert!(matches!(
            rx.poll_decide(&a, None),
            ClipPollDecision::SyncEcho
        ));
        assert!(matches!(
            rx.poll_decide(&b_content, None),
            ClipPollDecision::SyncEcho
        ));
    }

    /// 复测 #7 回归：同一份内容被用户重新复制（内容没变、系统序
    /// 号变了）要判新复制——它就是现在的最新一条；序号没变则仍
    /// 是无变化，不许每拍重发；发送没落实前序号不推进、重试不丢；
    /// 同步回声排在重复制前面（接收机上序号怎么变都不回发）。
    #[test]
    fn 同内容重新复制判新复制() {
        let a = ClipContent::Text("内容A".into());
        let mut g = ClipGuard::default();
        // 原机：复制 A 并发送成功，序号基线立在 10
        assert!(matches!(
            g.poll_decide(&a, Some(10)),
            ClipPollDecision::Send
        ));
        g.note_sent(a.hash());
        g.note_seq(Some(10));
        // 没再复制：序号不变，无变化
        assert!(matches!(
            g.poll_decide(&a, Some(10)),
            ClipPollDecision::Unchanged
        ));
        // 重新复制 A：序号变 11，判新复制；没落实前再读仍判 Send（重试不丢）
        assert!(matches!(
            g.poll_decide(&a, Some(11)),
            ClipPollDecision::Send
        ));
        assert!(matches!(
            g.poll_decide(&a, Some(11)),
            ClipPollDecision::Send
        ));
        g.note_sent(a.hash());
        g.note_seq(Some(11));
        assert!(matches!(
            g.poll_decide(&a, Some(11)),
            ClipPollDecision::Unchanged
        ));
        // 接收机：A 是同步写入的，序号再变也判回声，绝不回发
        let mut rx = ClipGuard::default();
        rx.note_applied(a.clone(), Some(a.hash()));
        assert!(matches!(
            rx.poll_decide(&a, Some(42)),
            ClipPollDecision::SyncEcho
        ));
        assert!(matches!(
            rx.poll_decide(&a, Some(43)),
            ClipPollDecision::SyncEcho
        ));
    }

    /// 手动模式观察登记：推进基线（再读判无变化）但绝不进发送
    /// 登记——没发出去的内容若被对方传回，必须照常判 Proceed。
    #[test]
    fn 手动观察只推进基线不冒充已发送() {
        let mut g = ClipGuard::default();
        let c = ClipContent::Text("手动攒着的内容".into());
        assert!(matches!(g.poll_decide(&c, None), ClipPollDecision::Send));
        g.note_observed(c.hash());
        assert!(matches!(
            g.poll_decide(&c, None),
            ClipPollDecision::Unchanged
        ));
        assert!(g.sent.is_empty(), "没发出去不许进发送登记");
        // 对方若传回同一内容：因基线相同判「本机已有」（不重复写），
        // 但绝不能是 EchoDrop——那是发送登记命中，观察登记不许冒充。
        assert!(matches!(
            g.apply_decide(&c),
            ClipApplyDecision::AlreadyLocal
        ));
    }

    /// QA 256 占用重试骨架：关时只试一次；开时占用就重试到
    /// 成功为止；一直占用则试满整个窗口才放弃（次数 >1）。
    #[test]
    fn 占用重试骨架() {
        use std::time::Duration;
        // 关：占用也只试一次
        let mut n = 0;
        let out = clip_occupied_retry(
            false,
            Duration::from_millis(120),
            Duration::from_millis(10),
            || {
                n += 1;
                ("x", true)
            },
        );
        assert_eq!(out, "x");
        assert_eq!(n, 1, "关闭时不许重试");
        // 开：第 3 次成功就停
        let mut n = 0;
        let out = clip_occupied_retry(
            true,
            Duration::from_secs(5),
            Duration::from_millis(10),
            || {
                n += 1;
                (n, n < 3)
            },
        );
        assert_eq!(out, 3);
        assert_eq!(n, 3);
        // 开：一直占用，窗口耗尽才放弃且确实重试过。
        // 断言只验骨架构造保证的事实——至少重试一次、且窗口未满
        // 绝不提前放弃；不验具体次数：共享 CI 机上 sleep 严重过冲
        // （macOS 实测 10ms 睡成 40ms+，120ms 窗口只塞下 3 次），
        // 次数断言必然偶发误报（2026-12-02 v1.1.0 CI 实栽）。
        let mut n = 0;
        let t0 = std::time::Instant::now();
        clip_occupied_retry(
            true,
            Duration::from_millis(120),
            Duration::from_millis(10),
            || {
                n += 1;
                ((), true)
            },
        );
        assert!(n >= 2, "窗口内应至少重试一次，实际 {n} 次");
        assert!(
            t0.elapsed() >= Duration::from_millis(120),
            "窗口未耗尽不许提前放弃，实际 {:?}",
            t0.elapsed()
        );
        // 非占用失败：开了也不重试
        let mut n = 0;
        clip_occupied_retry(
            true,
            Duration::from_secs(5),
            Duration::from_millis(10),
            || {
                n += 1;
                ((), false)
            },
        );
        assert_eq!(n, 1, "非占用失败不许重试");
        // 占用判定：中英文串都认，校验失败不认
        assert!(clip_err_is_occupied("剪贴板被其他程序占用"));
        assert!(clip_err_is_occupied("The clipboard is occupied"));
        assert!(!clip_err_is_occupied(
            "写入后回读验证未通过（已还原原内容）"
        ));
    }

    /// 设置回落口径：条数只认 1/2/3/5、方式只认 manual，其余回落
    /// 默认（auto / 1 条）；快捷键空值回落 Ctrl+Alt+V。
    #[test]
    fn 同步设置存取与非法回落() {
        let base = std::env::temp_dir().join(format!("bl-clip-set-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&base);
        let node = Node::new(&base, "测试机").expect("建节点");
        assert_eq!(node.clipboard_sync_mode(), "auto");
        assert_eq!(node.clipboard_sync_count(), 1);
        assert_eq!(node.clipboard_sync_hotkey(), "Ctrl+Alt+V");
        // QA 256：强制同步默认关，开关存取往返
        assert!(!node.clipboard_force_sync(), "强制同步默认必须关");
        node.set_clipboard_force_sync(true).unwrap();
        assert!(node.clipboard_force_sync());
        node.set_clipboard_force_sync(false).unwrap();
        assert!(!node.clipboard_force_sync());
        node.set_clipboard_sync_mode("manual").unwrap();
        assert_eq!(node.clipboard_sync_mode(), "manual");
        node.set_clipboard_sync_mode("乱填").unwrap();
        assert_eq!(node.clipboard_sync_mode(), "auto", "非法方式必须回落 auto");
        node.set_clipboard_sync_count(5).unwrap();
        assert_eq!(node.clipboard_sync_count(), 5);
        node.set_clipboard_sync_count(4).unwrap();
        assert_eq!(node.clipboard_sync_count(), 1, "4 不在选项内，必须回落 1");
        node.set_clipboard_sync_hotkey("Ctrl+Shift+P").unwrap();
        assert_eq!(node.clipboard_sync_hotkey(), "Ctrl+Shift+P");
        let _ = std::fs::remove_dir_all(&base);
    }
}

#[cfg(test)]
mod v265_tests {
    use super::*;

    /// #13 日期分夹名：UTC+8 口径下与日历一致（含跨年/闰年边界）。
    #[test]
    fn 接收日期目录名正确() {
        assert_eq!(receive_date_dir_name(0), "1970-01-01");
        // 2026-11-22 12:00 UTC = 北京时间 20:00，仍是 22 日
        assert_eq!(receive_date_dir_name(1_795_348_800_000), "2026-11-22");
        // 2026-11-22 17:00 UTC = 北京时间 23 日 01:00，跨日
        assert_eq!(receive_date_dir_name(1_795_366_800_000), "2026-11-23");
        // 2024-02-29 闰日（2024-02-29 12:00 UTC）
        assert_eq!(receive_date_dir_name(1_709_208_000_000), "2024-02-29");
    }

    /// #12 排空语义的地基：loopback 连接 send 后 outbound_lag 必须归零
    /// （直连流 flush 即交付），服务层据此才敢进「校验中」。
    #[tokio::test]
    async fn 环回连接出站滞留归零() {
        let (a, b) = bluelink_transport::loopback_pair();
        a.send(&Frame::Control(Control::Ping)).await.unwrap();
        assert_eq!(a.outbound_lag(), 0);
        assert_eq!(b.recv().await.unwrap(), Frame::Control(Control::Ping));
        assert!(b.last_inbound_byte_ms() > 0, "入站字节活动应被记录");
    }
}

/// QA 276 网关直连路径：桩上游 → Node 网关 → AiOutcome。
/// 断言工具调用能结构化穿过网关层（客户端层与本地 API 出口层另有专测），
/// 且纯聊天经网关的口径与改前一致。
#[cfg(test)]
mod qa276_gateway_tests {
    use super::*;
    use std::io::{Read, Write};

    /// 本地桩上游：随机端口收一次请求（记录请求体），按给定正文回一次。
    fn 桩上游(
        响应正文: String, 内容类型: &str
    ) -> (String, Arc<std::sync::Mutex<String>>) {
        let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let port = listener.local_addr().unwrap().port();
        let captured = Arc::new(std::sync::Mutex::new(String::new()));
        let cap2 = captured.clone();
        let ctype = 内容类型.to_string();
        std::thread::spawn(move || {
            let Ok((mut sock, _)) = listener.accept() else {
                return;
            };
            let mut buf: Vec<u8> = Vec::new();
            let mut tmp = [0u8; 4096];
            let mut header_end: Option<usize> = None;
            let mut content_length = 0usize;
            loop {
                let n = sock.read(&mut tmp).unwrap_or(0);
                if n == 0 {
                    break;
                }
                buf.extend_from_slice(&tmp[..n]);
                if header_end.is_none() {
                    if let Some(pos) = buf.windows(4).position(|w| w == b"\r\n\r\n") {
                        header_end = Some(pos + 4);
                        let head = String::from_utf8_lossy(&buf[..pos]).to_string();
                        for line in head.lines() {
                            if let Some((k, v)) = line.split_once(':') {
                                if k.trim().eq_ignore_ascii_case("content-length") {
                                    content_length = v.trim().parse().unwrap_or(0);
                                }
                            }
                        }
                    }
                }
                if let Some(he) = header_end {
                    if buf.len() >= he + content_length {
                        break;
                    }
                }
            }
            if let Some(he) = header_end {
                *cap2.lock().unwrap() = String::from_utf8_lossy(&buf[he..]).to_string();
            }
            let resp = format!(
                "HTTP/1.1 200 OK\r\ncontent-type: {ctype}\r\ncontent-length: {}\r\nconnection: close\r\n\r\n{响应正文}",
                响应正文.len()
            );
            let _ = sock.write_all(resp.as_bytes());
            let _ = sock.flush();
        });
        (format!("http://127.0.0.1:{port}"), captured)
    }

    async fn 桩节点(地址: String, 流式: bool, 区分: &str) -> Arc<Node> {
        let base = std::env::temp_dir().join(format!(
            "bl-qa276-test-{}-{}-{}",
            区分,
            流式,
            std::process::id()
        ));
        let _ = std::fs::remove_dir_all(&base);
        let node = Node::new(&base, "测试机").expect("建节点");
        node.set_ai_config(Some(bluelink_ai::AiConfig {
            base_url: 地址,
            api_key: "k".into(),
            model: "m".into(),
            stream: 流式,
            ..Default::default()
        }))
        .await;
        node
    }

    fn echo选项() -> AiCallOptions {
        AiCallOptions {
            tools: Some(serde_json::json!([{
                "type": "function",
                "function": {"name": "echo", "parameters": {"type": "object"}}
            }])),
            ..Default::default()
        }
    }

    /// 非流式：网关把结构化 tool_calls 与真实结束原因带回 AiOutcome。
    #[tokio::test]
    async fn 网关非流式带回工具调用() {
        let resp = r#"{"choices":[{"message":{"role":"assistant","content":null,"tool_calls":[{"id":"call_1","type":"function","function":{"name":"echo","arguments":"{\"text\":\"hi\"}"}}]},"finish_reason":"tool_calls"}]}"#;
        let (addr, captured) = 桩上游(resp.to_string(), "application/json");
        let node = 桩节点(addr, false, "once").await;
        let msgs = vec![RichMessage::text("user", "回声 hi")];
        let mut sink = |_: &str| {};
        let out = node
            .gateway_chat(&msgs, &echo选项(), &mut sink, None)
            .await
            .expect("网关调用应成功");
        assert_eq!(out.text, "");
        assert_eq!(out.finish_reason.as_deref(), Some("tool_calls"));
        let calls = out.tool_calls.expect("AiOutcome 应带 tool_calls");
        assert_eq!(calls[0]["function"]["name"], "echo");
        let sent: serde_json::Value =
            serde_json::from_str(&captured.lock().unwrap()).expect("请求体应为 JSON");
        assert_eq!(sent["tools"][0]["function"]["name"], "echo");
    }

    /// 流式：分片经网关拼好后整段带回，正文增量回调口径不变。
    #[tokio::test]
    async fn 网关流式带回工具调用() {
        let sse = concat!(
            "data: {\"choices\":[{\"delta\":{\"tool_calls\":[{\"index\":0,\"id\":\"call_1\",\"type\":\"function\",\"function\":{\"name\":\"echo\",\"arguments\":\"{\\\"text\\\":\"}}]},\"finish_reason\":null}]}\n\n",
            "data: {\"choices\":[{\"delta\":{\"tool_calls\":[{\"index\":0,\"function\":{\"arguments\":\"\\\"hi\\\"}\"}}]},\"finish_reason\":null}]}\n\n",
            "data: {\"choices\":[{\"delta\":{},\"finish_reason\":\"tool_calls\"}]}\n\n",
            "data: [DONE]\n\n"
        );
        let (addr, _) = 桩上游(sse.to_string(), "text/event-stream");
        let node = 桩节点(addr, true, "stream").await;
        let msgs = vec![RichMessage::text("user", "回声 hi")];
        let mut deltas: Vec<String> = Vec::new();
        let out = {
            let mut cb = |d: &str| deltas.push(d.to_string());
            node.gateway_chat(&msgs, &echo选项(), &mut cb, None)
                .await
                .expect("网关调用应成功")
        };
        assert_eq!(out.text, "");
        assert!(deltas.is_empty());
        assert_eq!(out.finish_reason.as_deref(), Some("tool_calls"));
        let calls = out.tool_calls.expect("AiOutcome 应带 tool_calls");
        assert_eq!(calls[0]["function"]["arguments"], "{\"text\":\"hi\"}");
    }

    /// 回归：不带工具声明的纯聊天经网关，正文照旧、tool_calls 恒 None。
    #[tokio::test]
    async fn 网关纯聊天回归() {
        let resp = r#"{"choices":[{"message":{"role":"assistant","content":"你好"},"finish_reason":"stop"}]}"#;
        let (addr, captured) = 桩上游(resp.to_string(), "application/json");
        let node = 桩节点(addr, false, "plain").await;
        let msgs = vec![RichMessage::text("user", "在吗")];
        let mut sink = |_: &str| {};
        let out = node
            .gateway_chat(&msgs, &AiCallOptions::default(), &mut sink, None)
            .await
            .expect("网关调用应成功");
        assert_eq!(out.text, "你好");
        assert_eq!(out.tool_calls, None);
        let sent: serde_json::Value =
            serde_json::from_str(&captured.lock().unwrap()).expect("请求体应为 JSON");
        assert!(sent.get("tools").is_none());
    }
}

/// QA 277 转发取消全链：双节点环回接线（帧泵驱动 handle_frame），
/// 慢桩上游验证「请求方取消 → 宿主真停上游生成」；断开结算与等待
/// 超时各有专测；正常完成路径回归不变。
#[cfg(test)]
mod qa277_cancel_tests {
    use super::*;
    use std::io::{Read, Write};

    #[derive(Default)]
    struct 慢桩状态 {
        首片已发: bool,
        客户端已断开: bool,
    }

    /// 慢桩上游：回第一片 SSE 后停住，等客户端关闭连接（EOF）。
    fn 慢桩上游() -> (String, Arc<std::sync::Mutex<慢桩状态>>) {
        let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let port = listener.local_addr().unwrap().port();
        let state = Arc::new(std::sync::Mutex::new(慢桩状态::default()));
        let st = state.clone();
        std::thread::spawn(move || {
            let Ok((mut sock, _)) = listener.accept() else {
                return;
            };
            let mut buf: Vec<u8> = Vec::new();
            let mut tmp = [0u8; 4096];
            let mut header_end: Option<usize> = None;
            let mut content_length = 0usize;
            loop {
                let n = sock.read(&mut tmp).unwrap_or(0);
                if n == 0 {
                    break;
                }
                buf.extend_from_slice(&tmp[..n]);
                if header_end.is_none() {
                    if let Some(pos) = buf.windows(4).position(|w| w == b"\r\n\r\n") {
                        header_end = Some(pos + 4);
                        let head = String::from_utf8_lossy(&buf[..pos]).to_string();
                        for line in head.lines() {
                            if let Some((k, v)) = line.split_once(':') {
                                if k.trim().eq_ignore_ascii_case("content-length") {
                                    content_length = v.trim().parse().unwrap_or(0);
                                }
                            }
                        }
                    }
                }
                if let Some(he) = header_end {
                    if buf.len() >= he + content_length {
                        break;
                    }
                }
            }
            let chunk1 =
                "data: {\"choices\":[{\"delta\":{\"content\":\"第一\"},\"finish_reason\":null}]}\n\n";
            let head = format!(
                "HTTP/1.1 200 OK\r\ncontent-type: text/event-stream\r\ncontent-length: {}\r\nconnection: close\r\n\r\n",
                chunk1.len() + 4096
            );
            if sock.write_all(head.as_bytes()).is_err() {
                return;
            }
            if sock.write_all(chunk1.as_bytes()).is_err() {
                return;
            }
            let _ = sock.flush();
            st.lock().unwrap().首片已发 = true;
            let _ = sock.set_read_timeout(Some(std::time::Duration::from_secs(10)));
            let mut byte = [0u8; 1];
            // 只认 Ok(0) 为真 EOF（FF09-2）：读错误（超时/RST）
            // 不许冒充断开置位，否则窗口调整后会误判。
            match sock.read(&mut byte) {
                Ok(0) => {
                    st.lock().unwrap().客户端已断开 = true;
                }
                Ok(_) => {
                    // 客户端又发了字节（不该发生）：继续等一次 EOF
                    if matches!(sock.read(&mut byte), Ok(0)) {
                        st.lock().unwrap().客户端已断开 = true;
                    }
                }
                Err(_) => {}
            }
        });
        (format!("http://127.0.0.1:{port}"), state)
    }

    /// 快桩上游：完整 SSE 一次回完（正常完成回归用）。
    fn 快桩上游(正文: String) -> String {
        let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let port = listener.local_addr().unwrap().port();
        std::thread::spawn(move || {
            let Ok((mut sock, _)) = listener.accept() else {
                return;
            };
            let mut tmp = [0u8; 8192];
            let _ = sock.read(&mut tmp);
            let resp = format!(
                "HTTP/1.1 200 OK\r\ncontent-type: text/event-stream\r\ncontent-length: {}\r\nconnection: close\r\n\r\n{正文}",
                正文.len()
            );
            let _ = sock.write_all(resp.as_bytes());
            let _ = sock.flush();
        });
        format!("http://127.0.0.1:{port}")
    }

    /// 测试临时目录守卫（FF09-1）：目录名嵌进程号，靠建前清理
    /// 只能清同进程残留、跨运行（旧 pid）的目录永远无人清、越
    /// 积越多。守卫 Drop 时删目录；调用方照旧以 _hb/_base 之名
    /// 持有到测试结束即可。
    struct 临时目录(PathBuf);

    impl Drop for 临时目录 {
        fn drop(&mut self) {
            let _ = std::fs::remove_dir_all(&self.0);
        }
    }

    fn 临时节点(区分: &str) -> (Arc<Node>, 临时目录) {
        let base =
            std::env::temp_dir().join(format!("bl-qa277-test-{}-{}", 区分, std::process::id()));
        let _ = std::fs::remove_dir_all(&base);
        let node = Node::new(&base, "测试机").expect("建节点");
        (node, 临时目录(base))
    }

    fn 测试会话(
        conn: bluelink_transport::Conn,
        peer_id: &str,
        peer_name: &str,
        conv: &str,
    ) -> Arc<PeerSession> {
        Arc::new(PeerSession {
            conn: Arc::new(conn),
            peer: Device {
                device_id: peer_id.to_string(),
                name: peer_name.to_string(),
                code: "000000".to_string(),
                last_seen: 0,
            },
            conversation_id: conv.to_string(),
            last_inbound_ms: AtomicU64::new(0),
            peer_goodbye: AtomicBool::new(false),
            peer_app_version: String::new(),
            peer_relay_update: false,
            peer_relay_update_v2: false,
        })
    }

    /// 帧泵句柄组（FF09-3）：泵持 Arc<Node>/Arc<PeerSession> 自
    /// 循环，句柄丢了就只能等运行时销毁才散场。守卫 Drop 时
    /// abort 两条泵，生命周期归测试自己管。
    struct 泵组(Vec<tokio::task::JoinHandle<()>>);

    impl Drop for 泵组 {
        fn drop(&mut self) {
            for h in &self.0 {
                h.abort();
            }
        }
    }

    /// 接线资源守卫：泵组与两个节点的临时目录打包持有到测试
    /// 结束。目录守卫绝不能在接线函数返回时就 Drop——节点还
    /// 在用，数据目录被当场删掉会让落盘统计等读回为空。
    struct 接线守卫 {
        _泵组: 泵组,
        _目录: Vec<临时目录>,
    }

    /// 帧泵：把本端 conn 收到的帧喂给本节点分发（代行 recv_loop 的活）。
    fn 启动泵(node: Arc<Node>, session: Arc<PeerSession>) -> tokio::task::JoinHandle<()> {
        tokio::spawn(async move {
            while let Ok(f) = session.conn.recv().await {
                let _ = node.handle_frame(&session, f).await;
            }
        })
    }

    /// 双节点接线：请求方（无本机 AI 配置）↔ 宿主（带桩上游 + 转发许可）。
    async fn 接线双节点(
        宿主上游: String,
        区分: &str,
    ) -> (
        Arc<Node>,
        Arc<Node>,
        Arc<PeerSession>,
        Arc<PeerSession>,
        接线守卫,
    ) {
        let (host, host_dir) = 临时节点(&format!("{区分}-host"));
        host.set_ai_config(Some(bluelink_ai::AiConfig {
            base_url: 宿主上游,
            api_key: "k".into(),
            model: "m".into(),
            stream: true,
            ..Default::default()
        }))
        .await;
        host.storage.set_setting("ai_proxy_allow", "1").unwrap();
        let (req, req_dir) = 临时节点(&format!("{区分}-req"));
        let (conn_r, conn_h) = bluelink_transport::loopback_pair();
        let session_r = 测试会话(conn_r, "host-dev", "宿主机", "conv-r");
        let session_h = 测试会话(conn_h, "req-dev", "请求机", "conv-h");
        *req.peer.lock().await = Some(session_r.clone());
        *host.peer.lock().await = Some(session_h.clone());
        let 泵1 = 启动泵(req.clone(), session_r.clone());
        let 泵2 = 启动泵(host.clone(), session_h.clone());
        let 守卫 = 接线守卫 {
            _泵组: 泵组(vec![泵1, 泵2]),
            _目录: vec![host_dir, req_dir],
        };
        (req, host, session_r, session_h, 守卫)
    }

    async fn 等条件<F: Fn() -> bool>(f: F, 描述: &str) {
        let deadline = std::time::Instant::now() + std::time::Duration::from_secs(5);
        while !f() {
            assert!(std::time::Instant::now() < deadline, "5 秒内未等到：{描述}");
            tokio::time::sleep(std::time::Duration::from_millis(50)).await;
        }
    }

    /// 核心链：请求方收到首片后触发取消——网关调用以 Cancelled 立即
    /// 收尾、宿主侧上游连接被真关闭（桩读到 EOF）、两本注册表清干净。
    #[tokio::test]
    async fn 转发取消让宿主停生成() {
        let (addr, stub) = 慢桩上游();
        let (req, host, _sr, _sh, _守卫) = 接线双节点(addr, "取消").await;
        let token = CancelToken::new();
        let deltas = Arc::new(std::sync::Mutex::new(Vec::<String>::new()));
        let d2 = deltas.clone();
        let req2 = req.clone();
        let token2 = token.clone();
        let task = tokio::spawn(async move {
            let msgs = vec![RichMessage::text("user", "讲个长故事")];
            let mut cb = move |d: &str| {
                d2.lock().unwrap().push(d.to_string());
            };
            req2.gateway_chat(&msgs, &AiCallOptions::default(), &mut cb, Some(token2))
                .await
        });
        等条件(
            || !deltas.lock().unwrap().is_empty(),
            "请求方应先收到第一片增量",
        )
        .await;
        token.cancel();
        let out = tokio::time::timeout(std::time::Duration::from_secs(5), task)
            .await
            .expect("取消后 5 秒内网关调用必须收尾")
            .expect("任务不应 panic");
        let err = match out {
            Ok(_) => panic!("取消后应以错误收尾"),
            Err(e) => e,
        };
        assert!(
            matches!(err, ServiceError::Ai(bluelink_ai::AiError::Cancelled)),
            "应为 Cancelled，实际：{err}"
        );
        // 宿主真停：桩在 5 秒内读到连接 EOF（上游生成被中止）
        等条件(|| stub.lock().unwrap().客户端已断开, "宿主应关闭上游连接").await;
        // 两本账清干净：请求方等待者、宿主取消注册表都不得残留
        等条件(
            || {
                req.proxy_waiters
                    .try_lock()
                    .map(|m| m.is_empty())
                    .unwrap_or(false)
            },
            "请求方等待者应摘除",
        )
        .await;
        等条件(
            || {
                host.proxy_host_cancels
                    .try_lock()
                    .map(|m| m.is_empty())
                    .unwrap_or(false)
            },
            "宿主取消注册表应摘除",
        )
        .await;
    }

    /// 断开结算：对端永不回应时，结算一到等待立即以「连接已断开」
    /// 收尾——旧版此处无限期挂死。
    #[tokio::test]
    async fn 断开结算释放转发等待者() {
        let (req, _base) = 临时节点("结算");
        req.storage
            .create_conversation(&Conversation {
                id: "conv-r".to_string(),
                kind: ConversationKind::Peer,
                peer_device_id: Some("host-dev".to_string()),
                title: "宿主机".to_string(),
                draft: String::new(),
                last_read_id: None,
                created_at: 0,
            })
            .unwrap();
        let (conn_r, _conn_h) = bluelink_transport::loopback_pair();
        let session_r = 测试会话(conn_r, "host-dev", "宿主机", "conv-r");
        *req.peer.lock().await = Some(session_r.clone());
        let req2 = req.clone();
        let task = tokio::spawn(async move {
            let msgs = vec![RichMessage::text("user", "在吗")];
            let mut sink = |_: &str| {};
            req2.gateway_chat(&msgs, &AiCallOptions::default(), &mut sink, None)
                .await
        });
        等条件(
            || {
                req.proxy_waiters
                    .try_lock()
                    .map(|m| m.len() == 1)
                    .unwrap_or(false)
            },
            "等待者应已登记",
        )
        .await;
        req.settle_transfers_on_disconnect(&session_r).await;
        let out = tokio::time::timeout(std::time::Duration::from_secs(5), task)
            .await
            .expect("结算后 5 秒内等待必须收尾（不许挂死）")
            .expect("任务不应 panic");
        let err = match out {
            Ok(_) => panic!("断开应以错误收尾"),
            Err(e) => e,
        };
        assert!(
            err.to_string().contains("连接已断开"),
            "错误应指明连接已断开，实际：{err}"
        );
        assert!(req.proxy_waiters.lock().await.is_empty());
    }

    /// 等待总超时兜底：宿主活着但永不回 Done 时，等待按给定时限
    /// 收尾并摘除等待者（生产口径 600 秒，测试用 300 毫秒直调助手）。
    #[tokio::test]
    async fn 转发等待总超时兜底() {
        let (req, _base) = 临时节点("超时");
        let (conn_r, _conn_h) = bluelink_transport::loopback_pair();
        let session = 测试会话(conn_r, "host-dev", "宿主机", "conv-r");
        let (tx, mut rx) = tokio::sync::mpsc::channel::<ProxyRecv>(64);
        req.proxy_waiters
            .lock()
            .await
            .insert("rid-timeout".to_string(), tx);
        let started = std::time::Instant::now();
        let out = req
            .wait_proxy_reply(
                &session,
                "rid-timeout",
                &mut rx,
                None,
                None,
                None,
                std::time::Duration::from_millis(300),
            )
            .await;
        let elapsed = started.elapsed();
        let err = out.expect_err("超时应以错误收尾");
        assert!(
            err.to_string().contains("超时"),
            "错误应指明超时，实际：{err}"
        );
        assert!(elapsed >= std::time::Duration::from_millis(300));
        assert!(elapsed < std::time::Duration::from_secs(5));
        assert!(req.proxy_waiters.lock().await.is_empty());
    }

    /// 回归：正常转发一轮完整走完——正文、结束原因、宿主统计口径
    /// 与 QA 277 之前一致。
    #[tokio::test]
    async fn 转发正常完成回归() {
        let sse = concat!(
            "data: {\"choices\":[{\"delta\":{\"content\":\"你好\"},\"finish_reason\":null}]}\n\n",
            "data: {\"choices\":[{\"delta\":{\"content\":\"世界\"},\"finish_reason\":null}]}\n\n",
            "data: {\"choices\":[{\"delta\":{},\"finish_reason\":\"stop\"}]}\n\n",
            "data: [DONE]\n\n"
        );
        let addr = 快桩上游(sse.to_string());
        let (req, host, _sr, _sh, _守卫) = 接线双节点(addr, "回归").await;
        let msgs = vec![RichMessage::text("user", "在吗")];
        let mut sink = |_: &str| {};
        let out = req
            .gateway_chat(&msgs, &AiCallOptions::default(), &mut sink, None)
            .await
            .expect("正常转发应成功");
        assert_eq!(out.text, "你好世界");
        assert_eq!(out.finish_reason.as_deref(), Some("stop"));
        assert_eq!(out.tool_calls, None);
        assert_eq!(host.proxy_today_stats().0, 1, "宿主统计应计 1 次");
        assert!(req.proxy_waiters.lock().await.is_empty());
        assert!(host.proxy_host_cancels.lock().await.is_empty());
    }
}

/// QA 280 用量透传：桩上游回已知 usage，网关直连（流式/非流式）与
/// 蓝牙转发环回三条路都必须逐项原样带回 AiOutcome——此前管线不
/// 解析 usage，本地 API 用量只能字符数现编、流式恒 0。
#[cfg(test)]
mod qa280_usage_tests {
    use super::*;
    use std::io::{Read, Write};

    /// 一次性桩上游：读全请求后按给定正文回一次（同 qa276 桩口径）。
    fn 桩上游(响应正文: String, 内容类型: &str) -> String {
        let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let port = listener.local_addr().unwrap().port();
        let ctype = 内容类型.to_string();
        std::thread::spawn(move || {
            let Ok((mut sock, _)) = listener.accept() else {
                return;
            };
            let mut buf: Vec<u8> = Vec::new();
            let mut tmp = [0u8; 4096];
            let mut header_end: Option<usize> = None;
            let mut content_length = 0usize;
            loop {
                let n = sock.read(&mut tmp).unwrap_or(0);
                if n == 0 {
                    break;
                }
                buf.extend_from_slice(&tmp[..n]);
                if header_end.is_none() {
                    if let Some(pos) = buf.windows(4).position(|w| w == b"\r\n\r\n") {
                        header_end = Some(pos + 4);
                        let head = String::from_utf8_lossy(&buf[..pos]).to_string();
                        for line in head.lines() {
                            if let Some((k, v)) = line.split_once(':') {
                                if k.trim().eq_ignore_ascii_case("content-length") {
                                    content_length = v.trim().parse().unwrap_or(0);
                                }
                            }
                        }
                    }
                }
                if let Some(he) = header_end {
                    if buf.len() >= he + content_length {
                        break;
                    }
                }
            }
            let resp = format!(
                "HTTP/1.1 200 OK\r\ncontent-type: {ctype}\r\ncontent-length: {}\r\nconnection: close\r\n\r\n{响应正文}",
                响应正文.len()
            );
            let _ = sock.write_all(resp.as_bytes());
            let _ = sock.flush();
        });
        format!("http://127.0.0.1:{port}")
    }

    /// 带状态码的桩上游（QA 282 错误透传环回用）：回给定状态行与
    /// 正文，可附额外响应头（如 retry-after）。
    fn 桩上游状态(状态行: &str, 响应正文: String, 额外头: &str) -> String {
        let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let port = listener.local_addr().unwrap().port();
        let status = 状态行.to_string();
        let extra = 额外头.to_string();
        std::thread::spawn(move || {
            let Ok((mut sock, _)) = listener.accept() else {
                return;
            };
            let mut buf: Vec<u8> = Vec::new();
            let mut tmp = [0u8; 4096];
            let mut header_end: Option<usize> = None;
            let mut content_length = 0usize;
            loop {
                let n = sock.read(&mut tmp).unwrap_or(0);
                if n == 0 {
                    break;
                }
                buf.extend_from_slice(&tmp[..n]);
                if header_end.is_none() {
                    if let Some(pos) = buf.windows(4).position(|w| w == b"\r\n\r\n") {
                        header_end = Some(pos + 4);
                        let head = String::from_utf8_lossy(&buf[..pos]).to_string();
                        for line in head.lines() {
                            if let Some((k, v)) = line.split_once(':') {
                                if k.trim().eq_ignore_ascii_case("content-length") {
                                    content_length = v.trim().parse().unwrap_or(0);
                                }
                            }
                        }
                    }
                }
                if let Some(he) = header_end {
                    if buf.len() >= he + content_length {
                        break;
                    }
                }
            }
            let resp = format!(
                "HTTP/1.1 {status}\r\ncontent-type: application/json\r\ncontent-length: {}\r\n{extra}connection: close\r\n\r\n{响应正文}",
                响应正文.len()
            );
            let _ = sock.write_all(resp.as_bytes());
            let _ = sock.flush();
        });
        format!("http://127.0.0.1:{port}")
    }

    async fn 桩节点(地址: String, 流式: bool, 区分: &str) -> (Arc<Node>, PathBuf) {
        let base =
            std::env::temp_dir().join(format!("bl-qa280-test-{}-{}", 区分, std::process::id()));
        let _ = std::fs::remove_dir_all(&base);
        let node = Node::new(&base, "测试机").expect("建节点");
        node.set_ai_config(Some(bluelink_ai::AiConfig {
            base_url: 地址,
            api_key: "k".into(),
            model: "m".into(),
            stream: 流式,
            ..Default::default()
        }))
        .await;
        (node, base)
    }

    /// QA 282 起 AiUsage 带底稿字段、不再是 const 可构造的纯数值
    /// 结构：已知用量统一经 parse 从上游形态 JSON 构造。
    fn 已知用量() -> bluelink_ai::AiUsage {
        bluelink_ai::AiUsage::parse(&serde_json::json!({
            "prompt_tokens": 432, "completion_tokens": 21, "total_tokens": 453
        }))
        .expect("已知用量应可解析")
    }

    /// 非流式直连：响应体 usage 逐项带回。
    #[tokio::test]
    async fn 网关非流式带回真实用量() {
        let resp = r#"{"choices":[{"message":{"role":"assistant","content":"你好"},"finish_reason":"stop"}],"usage":{"prompt_tokens":432,"completion_tokens":21,"total_tokens":453}}"#;
        let addr = 桩上游(resp.to_string(), "application/json");
        let (node, _base) = 桩节点(addr, false, "once").await;
        let msgs = vec![RichMessage::text("user", "在吗")];
        let mut sink = |_: &str| {};
        let out = node
            .gateway_chat(&msgs, &AiCallOptions::default(), &mut sink, None)
            .await
            .expect("网关调用应成功");
        assert_eq!(out.text, "你好");
        assert_eq!(out.usage, Some(已知用量()));
    }

    /// 流式直连：末尾 usage 分片逐项带回。
    #[tokio::test]
    async fn 网关流式带回真实用量() {
        let sse = concat!(
            "data: {\"choices\":[{\"delta\":{\"content\":\"你好\"},\"finish_reason\":null}]}\n\n",
            "data: {\"choices\":[{\"delta\":{},\"finish_reason\":\"stop\"}]}\n\n",
            "data: {\"choices\":[],\"usage\":{\"prompt_tokens\":432,\"completion_tokens\":21,\"total_tokens\":453}}\n\n",
            "data: [DONE]\n\n"
        );
        let addr = 桩上游(sse.to_string(), "text/event-stream");
        let (node, _base) = 桩节点(addr, true, "stream").await;
        let msgs = vec![RichMessage::text("user", "在吗")];
        let mut sink = |_: &str| {};
        let out = node
            .gateway_chat(&msgs, &AiCallOptions::default(), &mut sink, None)
            .await
            .expect("网关调用应成功");
        assert_eq!(out.text, "你好");
        assert_eq!(out.usage, Some(已知用量()));
    }

    // ---- 转发环回：接线脚手架同 qa277 口径（泵驱动 handle_frame） ----

    struct 接线守卫 {
        _泵组: Vec<tokio::task::JoinHandle<()>>,
        _目录: Vec<PathBuf>,
    }

    impl Drop for 接线守卫 {
        fn drop(&mut self) {
            for h in &self._泵组 {
                h.abort();
            }
            for d in &self._目录 {
                let _ = std::fs::remove_dir_all(d);
            }
        }
    }

    fn 测试会话(
        conn: bluelink_transport::Conn,
        peer_id: &str,
        peer_name: &str,
        conv: &str,
    ) -> Arc<PeerSession> {
        Arc::new(PeerSession {
            conn: Arc::new(conn),
            peer: Device {
                device_id: peer_id.to_string(),
                name: peer_name.to_string(),
                code: "000000".to_string(),
                last_seen: 0,
            },
            conversation_id: conv.to_string(),
            last_inbound_ms: AtomicU64::new(0),
            peer_goodbye: AtomicBool::new(false),
            peer_app_version: String::new(),
            peer_relay_update: false,
            peer_relay_update_v2: false,
        })
    }

    /// 转发：宿主上游回带 usage 的 SSE，请求方经 AiProxyDone 必须
    /// 逐项拿到同一组真值（帧内 JSON → 结构化解析一环不许丢）。
    #[tokio::test]
    async fn 转发环回带回真实用量() {
        let sse = concat!(
            "data: {\"choices\":[{\"delta\":{\"content\":\"你好\"},\"finish_reason\":null}]}\n\n",
            "data: {\"choices\":[{\"delta\":{},\"finish_reason\":\"stop\"}]}\n\n",
            "data: {\"choices\":[],\"usage\":{\"prompt_tokens\":432,\"completion_tokens\":21,\"total_tokens\":453}}\n\n",
            "data: [DONE]\n\n"
        );
        let addr = 桩上游(sse.to_string(), "text/event-stream");
        let (host, host_dir) = 桩节点(addr, true, "fwd-host").await;
        host.storage.set_setting("ai_proxy_allow", "1").unwrap();
        let (req, req_dir) = 桩节点(String::new(), true, "fwd-req").await;
        // 请求方不配本机 AI（空地址即未就绪），强制走转发
        req.set_ai_config(None).await;
        let (conn_r, conn_h) = bluelink_transport::loopback_pair();
        let session_r = 测试会话(conn_r, "host-dev", "宿主机", "conv-r");
        let session_h = 测试会话(conn_h, "req-dev", "请求机", "conv-h");
        *req.peer.lock().await = Some(session_r.clone());
        *host.peer.lock().await = Some(session_h.clone());
        let 泵1 = {
            let (n, s) = (req.clone(), session_r.clone());
            tokio::spawn(async move {
                while let Ok(f) = s.conn.recv().await {
                    let _ = n.handle_frame(&s, f).await;
                }
            })
        };
        let 泵2 = {
            let (n, s) = (host.clone(), session_h.clone());
            tokio::spawn(async move {
                while let Ok(f) = s.conn.recv().await {
                    let _ = n.handle_frame(&s, f).await;
                }
            })
        };
        let _守卫 = 接线守卫 {
            _泵组: vec![泵1, 泵2],
            _目录: vec![host_dir, req_dir],
        };
        let msgs = vec![RichMessage::text("user", "在吗")];
        let mut sink = |_: &str| {};
        let out = req
            .gateway_chat(&msgs, &AiCallOptions::default(), &mut sink, None)
            .await
            .expect("转发调用应成功");
        assert_eq!(out.text, "你好");
        assert_eq!(out.usage, Some(已知用量()), "转发路径用量必须逐项一致");
    }

    /// QA 281 转发：宿主上游回带 DeepSeek 形态缓存命中的 SSE，
    /// 请求方经 AiProxyDone 必须把命中数逐项带回（帧内 JSON 走
    /// OpenAI 标准形态中转，解析端两家形态都认，一环不许丢）。
    #[tokio::test]
    async fn 转发环回带回缓存命中() {
        let sse = concat!(
            "data: {\"choices\":[{\"delta\":{\"content\":\"你好\"},\"finish_reason\":null}]}\n\n",
            "data: {\"choices\":[{\"delta\":{},\"finish_reason\":\"stop\"}]}\n\n",
            "data: {\"choices\":[],\"usage\":{\"prompt_tokens\":432,\"completion_tokens\":21,\"total_tokens\":453,\"prompt_cache_hit_tokens\":384,\"prompt_cache_miss_tokens\":48}}\n\n",
            "data: [DONE]\n\n"
        );
        let addr = 桩上游(sse.to_string(), "text/event-stream");
        let (host, host_dir) = 桩节点(addr, true, "fwd-host-c").await;
        host.storage.set_setting("ai_proxy_allow", "1").unwrap();
        let (req, req_dir) = 桩节点(String::new(), true, "fwd-req-c").await;
        // 请求方不配本机 AI（空地址即未就绪），强制走转发
        req.set_ai_config(None).await;
        let (conn_r, conn_h) = bluelink_transport::loopback_pair();
        let session_r = 测试会话(conn_r, "host-dev", "宿主机", "conv-r");
        let session_h = 测试会话(conn_h, "req-dev", "请求机", "conv-h");
        *req.peer.lock().await = Some(session_r.clone());
        *host.peer.lock().await = Some(session_h.clone());
        let 泵1 = {
            let (n, s) = (req.clone(), session_r.clone());
            tokio::spawn(async move {
                while let Ok(f) = s.conn.recv().await {
                    let _ = n.handle_frame(&s, f).await;
                }
            })
        };
        let 泵2 = {
            let (n, s) = (host.clone(), session_h.clone());
            tokio::spawn(async move {
                while let Ok(f) = s.conn.recv().await {
                    let _ = n.handle_frame(&s, f).await;
                }
            })
        };
        let _守卫 = 接线守卫 {
            _泵组: vec![泵1, 泵2],
            _目录: vec![host_dir, req_dir],
        };
        let msgs = vec![RichMessage::text("user", "在吗")];
        let mut sink = |_: &str| {};
        let out = req
            .gateway_chat(&msgs, &AiCallOptions::default(), &mut sink, None)
            .await
            .expect("转发调用应成功");
        assert_eq!(out.text, "你好");
        // QA 282 起 AiUsage 带底稿：宿主出口 JSON 成为请求方底稿，
        // 结构直比不再成立——按出口形态逐项对账（标准三项 + 命中数
        // + DeepSeek 原生 hit/miss 字段经两跳仍在）
        let u = out.usage.expect("应带回用量");
        assert_eq!(u.prompt_tokens, 432);
        assert_eq!(u.completion_tokens, 21);
        assert_eq!(u.total_tokens, 453);
        assert_eq!(u.cached_tokens, Some(384), "转发路径缓存命中必须逐项一致");
        let j = u.to_json();
        assert_eq!(j["prompt_tokens_details"]["cached_tokens"], 384);
        assert_eq!(j["prompt_cache_hit_tokens"], 384);
        assert_eq!(j["prompt_cache_miss_tokens"], 48);
    }

    /// QA 282 转发环回：宿主上游回带思考正文与响应元信息的 SSE，
    /// 请求方必须经分片帧把思考增量、响应 id 与实际模型逐项带回
    /// （A2/A7/A9 的蓝牙一跳对账）。
    #[tokio::test]
    async fn 转发环回带回思考与元信息() {
        let sse = concat!(
            "data: {\"id\":\"chatcmpl-lb1\",\"model\":\"deepseek-reasoner\",\"system_fingerprint\":\"fp_lb\",\"choices\":[{\"delta\":{\"reasoning_content\":\"先想\"},\"finish_reason\":null}]}\n\n",
            "data: {\"id\":\"chatcmpl-lb1\",\"model\":\"deepseek-reasoner\",\"system_fingerprint\":\"fp_lb\",\"choices\":[{\"delta\":{\"reasoning_content\":\"再想\",\"content\":\"答\"},\"finish_reason\":null}]}\n\n",
            "data: {\"id\":\"chatcmpl-lb1\",\"model\":\"deepseek-reasoner\",\"system_fingerprint\":\"fp_lb\",\"choices\":[{\"delta\":{},\"finish_reason\":\"stop\"}]}\n\n",
            "data: {\"choices\":[],\"usage\":{\"prompt_tokens\":10,\"completion_tokens\":5,\"total_tokens\":15}}\n\n",
            "data: [DONE]\n\n"
        );
        let addr = 桩上游(sse.to_string(), "text/event-stream");
        let (host, host_dir) = 桩节点(addr, true, "fwd-host-r").await;
        host.storage.set_setting("ai_proxy_allow", "1").unwrap();
        let (req, req_dir) = 桩节点(String::new(), true, "fwd-req-r").await;
        req.set_ai_config(None).await;
        let (conn_r, conn_h) = bluelink_transport::loopback_pair();
        let session_r = 测试会话(conn_r, "host-dev", "宿主机", "conv-r");
        let session_h = 测试会话(conn_h, "req-dev", "请求机", "conv-h");
        *req.peer.lock().await = Some(session_r.clone());
        *host.peer.lock().await = Some(session_h.clone());
        let 泵1 = {
            let (n, s) = (req.clone(), session_r.clone());
            tokio::spawn(async move {
                while let Ok(f) = s.conn.recv().await {
                    let _ = n.handle_frame(&s, f).await;
                }
            })
        };
        let 泵2 = {
            let (n, s) = (host.clone(), session_h.clone());
            tokio::spawn(async move {
                while let Ok(f) = s.conn.recv().await {
                    let _ = n.handle_frame(&s, f).await;
                }
            })
        };
        let _守卫 = 接线守卫 {
            _泵组: vec![泵1, 泵2],
            _目录: vec![host_dir, req_dir],
        };
        let msgs = vec![RichMessage::text("user", "想一想")];
        let mut events: Vec<AiStreamEvent> = Vec::new();
        let mut sink = |ev: AiStreamEvent| events.push(ev);
        let out = req
            .gateway_chat_events(&msgs, &AiCallOptions::default(), &mut sink, None)
            .await
            .expect("转发调用应成功");
        assert_eq!(out.text, "答");
        assert_eq!(out.reasoning, "先想再想");
        assert_eq!(out.id.as_deref(), Some("chatcmpl-lb1"));
        assert_eq!(out.model.as_deref(), Some("deepseek-reasoner"));
        assert_eq!(out.system_fingerprint.as_deref(), Some("fp_lb"));
        // 事件侧：思考增量两片、Meta 至少一片、正文一片
        let reasoning_events = events
            .iter()
            .filter(|e| matches!(e, AiStreamEvent::Reasoning(_)))
            .count();
        assert_eq!(reasoning_events, 2, "思考增量应逐片到达请求方");
        assert!(events
            .iter()
            .any(|e| matches!(e, AiStreamEvent::Meta { id: Some(i), .. } if i == "chatcmpl-lb1")));
    }

    /// QA 282 转发环回：宿主上游回 401 JSON 错误，请求方必须拿到
    /// UpstreamRaw 重建（状态码与错误正文逐项一致），而不是被压
    /// 成一句文案（A3 的蓝牙一跳对账）。
    #[tokio::test]
    async fn 转发环回带回上游错误原样() {
        let body = r#"{"error":{"message":"Authentication Fails","type":"authentication_error","param":null,"code":"invalid_request_error"}}"#;
        let addr = 桩上游状态("401 Unauthorized", body.to_string(), "");
        let (host, host_dir) = 桩节点(addr, true, "fwd-host-e").await;
        host.storage.set_setting("ai_proxy_allow", "1").unwrap();
        let (req, req_dir) = 桩节点(String::new(), true, "fwd-req-e").await;
        req.set_ai_config(None).await;
        let (conn_r, conn_h) = bluelink_transport::loopback_pair();
        let session_r = 测试会话(conn_r, "host-dev", "宿主机", "conv-r");
        let session_h = 测试会话(conn_h, "req-dev", "请求机", "conv-h");
        *req.peer.lock().await = Some(session_r.clone());
        *host.peer.lock().await = Some(session_h.clone());
        let 泵1 = {
            let (n, s) = (req.clone(), session_r.clone());
            tokio::spawn(async move {
                while let Ok(f) = s.conn.recv().await {
                    let _ = n.handle_frame(&s, f).await;
                }
            })
        };
        let 泵2 = {
            let (n, s) = (host.clone(), session_h.clone());
            tokio::spawn(async move {
                while let Ok(f) = s.conn.recv().await {
                    let _ = n.handle_frame(&s, f).await;
                }
            })
        };
        let _守卫 = 接线守卫 {
            _泵组: vec![泵1, 泵2],
            _目录: vec![host_dir, req_dir],
        };
        let msgs = vec![RichMessage::text("user", "在吗")];
        let mut sink = |_: &str| {};
        let err = req
            .gateway_chat(&msgs, &AiCallOptions::default(), &mut sink, None)
            .await
            .expect_err("上游 401 应以错误收尾");
        match err {
            ServiceError::Ai(bluelink_ai::AiError::UpstreamRaw {
                status,
                body: b,
                retry_after,
            }) => {
                assert_eq!(status, 401);
                assert_eq!(b, body, "错误正文必须逐字节一致");
                assert_eq!(retry_after, None);
            }
            other => panic!("应为 UpstreamRaw 重建，实际：{other}"),
        }
    }

    // ---- QA 283 编码/边界专项：蓝牙转发环回多字节 ----

    /// QA 283 切片连接对：两条 Conn 之间加一对中间泵，字节流按
    /// 固定大小切片逐片转发（模拟协议切片按字节切分、切口落在
    /// 多字节字符中间），返回请求方与宿主方 Conn。
    fn qa283切片连接对(切片: usize) -> (bluelink_transport::Conn, bluelink_transport::Conn) {
        use tokio::io::{AsyncReadExt, AsyncWriteExt};
        let (a_io, x1) = tokio::io::duplex(256 * 1024);
        let (b_io, x2) = tokio::io::duplex(256 * 1024);
        tokio::spawn(async move {
            let (mut r1, mut w1) = tokio::io::split(x1);
            let (mut r2, mut w2) = tokio::io::split(x2);
            let p1 = async move {
                let mut buf = vec![0u8; 切片];
                loop {
                    let n = r1.read(&mut buf).await.unwrap_or(0);
                    if n == 0 || w2.write_all(&buf[..n]).await.is_err() {
                        break;
                    }
                    let _ = w2.flush().await;
                }
            };
            let p2 = async move {
                let mut buf = vec![0u8; 切片];
                loop {
                    let n = r2.read(&mut buf).await.unwrap_or(0);
                    if n == 0 || w1.write_all(&buf[..n]).await.is_err() {
                        break;
                    }
                    let _ = w1.flush().await;
                }
            };
            tokio::join!(p1, p2);
        });
        (
            bluelink_transport::Conn::new(a_io, "qa283-a".into()),
            bluelink_transport::Conn::new(b_io, "qa283-b".into()),
        )
    }

    /// QA 283 转发环回共用断言：组装一对已接线的双节点（宿主带
    /// 桩上游 SSE、请求方无本机配置强制走转发），跑一次网关事件
    /// 调用，逐项对账正文/思考/工具参数并验 U+FFFD 为 0。
    async fn qa283跑转发环回(
        sse: String,
        区分: &str,
        切片: Option<usize>,
        期望正文: String,
        期望思考: &str,
        期望参数: &str,
    ) {
        let addr = 桩上游(sse, "text/event-stream");
        let (host, host_dir) = 桩节点(addr, true, &format!("{区分}-host")).await;
        host.storage.set_setting("ai_proxy_allow", "1").unwrap();
        let (req, req_dir) = 桩节点(String::new(), true, &format!("{区分}-req")).await;
        req.set_ai_config(None).await;
        let (conn_r, conn_h) = match 切片 {
            Some(n) => qa283切片连接对(n),
            None => bluelink_transport::loopback_pair(),
        };
        let session_r = 测试会话(conn_r, "host-dev", "宿主机", "conv-r");
        let session_h = 测试会话(conn_h, "req-dev", "请求机", "conv-h");
        *req.peer.lock().await = Some(session_r.clone());
        *host.peer.lock().await = Some(session_h.clone());
        let 泵1 = {
            let (n, s) = (req.clone(), session_r.clone());
            tokio::spawn(async move {
                while let Ok(f) = s.conn.recv().await {
                    let _ = n.handle_frame(&s, f).await;
                }
            })
        };
        let 泵2 = {
            let (n, s) = (host.clone(), session_h.clone());
            tokio::spawn(async move {
                while let Ok(f) = s.conn.recv().await {
                    let _ = n.handle_frame(&s, f).await;
                }
            })
        };
        let _守卫 = 接线守卫 {
            _泵组: vec![泵1, 泵2],
            _目录: vec![host_dir, req_dir],
        };
        let msgs = vec![RichMessage::text("user", "问题汉🙂🚀请查")];
        let mut events: Vec<AiStreamEvent> = Vec::new();
        let mut sink = |ev: AiStreamEvent| events.push(ev);
        let out = req
            .gateway_chat_events(&msgs, &AiCallOptions::default(), &mut sink, None)
            .await
            .expect("QA 283 转发调用应成功");
        assert_eq!(out.text, 期望正文, "转发正文不一致");
        assert_eq!(out.reasoning, 期望思考, "转发思考不一致");
        let calls = out.tool_calls.expect("转发应带回工具调用");
        let got_args = calls[0]["function"]["arguments"]
            .as_str()
            .expect("arguments 应为字符串");
        assert_eq!(got_args, 期望参数, "转发工具参数不一致");
        // 事件侧拼接同样逐字一致
        let ev_text: String = events
            .iter()
            .filter_map(|e| match e {
                AiStreamEvent::Text(t) => Some(t.clone()),
                _ => None,
            })
            .collect();
        let ev_reasoning: String = events
            .iter()
            .filter_map(|e| match e {
                AiStreamEvent::Reasoning(r) => Some(r.clone()),
                _ => None,
            })
            .collect();
        assert_eq!(ev_text, 期望正文, "转发事件正文不一致");
        assert_eq!(ev_reasoning, 期望思考, "转发事件思考不一致");
        for s in [&out.text, &out.reasoning, got_args, &ev_text, &ev_reasoning] {
            assert!(!s.contains('\u{FFFD}'), "转发路径出现替换符 U+FFFD：{s}");
        }
    }

    fn qa283转发sse(正文: &str, 思考: &str, 参数: &str) -> String {
        // 正文/思考各拆两片 SSE 增量、工具参数拆两片分片，逼拼装层跨片工作
        let 正文切 = 正文
            .char_indices()
            .nth(2)
            .map(|(i, _)| i)
            .unwrap_or(正文.len());
        let 思考切 = 思考
            .char_indices()
            .nth(2)
            .map(|(i, _)| i)
            .unwrap_or(思考.len());
        let 参数切 = 参数
            .char_indices()
            .nth(9)
            .map(|(i, _)| i)
            .unwrap_or(参数.len());
        let line = |delta: serde_json::Value, finish: serde_json::Value| serde_json::json!({"choices":[{"delta":delta,"finish_reason":finish}]});
        let mut sse = String::new();
        for v in [
            line(
                serde_json::json!({"reasoning_content":&思考[..思考切]}),
                serde_json::Value::Null,
            ),
            line(
                serde_json::json!({"reasoning_content":&思考[思考切..],"content":&正文[..正文切],"tool_calls":[{"index":0,"id":"call_1","type":"function","function":{"name":"echo","arguments":&参数[..参数切]}}]}),
                serde_json::Value::Null,
            ),
            line(
                serde_json::json!({"content":&正文[正文切..],"tool_calls":[{"index":0,"function":{"arguments":&参数[参数切..]}}]}),
                serde_json::Value::Null,
            ),
            line(serde_json::json!({}), serde_json::json!("tool_calls")),
        ] {
            sse.push_str(&format!("data: {v}\n\n"));
        }
        sse.push_str("data: [DONE]\n\n");
        sse
    }

    /// QA 283 转发环回（直通环回）：多字节正文/思考/工具参数经
    /// AiProxyChunk 与 AiProxyDone 两帧往返，接收侧出口逐字节
    /// 一致、U+FFFD 为 0。
    #[tokio::test]
    async fn qa283_转发环回多字节不乱码() {
        let 参数 = "{\"text\":\"汉🙂\\\"引\\\"\\\\径\\n行\"}";
        qa283跑转发环回(
            qa283转发sse("正文汉🙂🚀mix答", "思考🧠汉长推导", 参数),
            "qa283fwd",
            None,
            "正文汉🙂🚀mix答".to_string(),
            "思考🧠汉长推导",
            参数,
        )
        .await;
    }

    /// QA 283 转发环回（512 字节切片变体）：连接字节流被中间泵
    /// 按 512 字节切片逐片转发（长正文使 AiProxyChunk 帧 >512
    /// 字节、切口落在多字节字符中间），结果仍逐字节一致、
    /// U+FFFD 为 0。
    #[tokio::test]
    async fn qa283_转发环回512切片多字节不乱码() {
        let 参数 = "{\"text\":\"汉🙂\\\"引\\\"\\\\径\\n行\"}";
        let 正文 = "长正文汉🙂🚀段".repeat(60);
        qa283跑转发环回(
            qa283转发sse(&正文, "思考🧠汉长推导", 参数),
            "qa283fwd512",
            Some(512),
            正文,
            "思考🧠汉长推导",
            参数,
        )
        .await;
    }
}

#[cfg(test)]
mod p0_1_path_tests {
    use super::*;

    fn temp_node(name: &str) -> (Arc<Node>, PathBuf) {
        let base =
            std::env::temp_dir().join(format!("bl-p01-test-{}-{}", name, std::process::id()));
        let _ = std::fs::remove_dir_all(&base);
        let node = Node::new(&base, "测试机").expect("建节点");
        node.storage
            .create_conversation(&Conversation {
                id: "conv-t".to_string(),
                kind: ConversationKind::Peer,
                peer_device_id: Some("peer-dev".to_string()),
                title: "对端".to_string(),
                draft: String::new(),
                last_read_id: None,
                created_at: 0,
            })
            .unwrap();
        (node, base)
    }

    fn test_session() -> (Arc<PeerSession>, bluelink_transport::Conn) {
        let (conn, peer_conn) = bluelink_transport::loopback_pair();
        let session = Arc::new(PeerSession {
            conn: Arc::new(conn),
            peer: Device {
                device_id: "peer-dev".to_string(),
                name: "对端".to_string(),
                code: "000000".to_string(),
                last_seen: 0,
            },
            conversation_id: "conv-t".to_string(),
            last_inbound_ms: AtomicU64::new(0),
            peer_goodbye: AtomicBool::new(false),
            peer_app_version: String::new(),
            peer_relay_update: false,
            peer_relay_update_v2: false,
        });
        (session, peer_conn)
    }

    /// 对端回的拒收帧：先 FileCancel、再 FileAccept（已全收），
    /// 与整组已取消的拒收舞步一致。
    async fn expect_reject(peer_conn: &mut bluelink_transport::Conn) {
        let frame = peer_conn.recv().await.expect("应收到拒收帧");
        assert!(matches!(frame, Frame::Control(Control::FileCancel { .. })));
        let frame = peer_conn.recv().await.expect("应收到已全收确认");
        assert!(matches!(frame, Frame::Control(Control::FileAccept { .. })));
    }

    #[test]
    fn 传输id只认安全字符() {
        // 本机派生格式（derive_transfer_id 产出，36 位 UUID 形）
        assert!(is_safe_transfer_id("a1b2c3d4-e5f6-7890-abcd-ef1234567890"));
        assert!(is_safe_transfer_id("abc-DEF_123"));
        assert!(is_safe_transfer_id(&"a".repeat(128)));
        assert!(!is_safe_transfer_id(""));
        assert!(!is_safe_transfer_id("../escape"));
        assert!(!is_safe_transfer_id("..\\escape"));
        assert!(!is_safe_transfer_id("a/b"));
        assert!(!is_safe_transfer_id("a b"));
        assert!(!is_safe_transfer_id("a.b"));
        assert!(!is_safe_transfer_id(&"a".repeat(129)));
    }

    #[test]
    fn 文件名只留末段穿越全拦() {
        assert_eq!(
            sanitize_received_filename("../../evil.exe").unwrap(),
            "evil.exe"
        );
        assert_eq!(
            sanitize_received_filename("C:\\Windows\\System32\\a.dll").unwrap(),
            "a.dll"
        );
        assert_eq!(sanitize_received_filename("/etc/passwd").unwrap(), "passwd");
        assert_eq!(
            sanitize_received_filename("dir/sub/报告 2026.tar.gz").unwrap(),
            "报告 2026.tar.gz"
        );
        assert_eq!(
            sanitize_received_filename("报告 2026.tar.gz").unwrap(),
            "报告 2026.tar.gz"
        );
        assert_eq!(
            sanitize_received_filename("a b c.txt").unwrap(),
            "a b c.txt"
        );
        assert!(sanitize_received_filename("..").is_err());
        assert!(sanitize_received_filename(".").is_err());
        assert!(sanitize_received_filename("").is_err());
        assert!(sanitize_received_filename("   ").is_err());
        assert!(sanitize_received_filename("../").is_err());
        assert!(sanitize_received_filename("..\\").is_err());
    }

    #[test]
    fn windows保留设备名加前缀() {
        assert_eq!(sanitize_received_filename("CON").unwrap(), "_CON");
        assert_eq!(sanitize_received_filename("con.txt").unwrap(), "_con.txt");
        assert_eq!(sanitize_received_filename("NUL").unwrap(), "_NUL");
        assert_eq!(sanitize_received_filename("com1").unwrap(), "_com1");
        assert_eq!(sanitize_received_filename("LPT9.dat").unwrap(), "_LPT9.dat");
        // 非保留名不动（词干不等于保留名）
        assert_eq!(
            sanitize_received_filename("CONCERT.mp3").unwrap(),
            "CONCERT.mp3"
        );
        assert_eq!(sanitize_received_filename("mycon").unwrap(), "mycon");
    }

    #[tokio::test]
    async fn 恶意传输id不落盘() {
        let (node, base) = temp_node("恶意id");
        let (session, mut peer_conn) = test_session();
        node.on_file_offer(
            &session,
            "../../escape".to_string(),
            "m1".to_string(),
            "a.txt".to_string(),
            4,
            "sha".to_string(),
            None,
            None,
            false,
        )
        .await
        .expect("拒收不应报错");
        // 接收账未建
        assert!(!node.recv_files.lock().await.contains_key("../../escape"));
        // 目录外无文件：修前这里会在 base 下生成 escape.part
        assert!(!base.join("escape.part").exists());
        assert!(!base.join("downloads").join("escape.part").exists());
        // 对端收到拒收舞步（FileCancel + 已全收 FileAccept）
        expect_reject(&mut peer_conn).await;
        let _ = std::fs::remove_dir_all(&base);
    }

    #[tokio::test]
    async fn 恶意文件名只留末段落盘不越界() {
        let (node, base) = temp_node("恶意名");
        let (session, _peer_conn) = test_session();
        node.on_file_offer(
            &session,
            "tid-1".to_string(),
            "m1".to_string(),
            "../../evil.exe".to_string(),
            4,
            "sha".to_string(),
            None,
            None,
            false,
        )
        .await
        .expect("净化后应正常接收");
        // 接收账里存的是净化后的名字，.part 在接收目录内
        let guard = node.recv_files.lock().await;
        let st = guard.get("tid-1").expect("接收账已建");
        assert_eq!(st.name, "evil.exe");
        assert!(st.part_path.starts_with(node.download_dir()));
        assert!(!base.join("evil.exe").exists());
        drop(guard);
        let _ = std::fs::remove_dir_all(&base);
    }

    #[tokio::test]
    async fn 无名可取的文件名直接拒收() {
        let (node, base) = temp_node("无名");
        let (session, mut peer_conn) = test_session();
        node.on_file_offer(
            &session,
            "tid-2".to_string(),
            "m1".to_string(),
            "..".to_string(),
            4,
            "sha".to_string(),
            None,
            None,
            false,
        )
        .await
        .expect("拒收不应报错");
        assert!(!node.recv_files.lock().await.contains_key("tid-2"));
        assert!(!base.join("downloads").join("tid-2.part").exists());
        expect_reject(&mut peer_conn).await;
        let _ = std::fs::remove_dir_all(&base);
    }

    #[tokio::test]
    async fn 合法中文名正常落盘() {
        let (node, base) = temp_node("中文名");
        let (session, _peer_conn) = test_session();
        let data: &[u8] = b"hello bluelink";
        let mut hasher = Sha256::new();
        hasher.update(data);
        let sha = format!("{:x}", hasher.finalize());
        let name = "报告 2026.tar.gz";
        node.on_file_offer(
            &session,
            "tid-ok".to_string(),
            "m1".to_string(),
            name.to_string(),
            data.len() as u64,
            sha,
            None,
            None,
            false,
        )
        .await
        .expect("要约");
        node.on_file_chunk(
            &session,
            FileChunk {
                transfer_id: "tid-ok".to_string(),
                offset: 0,
                compression: COMP_NONE,
                data: data.to_vec(),
            },
        )
        .await
        .expect("分片");
        node.on_file_done(&session, "tid-ok".to_string(), None)
            .await
            .expect("收尾");
        // 落在接收目录下按日分夹，内容一致
        let landed = node
            .download_dir()
            .join(receive_date_dir_name(now_ms()))
            .join(name);
        assert!(landed.exists(), "中文名文件应落盘：{}", landed.display());
        assert_eq!(std::fs::read(&landed).unwrap(), data);
        let _ = std::fs::remove_dir_all(&base);
    }

    // --- P1-4：set_len 上限（MAX_RECV_FILE_SIZE = 10GB）---

    #[test]
    fn 文件大小上限边界() {
        assert!(is_acceptable_file_size(0));
        assert!(is_acceptable_file_size(4));
        assert!(is_acceptable_file_size(MAX_RECV_FILE_SIZE - 1));
        assert!(is_acceptable_file_size(MAX_RECV_FILE_SIZE));
        assert!(!is_acceptable_file_size(MAX_RECV_FILE_SIZE + 1));
        assert!(!is_acceptable_file_size(5 * 1024 * 1024 * 1024 * 1024));
        assert!(!is_acceptable_file_size(u64::MAX));
    }

    #[tokio::test]
    async fn 谎报5tb文件要约拒收不落盘() {
        let (node, base) = temp_node("谎报大");
        let (session, mut peer_conn) = test_session();
        node.on_file_offer(
            &session,
            "tid-big".to_string(),
            "m1".to_string(),
            "movie.mkv".to_string(),
            5 * 1024 * 1024 * 1024 * 1024,
            "sha".to_string(),
            None,
            None,
            false,
        )
        .await
        .expect("拒收不应报错");
        // 接收账未建、.part 未落盘
        assert!(!node.recv_files.lock().await.contains_key("tid-big"));
        assert!(!node.download_dir().join("tid-big.part").exists());
        // 对端收到拒收舞步（FileCancel + 已全收 FileAccept）
        expect_reject(&mut peer_conn).await;
        let _ = std::fs::remove_dir_all(&base);
    }

    #[tokio::test]
    async fn 上限整10gb文件正常接收() {
        let (node, base) = temp_node("上限整");
        let (session, _peer_conn) = test_session();
        node.on_file_offer(
            &session,
            "tid-max".to_string(),
            "m1".to_string(),
            "big.bin".to_string(),
            MAX_RECV_FILE_SIZE,
            "sha".to_string(),
            None,
            None,
            false,
        )
        .await
        .expect("上限内应正常接收");
        // 接收账已建、.part 已预占（稀疏文件，不实际占块）
        let guard = node.recv_files.lock().await;
        let st = guard.get("tid-max").expect("接收账已建");
        assert_eq!(st.total, MAX_RECV_FILE_SIZE);
        assert!(st.part_path.exists());
        assert_eq!(
            std::fs::metadata(&st.part_path).unwrap().len(),
            MAX_RECV_FILE_SIZE
        );
        drop(guard);
        let _ = std::fs::remove_dir_all(&base);
    }

    #[tokio::test]
    async fn 超大更新包要约同样拒收() {
        // 上限在 id/名校验后、组清单落库前统一检查，更新包不例外
        // （官方包远小于上限，正常更新不受影响）。
        let (node, base) = temp_node("超大包");
        let (session, mut peer_conn) = test_session();
        node.on_file_offer(
            &session,
            "tid-upd".to_string(),
            "m1".to_string(),
            "update-package.bin".to_string(),
            11 * 1024 * 1024 * 1024,
            "sha".to_string(),
            None,
            None,
            true,
        )
        .await
        .expect("拒收不应报错");
        assert!(!node.recv_files.lock().await.contains_key("tid-upd"));
        assert!(!node.download_dir().join("tid-upd.part").exists());
        expect_reject(&mut peer_conn).await;
        let _ = std::fs::remove_dir_all(&base);
    }
}

#[cfg(test)]
mod asset_allow_tests {
    use super::*;

    fn temp_node(name: &str) -> (Arc<Node>, PathBuf) {
        let base =
            std::env::temp_dir().join(format!("bl-asset-test-{}-{}", name, std::process::id()));
        let _ = std::fs::remove_dir_all(&base);
        let node = Node::new(&base, "测试机").expect("建节点");
        (node, base)
    }

    #[test]
    fn is_path_under_roots_basic() {
        let roots = vec![PathBuf::from("/data/downloads")];
        // 正常子文件放行（含多级子目录）
        assert!(is_path_under_roots(
            Path::new("/data/downloads/a.jpg"),
            &roots
        ));
        assert!(is_path_under_roots(
            Path::new("/data/downloads/2026-12-17/a.jpg"),
            &roots
        ));
        // 根目录本身放行
        assert!(is_path_under_roots(Path::new("/data/downloads"), &roots));
        // 目录外拒绝
        assert!(!is_path_under_roots(Path::new("/etc/passwd"), &roots));
        assert!(!is_path_under_roots(Path::new("/data/other/a.jpg"), &roots));
        // 兄弟前缀目录拒绝（downloads_evil 不是 downloads 的子目录）
        assert!(!is_path_under_roots(
            Path::new("/data/downloads_evil/a.jpg"),
            &roots
        ));
        // 多根：落在第二根下放行、落在根外拒绝
        let roots2 = vec![PathBuf::from("/a"), PathBuf::from("/b")];
        assert!(is_path_under_roots(Path::new("/b/x"), &roots2));
        assert!(!is_path_under_roots(Path::new("/c/x"), &roots2));
    }

    #[test]
    fn node_allows_download_dir_and_registered_paths() {
        let (node, base) = temp_node("allow");
        let dl = node.download_dir();
        // 接收目录下的文件放行
        let recv = dl.join("2026-12-17").join("pic.jpg");
        std::fs::create_dir_all(recv.parent().unwrap()).unwrap();
        std::fs::write(&recv, b"x").unwrap();
        assert!(node.is_asset_allowed(&recv));
        // 目录外文件拒绝
        let outside = base.join("other").join("evil.txt");
        std::fs::create_dir_all(outside.parent().unwrap()).unwrap();
        std::fs::write(&outside, b"x").unwrap();
        assert!(!node.is_asset_allowed(&outside));
        // 兄弟前缀目录拒绝
        let sib = base.join("downloads_evil").join("x.jpg");
        std::fs::create_dir_all(sib.parent().unwrap()).unwrap();
        std::fs::write(&sib, b"x").unwrap();
        assert!(!node.is_asset_allowed(&sib));
        // 登记后放行（模拟已发送文件的原路径）
        node.register_asset_path(&outside);
        assert!(node.is_asset_allowed(&outside));
        // 不存在的文件拒绝（规范化失败）
        assert!(!node.is_asset_allowed(&base.join("no-such-file.jpg")));
        let _ = std::fs::remove_dir_all(&base);
    }

    #[test]
    #[cfg(unix)]
    fn node_rejects_symlink_escape() {
        use std::os::unix::fs::symlink;
        let (node, base) = temp_node("symlink");
        let dl = node.download_dir();
        let outside = base.join("secret.txt");
        std::fs::write(&outside, b"s").unwrap();
        let link = dl.join("link.txt");
        symlink(&outside, &link).unwrap();
        // 链接在接收目录内，但规范化后指向目录外，必须拒绝
        assert!(!node.is_asset_allowed(&link));
        let _ = std::fs::remove_dir_all(&base);
    }

    #[test]
    fn node_preloads_registered_paths_from_db() {
        let (node, base) = temp_node("preload");
        // 模拟一条已发送文件的记录（原路径在接收目录外）
        let sent = base.join("photos").join("sent.jpg");
        std::fs::create_dir_all(sent.parent().unwrap()).unwrap();
        std::fs::write(&sent, b"x").unwrap();
        node.storage
            .save_file(&FileMeta {
                id: "f-preload".to_string(),
                name: "sent.jpg".to_string(),
                size: 1,
                sha256: String::new(),
                path: sent.to_string_lossy().to_string(),
                mime: None,
            })
            .unwrap();
        // 重建节点：预热应把该路径记入白名单
        drop(node);
        let node2 = Node::new(&base, "测试机").expect("重建节点");
        assert!(node2.is_asset_allowed(&sent));
        let _ = std::fs::remove_dir_all(&base);
    }
}
