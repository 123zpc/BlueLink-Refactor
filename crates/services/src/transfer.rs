use crate::log;
use crate::ServiceError;
use bluelink_protocol::{COMP_NONE, COMP_ZLIB_LEGACY, COMP_ZSTD};
use sha2::{Digest, Sha256};
use std::io::Read;
use std::path::{Path, PathBuf};

/// 当前分片压缩算法名（发送完成日志用；与协议层压缩标志对应）。
pub(crate) const COMPRESSION_LABEL: &str = "zstd";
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
pub(crate) fn move_file_land(src: &Path, dst: &Path) -> std::io::Result<()> {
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
pub(crate) type VerifyOutcome = (bool, Option<String>);

/// run_file_transfer 的结果：Done=走完校验（ok 为校验结论，附空中
/// 字节/是否压缩/起始时刻供日志），Cancelled=被取消（收尾已在内部完成）。
pub(crate) enum TransferRun {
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
pub(crate) struct PreparedFileSend {
    pub(crate) msg_id: String,
    pub(crate) name: String,
    pub(crate) size: u64,
    pub(crate) sha: String,
    pub(crate) transfer_id: String,
    pub(crate) path: PathBuf,
}

/// 已宣布的待发文件（QA 267 气泡先行）：消息与文件记录已落库、
/// MessageNew 已上屏，哈希还在后台任务里算——complete_file_send
/// 拿到哈希、回写记录并派生传输 ID 后才成为 PreparedFileSend。
/// 文件记录先以空哈希落库：哈希窗口期内气泡被点开（file_info/
/// 改名/预览）也查得到记录，不会报缺失。
pub(crate) struct AnnouncedFileSend {
    pub(crate) msg_id: String,
    pub(crate) file_id: String,
    pub(crate) name: String,
    pub(crate) size: u64,
    pub(crate) path: PathBuf,
    /// 后台哈希任务：产出（哈希，耗时毫秒）。
    pub(crate) hash_task: tokio::task::JoinHandle<Result<(String, u128), ServiceError>>,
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
pub(crate) fn receive_date_dir_name(now: i64) -> String {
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
pub(crate) fn is_safe_transfer_id(id: &str) -> bool {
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
pub(crate) fn sanitize_received_filename(raw: &str) -> Result<String, ServiceError> {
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
pub(crate) const MAX_RECV_FILE_SIZE: u64 = 10 * 1024 * 1024 * 1024;

/// 对端报的文件大小是否在接收上限内（含上限本身）。
pub(crate) fn is_acceptable_file_size(size: u64) -> bool {
    size <= MAX_RECV_FILE_SIZE
}

/// 尝试压缩分片（zstd）：已知压缩格式或压不动时返回 None（直传）。
pub(crate) fn try_compress(data: &[u8], file_name: &str) -> Option<Vec<u8>> {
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
pub(crate) fn decompress(data: &[u8], compression: u8) -> Result<Vec<u8>, ServiceError> {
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
pub(crate) fn zstd_compress(data: &[u8]) -> Option<Vec<u8>> {
    zstd::bulk::compress(data, ZSTD_LEVEL).ok()
}

/// 剪贴板图片备料：zstd 压缩，压完不更小则直传原始 RGBA。
/// 返回实际发送的字节与压缩标志——大小上限按这份字节算。
pub(crate) fn clip_image_payload(rgba: Vec<u8>) -> (Vec<u8>, u8) {
    match zstd_compress(&rgba).filter(|c| c.len() < rgba.len()) {
        Some(c) => (c, COMP_ZSTD),
        None => (rgba, COMP_NONE),
    }
}
