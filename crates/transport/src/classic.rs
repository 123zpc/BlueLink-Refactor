//! 经典蓝牙（BR/EDR + RFCOMM/SPP）传输（Windows 产品通道）。
//!
//! 配方逐项照老版本 BlueLink（Java + JNA 直调 Windows DLL，已在用户真机验证）：
//! - 发现：BluetoothFindFirstDevice 经典 Inquiry，搜索参数 fReturnAuthenticated /
//!   fReturnRemembered / fReturnUnknown / fReturnConnected 全开、fIssueInquiry = true，
//!   不按服务/UUID 过滤（老版本 BluetoothUtils.discoverDevices）。已配对/记住的设备
//!   即使当时不可被发现，也会出现在结果里。
//! - 服务端：Winsock socket(AF_BTH, SOCK_STREAM, BTHPROTO_RFCOMM) → bind 端口 7 →
//!   listen → WSASetService(RNRSERVICE_REGISTER) 把标准 SPP 服务
//!   （UUID 00001101-0000-1000-8000-00805F9B34FB，服务名 "BlueLink Server"）
//!   注册进系统 SDP 数据库（老版本 BluetoothServer）。
//! - 客户端：SOCKADDR_BTH 填对方 MAC + serviceClassId = SPP UUID + port = 0，
//!   connect() 时由系统经 SDP 自动解析对方 RFCOMM 通道（老版本 BluetoothClient）。
//! - 配对/加密由 Windows 蓝牙栈在系统层处理，应用不介入（与老版本一致）。
//!
//! 与 BLE 通道同构：已连接的 RFCOMM socket 经阻塞泵线程桥接到 ble::channel_stream，
//! 产出同一个 Conn，上层（服务层握手/聊天/文件/AI）完全不区分通道类型。
//! MAC、SDP、配对等经典蓝牙细节全部关在本模块内，不向上层泄漏：
//! 对外只暴露与 BleCentral/BleServer 对齐的方法与复用的 FoundDevice 结构。
//! 非 Windows 平台本模块为不支持空壳（classic_supported() 返回 false）。

use crate::ble::FoundDevice;
use crate::{Conn, TransportError};

/// 本平台是否支持经典蓝牙（仅 Windows）。
pub fn classic_supported() -> bool {
    cfg!(windows)
}

/// 经典蓝牙发送切片偏好（QA 266，开发者模式可调）：决定写泵每次
/// send() 喂给微软 RFCOMM 栈的字节数。三档真机标定（见 imp 内
/// SEND_SLICE 注释）后默认固定 8KB；跟随帧长与自定义只供开发者
/// 模式做标定实验，改后下一次连接生效。
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum SlicePref {
    /// 固定 8192 字节（真机标定的最优档）。
    #[default]
    Default,
    /// 按连接协商出的 RFCOMM 帧长（钳制到 [SLICE_MIN, 8192]）。
    FollowMtu,
    /// 自定义字节数（写入时钳制到 [SLICE_MIN, SLICE_MAX]）。
    Custom(usize),
}

/// 自定义切片下限：再小 send() 的调用开销压过收益（1011 实测已明显变慢）。
pub const SLICE_MIN: usize = 512;
/// 自定义切片上限：一整条上层消息（64KB）一次喂完，即整帧旧行为。
pub const SLICE_MAX: usize = 65536;

static SLICE_PREF: std::sync::RwLock<SlicePref> = std::sync::RwLock::new(SlicePref::Default);

/// 设置发送切片偏好（应用启动时从设置载入、开发者模式修改时即时调用）。
pub fn set_slice_pref(pref: SlicePref) {
    let pref = match pref {
        SlicePref::Custom(n) => SlicePref::Custom(n.clamp(SLICE_MIN, SLICE_MAX)),
        p => p,
    };
    if let Ok(mut g) = SLICE_PREF.write() {
        *g = pref;
    }
}

/// 当前发送切片偏好。
pub fn slice_pref() -> SlicePref {
    SLICE_PREF.read().map(|g| *g).unwrap_or_default()
}

/// 当前经典连接协商出的 RFCOMM MTU（字节）；无经典连接时为 None。
/// 仅供开发者模式展示，连接断开后由泵线程退出时清掉。打包格式：
/// 高 32 位是连接代际号（每次写入递增）、低 32 位是 MTU 值——清除
/// 时代际与值都对上才生效：同一对端协商出的 MTU 往往相同，只比
/// 值的话旧连接的泵晚退出会把新连接的展示值误清（ABA）。
static ACTIVE_MTU: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);
static ACTIVE_MTU_GEN: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);

/// 读取当前经典连接的协商 MTU（无连接返回 None）。
pub fn active_mtu() -> Option<u32> {
    match ACTIVE_MTU.load(std::sync::atomic::Ordering::SeqCst) {
        0 => None,
        packed => Some(packed as u32),
    }
}

/// 写入本连接的协商 MTU，返回清除时要出示的代际号。
#[cfg_attr(not(windows), allow(dead_code))] // 仅 Windows imp 调用
pub(crate) fn set_active_mtu(v: u32) -> u64 {
    let gen = ACTIVE_MTU_GEN.fetch_add(1, std::sync::atomic::Ordering::SeqCst) + 1;
    ACTIVE_MTU.store(
        (gen << 32) | u64::from(v),
        std::sync::atomic::Ordering::SeqCst,
    );
    gen
}

/// 清除协商 MTU 记录；代际与值都对上才清（本连接的泵退出时调用，
/// 读泵写泵各清一次，第二次必然对不上、无害）。
#[cfg_attr(not(windows), allow(dead_code))] // 仅 Windows imp 调用
pub(crate) fn clear_active_mtu(gen: u64, mtu: u32) {
    let _ = ACTIVE_MTU.compare_exchange(
        (gen << 32) | u64::from(mtu),
        0,
        std::sync::atomic::Ordering::SeqCst,
        std::sync::atomic::Ordering::SeqCst,
    );
}

/// 适配器探活三态（QA 269 看门狗）：Present = 枚举到适配器；
/// Absent = 枚举正常走完但系统里没有适配器；Error = 枚举调用
/// 本身失败（附 Win32 错误码）。消失与报错必须分开记——前者是
/// 适配器整体掉线，后者是栈/调用出问题，定案方向完全不同。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum RadioProbe {
    Present,
    Absent,
    Error(i32),
}

/// 看门狗迁移判定（纯逻辑，与平台探活解耦以便单测）：逐个喂入
/// 探活结果，只在状态变化时返回 (旧状态, 新状态)；首次喂入返回
/// (None, 当前) 作为基线，记不记由调用方按基线内容决定。同一
/// 状态反复喂入不重复报，Error 的错误码变了算一次新迁移。
pub struct RadioWatch {
    prev: Option<RadioProbe>,
}

impl Default for RadioWatch {
    fn default() -> Self {
        Self::new()
    }
}

impl RadioWatch {
    pub fn new() -> Self {
        Self { prev: None }
    }

    /// 喂入一次探活结果；状态变化（含首次）返回 (旧, 新)。
    pub fn observe(&mut self, cur: RadioProbe) -> Option<(Option<RadioProbe>, RadioProbe)> {
        if self.prev == Some(cur) {
            return None;
        }
        let old = self.prev.replace(cur);
        Some((old, cur))
    }
}

/// 睡眠唤醒看门狗（QA 306 立项，QA 311 修正检测口径）：5 秒一拍
/// 采样墙钟；两次采样间墙钟跳变远超采样间隔即判定进程刚经历冻结
/// （现代待机里 DAM 停掉进程线程，解冻后下一拍墙钟已多走数分钟）。
/// QA 306 旧口径「墙钟减单调钟」在 S0 现代待机下是盲的：QPC 在 S0
/// 低功耗空闲里照常走，墙钟与单调钟同速推进、差值恒约 0——双机
/// 日志实证：对端冻结约 22 分钟、T490 冻结约 50 分钟，全天零次
/// 触发。墙钟跳变是唯一可靠信号；用户手动往前改时钟会误触发一次，
/// 动作只是重建监听与重开重连窗口，无害。
pub struct WakeWatch {
    last_wall_secs: Option<i64>,
}

/// 判定冻结的墙钟跳变阈值（秒）：正常运行两拍间隔 5 秒上下，60 秒
/// 足够避开调度抖动与时钟微调，又远小于真实冻结时长。
pub const WAKE_GAP_THRESHOLD_SECS: i64 = 60;
/// 看门狗采样间隔（秒）：调用方每 5 秒喂一拍，observe 按此扣减。
pub const WAKE_WATCH_INTERVAL_SECS: i64 = 5;

impl Default for WakeWatch {
    fn default() -> Self {
        Self::new()
    }
}

impl WakeWatch {
    pub fn new() -> Self {
        Self {
            last_wall_secs: None,
        }
    }

    /// 喂入一拍墙钟秒；判定刚经历冻结时返回冻结时长估计（跳变秒数
    /// 减采样间隔），否则 None。首次采样只建基线。
    pub fn observe(&mut self, wall_secs: i64) -> Option<i64> {
        let prev = self.last_wall_secs.replace(wall_secs);
        let pw = prev?;
        let gap = (wall_secs - pw) - WAKE_WATCH_INTERVAL_SECS;
        (gap >= WAKE_GAP_THRESHOLD_SECS).then_some(gap)
    }
}

/// 经典连接 10049 自愈闸（QA 306 立项，QA 311 改守 SDP 阶梯）：
/// WSAEADDRNOTAVAIL（10049）在适配器探活在场时出现，说明拒绝来自
/// 本机栈的 SDP 解析失败（UUID 直连未解析出对方通道）而非对端不可达
/// （2026-12-11/12-15 双机日志：睡眠/熄屏后恒 10049 秒拒、扫描正常、
/// 开关蓝牙无效、重启应用必好）；此时值得走 SDP 重查 + 显式通道
/// 直连阶梯。单次连接至多自愈一轮（already_healed 闸），防死循环；
/// 适配器不在场时 10049 是真无适配器，不自愈、走既有人话提示。
/// QA 306 旧动作（重建本机监听/SDP）已从自愈路径摘除：监听管入站，
/// 对出向连接无效（12-15 日志：重建成功、重试仍 10049，两次）。
pub fn should_self_heal_classic(
    wsa_code: Option<i32>,
    radio_present: bool,
    already_healed: bool,
) -> bool {
    wsa_code == Some(10049) && radio_present && !already_healed
}

/// 从 "（WSA 错误 10049）" 形式的错误串里提取 WSA 码；无码返回 None。
/// 纯函数（平台无关），供 transport 内 SDP 阶梯与单测共用。
/// 非 Windows 目标不编译 Windows 分支，调用点不存在，故豁免 dead_code。
#[cfg_attr(not(windows), allow(dead_code))]
fn extract_wsa_code(text: &str) -> Option<i32> {
    let marker = "（WSA 错误 ";
    let start = text.find(marker)? + marker.len();
    let rest = &text[start..];
    let end = rest.find('）')?;
    rest[..end].parse::<i32>().ok()
}

/// RFCOMM 通道合法范围：1–30（0 为未赋值，31/32 保留）。纯函数，
/// 供 SDP 重查结果校验与单测共用。
/// 非 Windows 目标不编译 Windows 分支，调用点不存在，故豁免 dead_code。
#[cfg_attr(not(windows), allow(dead_code))]
fn is_valid_rfcomm_channel(channel: u32) -> bool {
    (1..=30).contains(&channel)
}

/// QA 318：SDP 重查报 10110（WSA_E_NO_MORE）= 对端 SDP 里暂无 SPP
/// 服务登记——对端刚唤醒、服务未重新注册，不是通道号不对；此时值得
/// 延长等待而不是两阶即放弃。纯函数（平台无关），供 SDP 阶梯共用。
/// 非 Windows 目标不编译 Windows 分支，调用点不存在，故豁免 dead_code。
#[cfg_attr(not(windows), allow(dead_code))]
fn is_sdp_not_ready(err: &TransportError) -> bool {
    extract_wsa_code(&err.to_string()) == Some(10110)
}

/// SDP 阶梯是否继续到下一阶：前两阶必跑；第 3/4 阶只在已延长且最近一阶
/// 失败仍为 10110（对端 SDP 暂无登记）时跑。QA 322：第 3 阶返回非 10110
/// 后不许再进第 4 阶（旧逻辑只看 extended，一旦置位就跑满四阶）。
/// 纯函数（平台无关），供 SDP 阶梯共用；非 Windows 目标不编译 Windows
/// 分支，调用点不存在，故豁免 dead_code（与 is_sdp_not_ready 同口径）。
#[cfg_attr(not(windows), allow(dead_code))]
fn ladder_continue(stage: u32, extended: bool, last_not_ready: bool) -> bool {
    stage <= 2 || (extended && last_not_ready)
}

/// 经典设备 ID 前缀：扫描结果与 BLE 的平台 ID 区分，连接时据此解析 MAC。
#[cfg_attr(not(windows), allow(dead_code))] // 非 Windows 平台仅测试引用
const ID_PREFIX: &str = "classic:";

/// MAC（u64，与 SOCKADDR_BTH.btAddr / BLUETOOTH_ADDRESS.ullLong 同布局）
/// 格式化为 AA:BB:CC:DD:EE:FF（老版本 BluetoothUtils.formatAddress）。
#[cfg_attr(not(windows), allow(dead_code))] // 非 Windows 平台仅测试引用
fn mac_to_string(mac: u64) -> String {
    let mut s = String::with_capacity(17);
    for i in (0..6).rev() {
        if !s.is_empty() {
            s.push(':');
        }
        s.push_str(&format!("{:02X}", (mac >> (i * 8)) & 0xFF));
    }
    s
}

/// 解析 AA:BB:CC:DD:EE:FF 形式的 MAC 为 u64（与 mac_to_string 互逆）。
#[cfg_attr(not(windows), allow(dead_code))] // 非 Windows 平台仅测试引用
fn parse_mac(text: &str) -> Option<u64> {
    let mut v: u64 = 0;
    let mut n = 0;
    for part in text.split(':') {
        v = (v << 8) | u64::from_str_radix(part, 16).ok()?;
        n += 1;
    }
    (n == 6).then_some(v)
}

/// 扫描结果里经典设备的 ID（带前缀的 MAC 字符串）。
#[cfg_attr(not(windows), allow(dead_code))] // 非 Windows 平台仅测试引用
fn device_id(mac: u64) -> String {
    format!("{ID_PREFIX}{}", mac_to_string(mac))
}

/// 从设备 ID 还原 MAC：接受带 classic: 前缀的扫描 ID，也接受裸 MAC 字符串。
#[cfg_attr(not(windows), allow(dead_code))] // 非 Windows 平台仅测试引用
fn mac_from_device_id(id: &str) -> Option<u64> {
    parse_mac(id.strip_prefix(ID_PREFIX).unwrap_or(id))
}

/// AEP 信号的刻度护栏：≤ -25 视为绝对 dBm（与 BLE 的 RSSI 同刻度，UI 走现行
/// 格数阈值 -55/-65/-75/-85）；> -25（如已连接设备报出的 5）疑为连接态相对
/// 刻度（HCI Read RSSI 相对黄金接收范围的小数值），两种刻度未分清前不画格，
/// 只继续记 SCANPROBE 日志攒样本（用户 2026-11-19 真机日志定案后定的护栏）。
pub const AEP_RSSI_ABSOLUTE_MAX: i32 = -25;

/// 把 AEP 枚举到的 SignalStrength 按蓝牙地址并入经典设备列表：只补 rssi
/// 为空的条目，且只并入通过刻度护栏的绝对 dBm 值。AEP 只覆盖已关联/已配对
/// 设备，Inquiry 里的陌生设备查不到就保持无信号（不画格、不造数）。
/// lookup 按 MAC(u64) 查缓存（imp 的 AEP 枚举负责填充），抽出来便于单测。
pub fn merge_aep_rssi(devices: &mut [FoundDevice], lookup: &dyn Fn(u64) -> Option<i32>) {
    for d in devices.iter_mut() {
        if d.rssi.is_some() {
            continue;
        }
        let Some(mac) = mac_from_device_id(&d.id) else {
            continue;
        };
        if let Some(v) = lookup(mac) {
            if v <= AEP_RSSI_ABSOLUTE_MAX {
                d.rssi = Some(v as i16);
            }
        }
    }
}

/// Howard Hinnant 的 days_from_civil：公历日期 → 距 1970-01-01 的天数。
#[cfg_attr(not(windows), allow(dead_code))] // 非 Windows 平台仅测试引用
fn days_from_civil(y: i64, m: u32, d: u32) -> i64 {
    let y_adj = if m <= 2 { y - 1 } else { y };
    let era = if y_adj >= 0 { y_adj } else { y_adj - 399 } / 400;
    let yoe = y_adj - era * 400; // [0, 399]
    let mp = i64::from((m + 9) % 12); // [0, 11]
    let doy = (153 * mp + 2) / 5 + i64::from(d) - 1;
    let doe = yoe * 365 + yoe / 4 - yoe / 100 + doy;
    era * 146_097 + doe - 719_468
}

/// 日期时间字段 → unix 风格秒（把 SYSTEMTIME 的年月日时分秒压成一个可
/// 比较的标量）。基准由字段来源决定：同一个数值在 UTC 与本地两种读法下
/// 差一个时区偏移——stLastSeen 的基准经真机实证并不稳定（见
/// heard_this_round 的说明），调用方不得假设它与某一侧同基准。
/// 年为 0（SYSTEMTIME 空值）或字段非法时返回 None。
#[cfg_attr(not(windows), allow(dead_code))] // 非 Windows 平台仅测试引用
fn civil_to_unix_secs(
    year: i32,
    month: u32,
    day: u32,
    hour: u32,
    minute: u32,
    second: u32,
) -> Option<i64> {
    if year <= 0 || !(1..=12).contains(&month) || day == 0 || day > 31 {
        return None;
    }
    let days = days_from_civil(i64::from(year), month, day);
    Some(days * 86_400 + i64::from(hour) * 3600 + i64::from(minute) * 60 + i64::from(second))
}

/// 在场门容差（秒）：Inquiry 开始前刚被系统听到的设备，其 lastSeen 可能
/// 略早于本轮开始时刻，留 2 秒容差避免误杀真在场设备。
#[cfg_attr(not(windows), allow(dead_code))] // 非 Windows 平台仅测试引用
const HEARD_TOLERANCE_SECS: i64 = 2;

/// 在场门「近期」兜底（秒）：旧戳只要在任一时钟基准的读法下不足 24 小时，
/// 就不构成不在场证据（见 heard_this_round 的实证说明）。只有新旧两种
/// 读法都远超这个尺度的古董戳（如九个月前）才许拦下。
#[cfg_attr(not(windows), allow(dead_code))] // 非 Windows 平台仅测试引用
const HEARD_RECENT_FLOOR_SECS: i64 = 24 * 3600;

/// 在场门（2026-11-20 v2.5.1 引入，v2.5.2 紧急修正）：本轮扫描是否放行
/// 这台设备。经典 Inquiry 开了 fReturnRemembered，系统会把记住但不在场
/// 的设备也报出来（用户实证：九个月前最后见到的设备冒充在场、还带着
/// AEP 缓存旧信号），v2.5.1 据此用 stLastSeen 与本地轮始比较设门。
///
/// 但 v2.5.1 的前提被用户回传的真机 SCANPROBE 转储（2026-11-19/20 两日
/// 日志）双双证伪，门在真机上把非连接设备 100% 误杀（扫描 0 台）：
/// - 2026-11-19 的轮次里 stLastSeen 是本地时、逐台在本轮应答秒数上分布，
///   九个月没用过的 LAPTOP-QN3CQGC7 保持 2026-02-24 旧戳——这一天按
///   本地基准本可工作；
/// - 2026-11-20 的轮次里全表 stLastSeen 却是 UTC 基准、统一等于枚举
///   完成秒（连 QN3CQGC7 也被刷成轮时刻）——基准与新鲜度都不可靠；
///   v2.5.1 以 GetLocalTime 为轮始，撞上 UTC 基准轮次时全员差约 8
///   小时（UTC+8），无一能过门。
///
/// 修正口径（宁可放过假在场，绝不再误杀真在场）：门只许拦「有戳、且
/// 在 UTC 与本地两种基准读法下都明确古老」的设备——即两种读法下都不
/// 在本轮窗口内（带容差）、且两种读法下都旧于 24 小时近期线。无戳
/// （None）时枚举本轮返回本身就是在场证据，放行；已连接恒放行。
/// 代价如实记录：UTC 基准轮次里 QN3CQGC7 这类古董记住设备仍会进
/// 列表（与 v2.5.0 行为相同），靠 stLastSeen 无法根治，只能另案处理。
#[cfg_attr(not(windows), allow(dead_code))] // 非 Windows 平台仅测试引用
fn heard_this_round(
    last_seen_secs: Option<i64>,
    connected: bool,
    round_start_utc: i64,
    round_start_local: i64,
) -> bool {
    if connected {
        return true;
    }
    match last_seen_secs {
        None => true,
        Some(t) => {
            // 本轮窗口内：任一基准读法成立即算新鲜（stLastSeen 基准不稳定，
            // 单基准比较正是 v2.5.1 全员误杀的根源）
            t + HEARD_TOLERANCE_SECS >= round_start_utc
                || t + HEARD_TOLERANCE_SECS >= round_start_local
                // 近期兜底：任一基准读法下不足 24 小时的戳不作不在场证据
                || t + HEARD_RECENT_FLOOR_SECS > round_start_utc.min(round_start_local)
        }
    }
}

#[cfg(windows)]
mod imp {
    // Win32 FFI 结构体（SOCKADDR_BTH / WSAQUERYSETW 等）惯例是先全零再逐字段赋值，
    // 比结构体字面量更不易漏字段，故本模块豁免这条 clippy 规则。
    #![allow(clippy::field_reassign_with_default)]
    use super::{
        civil_to_unix_secs, clear_active_mtu, device_id, extract_wsa_code, heard_this_round,
        is_sdp_not_ready, is_valid_rfcomm_channel, ladder_continue, mac_from_device_id,
        mac_to_string, set_active_mtu, slice_pref, Conn, FoundDevice, RadioProbe, SlicePref,
        TransportError, SLICE_MIN,
    };
    use crate::ble::{channel_stream, StreamEnds};
    use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
    use std::sync::{Arc, Mutex};
    use tokio::sync::mpsc;
    use windows_sys::core::GUID;
    use windows_sys::Win32::Devices::Bluetooth::{
        BluetoothFindDeviceClose, BluetoothFindFirstDevice, BluetoothFindFirstRadio,
        BluetoothFindNextDevice, BluetoothFindRadioClose, AF_BTH, BLUETOOTH_DEVICE_INFO,
        BLUETOOTH_DEVICE_SEARCH_PARAMS, BLUETOOTH_FIND_RADIO_PARAMS, BTHPROTO_RFCOMM,
        HBLUETOOTH_RADIO_FIND, NS_BTH, SOCKADDR_BTH, SOL_RFCOMM, SO_BTH_MTU,
    };
    use windows_sys::Win32::Foundation::{CloseHandle, GetLastError, ERROR_NO_MORE_ITEMS, HANDLE};
    use windows_sys::Win32::Networking::WinSock::{
        accept, bind, closesocket, connect, getsockname, getsockopt, listen, recv, send,
        setsockopt, shutdown, socket, WSAGetLastError, WSALookupServiceBeginW, WSALookupServiceEnd,
        WSALookupServiceNextW, WSASetServiceW, WSAStartup, CSADDR_INFO, INVALID_SOCKET,
        LUP_FLUSHCACHE, LUP_RETURN_ADDR, RNRSERVICE_DELETE, RNRSERVICE_REGISTER, SD_BOTH, SOCKADDR,
        SOCKET, SOCKET_ERROR, SOCK_STREAM, SOL_SOCKET, SO_SNDTIMEO, WSADATA, WSAEFAULT,
        WSAESETSERVICEOP, WSAQUERYSETW, WSASERVICE_NOT_FOUND,
    };
    use windows_sys::Win32::System::SystemInformation::{GetLocalTime, GetSystemTime};

    /// 标准 SPP 服务 UUID（00001101-0000-1000-8000-00805F9B34FB），与老版本一致：
    /// 服务端用它向 SDP 注册，客户端用它让系统解析 RFCOMM 通道。
    const SPP_GUID: GUID = GUID {
        data1: 0x0000_1101,
        data2: 0x0000,
        data3: 0x1000,
        data4: [0x80, 0x00, 0x00, 0x80, 0x5F, 0x9B, 0x34, 0xFB],
    };
    /// 服务端 RFCOMM 端口（老版本固定用 7；SDP 注册会把实际地址发布出去，
    /// 客户端经 SDP 解析通道，不依赖端口写死）。
    const SERVER_PORT: u32 = 7;
    /// QA 264 发送切片：写泵每次 send() 最多喂 8KB。真机标定三档
    /// 的净发片速率（同一 6.5MB 文件）：整条 64KB 约 28KB/s、8KB
    /// 约 36.6KB/s、按协商帧长 1011 字节约 20KB/s（v1.1.3 三笔实
    /// 测）——8KB 最优，与原版 Java 的喂法一致。协商 MTU 仍读出
    /// 来记日志，只作诊断、不再决定切片。
    const SEND_SLICE: usize = 8192;
    /// Inquiry 超时倍数（单位 1.28 秒）：8 ≈ 10.2 秒一轮，与老版本 10 秒扫描相当。
    const INQUIRY_TIMEOUT_MULTIPLIER: u8 = 8;

    fn wsa_err(ctx: &str) -> TransportError {
        let code = unsafe { WSAGetLastError() };
        TransportError::Ble(format!("经典蓝牙{ctx}失败（WSA 错误 {code}）"))
    }

    /// 初始化 Winsock（2.2）。Winsock 按进程引用计数，这里每次调用都配平一次
    /// WSAStartup 且从不 WSACleanup（与老版本一致：生命周期由进程管理，
    /// 避免中途 Cleanup 让已建立的 socket 失效）。
    fn wsa_startup() -> Result<(), TransportError> {
        let mut data: WSADATA = unsafe { std::mem::zeroed() };
        let r = unsafe { WSAStartup(0x0202, &mut data) };
        if r != 0 {
            return Err(TransportError::Ble(format!(
                "经典蓝牙 WSAStartup 失败（错误 {r}）"
            )));
        }
        Ok(())
    }

    /// 取得本机第一个蓝牙适配器的查找句柄与 radio 句柄；无适配器时返回明确错误。
    ///
    /// # Safety
    /// 成功时返回的两个句柄归调用方所有，须以 close_radio 释放。
    unsafe fn first_radio() -> Result<(HBLUETOOTH_RADIO_FIND, HANDLE), TransportError> {
        let mut params = BLUETOOTH_FIND_RADIO_PARAMS::default();
        params.dwSize = std::mem::size_of::<BLUETOOTH_FIND_RADIO_PARAMS>() as u32;
        let mut radio = std::ptr::null_mut();
        let find = BluetoothFindFirstRadio(&params, &mut radio);
        if find.is_null() {
            return Err(TransportError::Ble(
                "经典蓝牙未检测到蓝牙适配器".to_string(),
            ));
        }
        Ok((find, radio))
    }

    /// 适配器此刻是否还在系统里（实时探活，v1.0.7）：每次都重新
    /// 枚举——适配器运行中整体消失（Intel 二合一卡蓝牙一路固件挂
    /// 死、从设备管理器整栏消失）时，启动时创建的中心端对象还
    /// 在、静态状态会骗人，只有现查现报才如实。供界面 bt_state 用。
    pub fn radio_present() -> bool {
        unsafe {
            match first_radio() {
                Ok((find, radio)) => {
                    close_radio(find, radio);
                    true
                }
                Err(_) => false,
            }
        }
    }

    /// 适配器探活三态版（QA 269 看门狗用）：与 radio_present 同一
    /// 次轻量枚举（FindFirstRadio 拿到即关），但把失败原因带出来：
    /// 错误码 ERROR_NO_MORE_ITEMS 是枚举正常走完、系统里确实没有
    /// 适配器（Absent）；其余错误码是枚举调用本身失败（Error）。
    pub fn radio_probe() -> RadioProbe {
        let mut params = BLUETOOTH_FIND_RADIO_PARAMS::default();
        params.dwSize = std::mem::size_of::<BLUETOOTH_FIND_RADIO_PARAMS>() as u32;
        let mut radio = std::ptr::null_mut();
        let find = unsafe { BluetoothFindFirstRadio(&params, &mut radio) };
        if !find.is_null() {
            unsafe { close_radio(find, radio) };
            return RadioProbe::Present;
        }
        let err = unsafe { GetLastError() };
        if err == ERROR_NO_MORE_ITEMS {
            RadioProbe::Absent
        } else {
            RadioProbe::Error(err as i32)
        }
    }

    /// 释放 first_radio 取得的句柄对。
    ///
    /// # Safety
    /// 参数必须是 first_radio 返回且尚未释放的句柄。
    unsafe fn close_radio(find: HBLUETOOTH_RADIO_FIND, radio: HANDLE) {
        BluetoothFindRadioClose(find);
        CloseHandle(radio);
    }

    // ================= 字节流桥接 =================

    /// 把已连接的 RFCOMM socket 桥接成 Conn：两个阻塞线程做收发泵，
    /// 中间走 ble::channel_stream（与 BLE 通道完全同构）。
    /// socket 的关闭归写泵：发送通道关闭（Conn 被丢弃）或发送失败时关 socket，
    /// 读泵随之出错退出并给出 EOF，服务层据此结束会话。
    fn conn_from_socket(sock: SOCKET, peer: String) -> Conn {
        // 写超时（v2.6.2，#11 审计）：写泵是阻塞 send、无超时——适配器
        // 假死/对端不读时 send 会永久挂住，连接收尾（关通道）也唤不醒
        // 它，socket 永远关不掉、读泵也等不到 EOF，会话只能僵在原地。
        // 30 秒发送超时后 send 报错，写泵照常关 socket 走 EOF 路径，
        // 服务层按故障断开处理（并触发自动重连）。正常流量下单次
        // send 远不及 30 秒，不影响吞吐。
        unsafe {
            let timeout_ms: u32 = 30_000;
            setsockopt(
                sock,
                SOL_SOCKET,
                SO_SNDTIMEO,
                &timeout_ms as *const u32 as *const u8,
                std::mem::size_of::<u32>() as i32,
            );
        }
        // QA 264/266：读栈协商出的 RFCOMM 帧长（SO_BTH_MTU），记
        // 入日志并存下供开发者模式展示；发送切片按偏好定（默认
        // 8KB；开发者模式可改跟随帧长或自定义，见 SlicePref）。
        // v1.1.3 曾默认按帧长走（实测 1011），三笔真机数据净发片
        // 只有约 20KB/s、明显劣于 8KB 的约 36.6KB/s，故默认回
        // 8KB、帧长只作可选实验档。level 常量官方元数据记
        // SOL_RFCOMM=3，旧头文件另有 0xFF03 一说，两者依次尝试、
        // 哪个通记哪个；读失败只记一行、不影响连接。切片只决定
        // send() 的调用粒度，字节流本身一字不变，协议与接收端
        // 无感知。
        let (send_slice, negotiated_mtu): (usize, Option<(u32, u64)>) = {
            let mut mtu: u32 = 0;
            let mut len = std::mem::size_of::<u32>() as i32;
            let mut level = SOL_RFCOMM;
            let mut rc = unsafe {
                getsockopt(
                    sock,
                    level as i32,
                    SO_BTH_MTU as i32,
                    &mut mtu as *mut u32 as *mut u8,
                    &mut len,
                )
            };
            if rc != 0 {
                level = 0xFF03;
                len = std::mem::size_of::<u32>() as i32;
                rc = unsafe {
                    getsockopt(
                        sock,
                        level as i32,
                        SO_BTH_MTU as i32,
                        &mut mtu as *mut u32 as *mut u8,
                        &mut len,
                    )
                };
            }
            let negotiated = if rc == 0 { Some(mtu) } else { None };
            // 展示值写入并领代际号；返回值 (MTU, 代际) 随连接带走，
            // 泵退出时凭它清除（见 clear_active_mtu 的 ABA 说明）。
            let negotiated = negotiated.map(|m| (m, set_active_mtu(m)));
            let slice = match slice_pref() {
                SlicePref::Default => SEND_SLICE,
                SlicePref::FollowMtu => negotiated
                    .map(|(m, _)| m.clamp(SLICE_MIN as u32, SEND_SLICE as u32) as usize)
                    .unwrap_or(SEND_SLICE),
                SlicePref::Custom(n) => n,
            };
            if let Some((m, _)) = negotiated {
                crate::probe::log(
                    "transport",
                    &format!(
                        "essential: 经典连接协商 RFCOMM MTU {m} 字节（level {level}，发送切片 {slice} 字节，对端 {peer}）"
                    ),
                );
            } else {
                let code = unsafe { WSAGetLastError() };
                crate::probe::log(
                    "transport",
                    &format!(
                        "essential: 读取协商 RFCOMM MTU 失败（WSA 错误 {code}，对端 {peer}），发送切片 {slice} 字节"
                    ),
                );
            }
            (slice, negotiated)
        };
        let (stream, ends) = channel_stream();
        let StreamEnds {
            incoming_tx,
            mut outgoing_rx,
            out_queue,
            aired_bytes,
        } = ends;
        // 读泵：socket → 通道
        {
            let tx = incoming_tx.clone();
            let peer_read = peer.clone();
            std::thread::spawn(move || {
                let mut buf = vec![0u8; 64 * 1024];
                // 退出原因留痕（QA 269）：适配器消失/链路死亡的瞬间，
                // 读泵是最先撞上错误的一环——过去静默 break，出事
                // 机器自己的日志里什么都查不到。退出必记一行。
                let reason = loop {
                    let n = unsafe { recv(sock, buf.as_mut_ptr(), buf.len() as i32, 0) };
                    if n == 0 {
                        break "对端关闭连接（recv 返回 0）".to_string();
                    }
                    if n < 0 {
                        let code = unsafe { WSAGetLastError() };
                        break format!("recv 出错（WSA 错误 {code}）");
                    }
                    if tx.blocking_send(buf[..n as usize].to_vec()).is_err() {
                        break "上层通道已关闭".to_string();
                    }
                };
                crate::probe::log(
                    "transport",
                    &format!("essential: 经典读泵退出：{reason}（对端 {peer_read}）"),
                );
                // 连接已断：清掉本连接的协商 MTU 展示值（QA 266）
                if let Some((m, g)) = negotiated_mtu {
                    clear_active_mtu(g, m);
                }
                // 本线程的 tx 随线程结束丢弃；conn_from_socket 里那份也已丢弃 → 读端 EOF
            });
        }
        // 写泵：通道 → socket
        // QA 264：每次 send() 最多喂 8KB（send_slice，三档真机标定
        // 的最优值，见 SEND_SLICE 注释）——整条 64KB 一次喂入真机
        // 238 秒、8KB 切片 186 秒、老版 Java 8KB 喂法 103 秒（同机
        // 同链路同文件）。切片只改调用粒度：部分写仍按 off 续写，
        // 字节流一字不变。
        let aired_w = aired_bytes.clone();
        let peer_write = peer.clone();
        std::thread::spawn(move || {
            // 退出原因留痕（QA 269）：与读泵同理，send 撞到的 WSA
            // 错误码是链路死亡定案的关键一行，过去只置位不记录。
            let mut reason = "发送通道关闭（会话收尾）".to_string();
            while let Some(bytes) = outgoing_rx.blocking_recv() {
                let mut off = 0usize;
                let mut failed = false;
                while off < bytes.len() {
                    let n = unsafe {
                        send(
                            sock,
                            bytes[off..].as_ptr(),
                            (bytes.len() - off).min(send_slice) as i32,
                            0,
                        )
                    };
                    if n <= 0 {
                        let code = unsafe { WSAGetLastError() };
                        reason = format!("send 出错（WSA 错误 {code}）");
                        failed = true;
                        break;
                    }
                    off += n as usize;
                }
                if failed {
                    break;
                }
                // 整条消息已交给套接字：记空中字节（#12 排空判定）
                aired_w.fetch_add(bytes.len() as u64, std::sync::atomic::Ordering::Relaxed);
            }
            crate::probe::log(
                "transport",
                &format!("essential: 经典写泵退出：{reason}（对端 {peer_write}）"),
            );
            // 写泵退出 = 连接收尾：清掉本连接的协商 MTU 展示值（QA 266）
            if let Some((m, g)) = negotiated_mtu {
                clear_active_mtu(g, m);
            }
            unsafe {
                shutdown(sock, SD_BOTH);
                closesocket(sock);
            }
        });
        Conn::new_channel(stream, peer, out_queue, aired_bytes)
    }

    // ================= 中心端（Inquiry 扫描 / 主动连接） =================

    /// 经典蓝牙中心端：Inquiry 扫描 + 按 MAC 主动连接。
    pub struct ClassicCentral {
        scanning: Arc<AtomicBool>,
        generation: Arc<AtomicU64>,
        found: Arc<Mutex<Vec<FoundDevice>>>,
    }

    /// 取得经典蓝牙中心端；无适配器时返回明确错误（与 ble_central 对齐）。
    pub fn classic_central() -> Result<ClassicCentral, TransportError> {
        wsa_startup()?;
        // 探一下适配器是否存在（只拿句柄随即释放）
        unsafe {
            let (find, radio) = first_radio()?;
            close_radio(find, radio);
        }
        Ok(ClassicCentral {
            scanning: Arc::new(AtomicBool::new(false)),
            generation: Arc::new(AtomicU64::new(0)),
            found: Arc::new(Mutex::new(Vec::new())),
        })
    }

    impl ClassicCentral {
        /// 开始扫描：后台线程循环执行 Inquiry 并刷新快照（单轮约 10 秒，
        /// 界面侧每秒调 list_found 读最新一轮结果，与 BLE 轮询同构）。
        pub fn start_scan(&self) -> Result<(), TransportError> {
            if self.scanning.swap(true, Ordering::SeqCst) {
                return Ok(()); // 已在扫描
            }
            // 发现启停留痕（QA 269）：低频事件，出事时要能看出消失
            // 前应用有没有在对蓝牙栈做 Inquiry。只记真迁移。
            crate::probe::log("classic", "essential: 经典发现开始（Inquiry 扫描启动）");
            let gen = self.generation.fetch_add(1, Ordering::SeqCst) + 1;
            let scanning = self.scanning.clone();
            let generation = self.generation.clone();
            let found = self.found.clone();
            std::thread::spawn(move || {
                // SCANPROBE（仅日志）：每次扫描只 dump 第一轮 Inquiry 的原始全字段
                let mut dumped = false;
                // 本轮 Inquiry 是否已进入失败态（QA 269）：失败/恢复
                // 只在迁移时各记一行——适配器消失后每轮都会失败，
                // 逐轮记会刷屏，逐轮不记则消失前栈在报什么错无从查。
                let mut failing = false;
                // 首次发现序：跨轮保持列表顺序稳定，新设备追加在后，
                // 不许每轮按 Inquiry 返回序重排导致列表跳动（与 BLE 同口径）
                let mut order: Vec<String> = Vec::new();
                while scanning.load(Ordering::SeqCst) && generation.load(Ordering::SeqCst) == gen {
                    // 单轮失败（适配器忙等）不终止扫描，下一轮重试——与 BLE 轮询容错一致
                    match run_inquiry() {
                        Ok((mut devs, dump)) => {
                            if failing {
                                failing = false;
                                crate::probe::log("classic", "essential: 经典发现恢复正常");
                            }
                            if !dumped {
                                dumped = true;
                                dump.into_iter().for_each(crate::probe::push_line);
                            }
                            for d in &devs {
                                if !order.contains(&d.id) {
                                    order.push(d.id.clone());
                                }
                            }
                            let idx =
                                |id: &str| order.iter().position(|x| x == id).unwrap_or(usize::MAX);
                            devs.sort_by_key(|d| idx(&d.id));
                            if let Ok(mut slot) = found.lock() {
                                *slot = devs;
                            }
                        }
                        Err(e) => {
                            if !failing {
                                failing = true;
                                crate::probe::log(
                                    "classic",
                                    &format!(
                                        "essential: 经典发现本轮失败：{e}（后续轮次继续重试，只记首轮）"
                                    ),
                                );
                            }
                        }
                    }
                }
            });
            Ok(())
        }

        /// 停止扫描（当前轮 Inquiry 跑完后线程退出）。
        pub fn stop_scan(&self) -> Result<(), TransportError> {
            if self.scanning.swap(false, Ordering::SeqCst) {
                crate::probe::log("classic", "essential: 经典发现停止");
            }
            Ok(())
        }

        /// 此刻是否正在发现扫描（QA 269 看门狗附上下文用，只读）。
        pub fn is_scanning(&self) -> bool {
            self.scanning.load(Ordering::SeqCst)
        }

        /// 最新一轮 Inquiry 的设备快照：已在 inquiry 建表处过在场门（只滤
        /// 双基准读法下都明确古老的记住设备，见 heard_this_round）；是不是
        /// BlueLink 由连接后的服务层握手判定。返回前把 AEP 枚举缓存里的
        /// 信号按地址并入——只作用于出表设备（信号门），被滤掉的设备不
        /// 可能带格出现。AEP 并入只写 rssi、从不删表：缓存为空或查询无
        /// 结果时列表原样返回。
        pub fn list_found(&self) -> Result<Vec<FoundDevice>, TransportError> {
            let mut devs = self.found.lock().map(|f| f.clone()).unwrap_or_default();
            super::merge_aep_rssi(&mut devs, &|mac| {
                AEP_RSSI_CACHE
                    .lock()
                    .ok()
                    .and_then(|c| c.get(&mac).copied())
            });
            Ok(devs)
        }

        /// 连接指定设备：SOCKADDR_BTH 填 MAC + SPP UUID + port = 0，
        /// connect 时由系统经 SDP 解析对方 RFCOMM 通道（老版本客户端配方）。
        /// 连接成功后产出 Conn，之后走服务层连接码握手。
        pub async fn connect(&self, device_id: &str) -> Result<Conn, TransportError> {
            let mac = mac_from_device_id(device_id)
                .ok_or_else(|| TransportError::Ble("经典蓝牙设备地址无效".to_string()))?;
            tokio::task::spawn_blocking(move || connect_blocking(mac))
                .await
                .map_err(|e| TransportError::Ble(format!("经典蓝牙连接任务异常：{e}")))?
        }
    }

    fn connect_blocking(mac: u64) -> Result<Conn, TransportError> {
        wsa_startup()?;
        // 快速路径：UUID 直连（port = 0，系统经 SDP 解析对方通道）。
        match connect_uuid(mac) {
            Ok(conn) => Ok(conn),
            Err(e) => {
                // 仅 10049 且适配器在场才进阶梯：SDP 解析失败是栈内
                // 陈旧状态（12-15 日志：熄屏后恒 10049 秒拒，扫描正常、
                // 重建监听后重试仍 10049）。其余错误原样返回。
                let code = extract_wsa_code(&e.to_string());
                if code != Some(10049)
                    || !super::should_self_heal_classic(code, radio_present(), false)
                {
                    return Err(e);
                }
                // 阶梯（QA 311）：每阶显式 SDP 重查拿实时通道后直连。
                // 第 1 阶立即、第 2 阶等 5 秒再查——对端刚唤醒、SDP 服务
                // 未就绪时留时间；旧 QA 306 的 800ms 太短（12-15 对端
                // 约 20 秒后才真正可达）。至多两阶，不死循环。
                // QA 318：10110 时追加两阶——对端 SDP 暂无登记（刚唤醒
                // 未就绪）时两阶不够，追加第 3/4 阶（再等 10/15 秒，
                // 累计等到 30 秒）；非 10110 仍只跑两阶。
                crate::probe::log(
                    "classic",
                    "essential: 经典连接 10049，走 SDP 重查 + 显式通道直连阶梯",
                );
                let mut last_err = None;
                let mut extended = false;
                // QA 322：最近一阶失败是否为 SDP 未就绪（10110）——第 3 阶
                // 返回非 10110 后不许再进第 4 阶（只看 extended 会跑满四阶）。
                let mut last_not_ready = false;
                for (stage, wait) in [(1u32, 0u64), (2, 5), (3, 10), (4, 15)] {
                    if !ladder_continue(stage, extended, last_not_ready) {
                        break;
                    }
                    if wait > 0 {
                        std::thread::sleep(std::time::Duration::from_secs(wait));
                    }
                    match resolve_rfcomm_channel(mac) {
                        Ok(channel) => match connect_channel(mac, channel) {
                            Ok(conn) => {
                                crate::probe::log(
                                    "classic",
                                    &format!(
                                        "essential: 经典连接 10049 自愈成功（第 {stage} 阶，显式通道 {channel}）"
                                    ),
                                );
                                return Ok(conn);
                            }
                            Err(ce) => {
                                crate::probe::log(
                                    "classic",
                                    &format!(
                                        "经典连接 10049 自愈第 {stage} 阶显式通道直连失败：{ce}"
                                    ),
                                );
                                last_not_ready = is_sdp_not_ready(&ce);
                                last_err = Some(ce);
                            }
                        },
                        Err(se) => {
                            crate::probe::log(
                                "classic",
                                &format!("经典连接 10049 自愈第 {stage} 阶 SDP 重查失败：{se}"),
                            );
                            if !extended && is_sdp_not_ready(&se) {
                                extended = true;
                                crate::probe::log(
                                    "classic",
                                    "essential: 对端 SDP 暂无登记（WSA 错误 10110），疑似对端刚唤醒未就绪，延长等待至 30 秒",
                                );
                            }
                            last_not_ready = is_sdp_not_ready(&se);
                            last_err = Some(se);
                        }
                    }
                }
                // 阶梯最终错误若带 WSA 码则返回它（真实失败原因）；若只
                // 是无码的 SDP 解析错误，返回原始 10049，保留既有人话提示。
                let fin = last_err.expect("阶梯必有末错");
                if extract_wsa_code(&fin.to_string()).is_some() {
                    Err(fin)
                } else {
                    Err(e)
                }
            }
        }
    }

    /// UUID 直连：SOCKADDR_BTH 填 MAC + SPP UUID + port = 0，
    /// connect 时由系统经 SDP 解析对方 RFCOMM 通道（老版本配方）。
    fn connect_uuid(mac: u64) -> Result<Conn, TransportError> {
        wsa_startup()?;
        unsafe {
            let sock = socket(AF_BTH as i32, SOCK_STREAM, BTHPROTO_RFCOMM as i32);
            if sock == INVALID_SOCKET {
                return Err(wsa_err("创建 socket"));
            }
            let mut sa = SOCKADDR_BTH::default();
            sa.addressFamily = AF_BTH;
            sa.btAddr = mac;
            sa.serviceClassId = SPP_GUID;
            sa.port = 0; // port = 0 + 服务 UUID：系统经 SDP 解析对方通道（老版本配方）
            let r = connect(
                sock,
                std::ptr::addr_of!(sa) as *const SOCKADDR,
                std::mem::size_of::<SOCKADDR_BTH>() as i32,
            );
            if r == SOCKET_ERROR {
                let e = wsa_err("连接");
                closesocket(sock);
                return Err(e);
            }
            Ok(conn_from_socket(
                sock,
                format!("classic:{}", mac_to_string(mac)),
            ))
        }
    }

    /// 显式通道直连：SOCKADDR_BTH 填 MAC + 显式 RFCOMM 通道，
    /// serviceClassId 置零 GUID，绕开系统 SDP 解析。
    fn connect_channel(mac: u64, channel: u32) -> Result<Conn, TransportError> {
        wsa_startup()?;
        unsafe {
            let sock = socket(AF_BTH as i32, SOCK_STREAM, BTHPROTO_RFCOMM as i32);
            if sock == INVALID_SOCKET {
                return Err(wsa_err("创建 socket"));
            }
            let mut sa = SOCKADDR_BTH::default();
            sa.addressFamily = AF_BTH;
            sa.btAddr = mac;
            sa.serviceClassId = GUID::default();
            sa.port = channel;
            let r = connect(
                sock,
                std::ptr::addr_of!(sa) as *const SOCKADDR,
                std::mem::size_of::<SOCKADDR_BTH>() as i32,
            );
            if r == SOCKET_ERROR {
                let e = wsa_err("显式通道连接");
                closesocket(sock);
                return Err(e);
            }
            Ok(conn_from_socket(
                sock,
                format!("classic:{}", mac_to_string(mac)),
            ))
        }
    }

    /// 显式 SDP 重查（QA 311）：带 LUP_FLUSHCACHE 绕过缓存，问对端
    /// 的 SPP 服务现在挂在哪个 RFCOMM 通道上。微软配方：
    /// WSAQUERYSETW 填 SPP UUID + NS_BTH + 对端地址字符串；
    /// WSALookupServiceBeginW(LUP_FLUSHCACHE)，
    /// WSALookupServiceNextW(LUP_RETURN_ADDR)，从 lpcsaBuffer[0]
    /// 的 RemoteAddr 取 SOCKADDR_BTH.port。
    fn resolve_rfcomm_channel(mac: u64) -> Result<u32, TransportError> {
        wsa_startup()?;
        unsafe {
            let addr_str = mac_to_string(mac);
            let mut addr_wide: Vec<u16> = addr_str.encode_utf16().chain([0]).collect();
            let mut query = WSAQUERYSETW::default();
            query.dwSize = std::mem::size_of::<WSAQUERYSETW>() as u32;
            query.lpServiceClassId = &SPP_GUID as *const GUID as *mut GUID;
            query.dwNameSpace = NS_BTH;
            query.dwNumberOfCsAddrs = 0;
            query.lpszContext = addr_wide.as_mut_ptr();
            let mut handle = 0usize;
            let begin = WSALookupServiceBeginW(
                &query,
                LUP_FLUSHCACHE,
                &mut handle as *mut usize as *mut HANDLE,
            );
            if begin == SOCKET_ERROR {
                return Err(wsa_err("SDP 查询开始"));
            }
            let mut buf_len: u32 = 8192;
            let mut buf = vec![0u8; buf_len as usize];
            let mut result = WSALookupServiceNextW(
                handle as HANDLE,
                LUP_RETURN_ADDR,
                &mut buf_len,
                buf.as_mut_ptr() as *mut WSAQUERYSETW,
            );
            if result == SOCKET_ERROR {
                let code = WSAGetLastError();
                if code == WSAEFAULT {
                    // 缓冲不够：按返回长度放大后重试一次。
                    buf = vec![0u8; buf_len as usize];
                    result = WSALookupServiceNextW(
                        handle as HANDLE,
                        LUP_RETURN_ADDR,
                        &mut buf_len,
                        buf.as_mut_ptr() as *mut WSAQUERYSETW,
                    );
                }
                if result == SOCKET_ERROR {
                    let e = if WSAGetLastError() == WSASERVICE_NOT_FOUND {
                        TransportError::Ble(format!(
                            "SDP 查询未找到对方 SPP 服务（对端地址 {addr_str}）"
                        ))
                    } else {
                        wsa_err("SDP 查询")
                    };
                    WSALookupServiceEnd(handle as HANDLE);
                    return Err(e);
                }
            }
            let set = &*(buf.as_ptr() as *const WSAQUERYSETW);
            let channel = if !set.lpcsaBuffer.is_null() && set.dwNumberOfCsAddrs > 0 {
                let cs = &*set.lpcsaBuffer;
                let bth = &*(cs.RemoteAddr.lpSockaddr as *const SOCKADDR_BTH);
                bth.port
            } else {
                0
            };
            WSALookupServiceEnd(handle as HANDLE);
            if !is_valid_rfcomm_channel(channel) {
                return Err(TransportError::Ble(format!(
                    "SDP 查询返回非法 RFCOMM 通道 {channel}（对端地址 {addr_str}）"
                )));
            }
            Ok(channel)
        }
    }

    /// SYSTEMTIME → civil 秒（字段非法/年为 0 时 None），口径见
    /// civil_to_unix_secs 的说明。
    fn systemtime_to_civil_secs(t: &windows_sys::Win32::Foundation::SYSTEMTIME) -> Option<i64> {
        civil_to_unix_secs(
            i32::from(t.wYear),
            u32::from(t.wMonth),
            u32::from(t.wDay),
            u32::from(t.wHour),
            u32::from(t.wMinute),
            u32::from(t.wSecond),
        )
    }

    /// 执行一轮经典 Inquiry（阻塞，约 10 秒），返回本轮发现的全部设备。
    /// 参数照老版本：已认证/已记住/未知/已连接全返回 + 发起 Inquiry，不按服务过滤。
    fn run_inquiry() -> Result<(Vec<FoundDevice>, Vec<String>), TransportError> {
        unsafe {
            let (find_radio, radio) = first_radio()?;
            let result = inquiry_on_radio(radio);
            close_radio(find_radio, radio);
            result
        }
    }

    /// # Safety
    /// radio 必须是有效的蓝牙适配器句柄。
    unsafe fn inquiry_on_radio(
        radio: HANDLE,
    ) -> Result<(Vec<FoundDevice>, Vec<String>), TransportError> {
        // 本轮开始时刻（在场门的判定界）：UTC 与本地两个基准都取——
        // stLastSeen 的基准经真机实证不稳定（见 heard_this_round 说明），
        // 门在两种读法下各判一次，任一新鲜即放行。任一侧取不到时用另一
        // 侧兜底；两侧都取不到时用 0——此时窗口判定会全部放行，退回旧
        // 行为而不是误杀全部设备。
        let mut utc_st = windows_sys::Win32::Foundation::SYSTEMTIME::default();
        GetSystemTime(&mut utc_st);
        let mut local_st = windows_sys::Win32::Foundation::SYSTEMTIME::default();
        GetLocalTime(&mut local_st);
        let round_start_utc = systemtime_to_civil_secs(&utc_st);
        let round_start_local = systemtime_to_civil_secs(&local_st);
        let (round_start_utc, round_start_local) = match (round_start_utc, round_start_local) {
            (Some(u), Some(l)) => (u, l),
            (Some(u), None) => (u, u),
            (None, Some(l)) => (l, l),
            (None, None) => (0, 0),
        };
        let mut params: BLUETOOTH_DEVICE_SEARCH_PARAMS = std::mem::zeroed();
        params.dwSize = std::mem::size_of::<BLUETOOTH_DEVICE_SEARCH_PARAMS>() as u32;
        params.fReturnAuthenticated = 1;
        params.fReturnRemembered = 1;
        params.fReturnUnknown = 1;
        params.fReturnConnected = 1;
        params.fIssueInquiry = 1; // 执行经典 Inquiry（与 BLE 广播扫描是两套独立过程）
        params.cTimeoutMultiplier = INQUIRY_TIMEOUT_MULTIPLIER;
        params.hRadio = radio;

        let mut info = BLUETOOTH_DEVICE_INFO::default();
        info.dwSize = std::mem::size_of::<BLUETOOTH_DEVICE_INFO>() as u32;
        let find = BluetoothFindFirstDevice(&params, &mut info);
        if find.is_null() {
            // 一台设备都没有时返回 NULL，不算故障
            return Ok((
                Vec::new(),
                vec![
                    "SCANPROBE 经典Inquiry 一节开始：本轮 0 台（原始结构全字段）".to_string(),
                    "SCANPROBE 经典Inquiry 一节结束".to_string(),
                ],
            ));
        }
        let mut out: Vec<FoundDevice> = Vec::new();
        let mut raws: Vec<BLUETOOTH_DEVICE_INFO> = Vec::new();
        let mut filtered_out = 0usize; // 在场门滤掉的「记住但本轮未应答」台数
        loop {
            let mac = info.Address.Anonymous.ullLong;
            let id = device_id(mac);
            if !raws.iter().any(|r| r.Address.Anonymous.ullLong == mac) {
                raws.push(info);
            }
            // 在场门：只拦双基准读法下都明确古老的记住设备（判定与实证
            // 依据见 heard_this_round 说明；SCANPROBE dump 仍保留全量
            // 原始数据，仅日志）。信号门随之成立：list_found 的 AEP 并入
            // 只作用于出表后的设备，不出表者不可能带格出现。
            let last_seen = systemtime_to_civil_secs(&info.stLastSeen);
            if !heard_this_round(
                last_seen,
                info.fConnected != 0,
                round_start_utc,
                round_start_local,
            ) {
                filtered_out += 1;
                info = BLUETOOTH_DEVICE_INFO::default();
                info.dwSize = std::mem::size_of::<BLUETOOTH_DEVICE_INFO>() as u32;
                if BluetoothFindNextDevice(find, &mut info) == 0 {
                    break;
                }
                continue;
            }
            if !out.iter().any(|d: &FoundDevice| d.id == id) {
                let end = info
                    .szName
                    .iter()
                    .position(|&c| c == 0)
                    .unwrap_or(info.szName.len());
                let name = String::from_utf16_lossy(&info.szName[..end]);
                out.push(FoundDevice {
                    id,
                    name: if name.trim().is_empty() {
                        "未知设备".to_string()
                    } else {
                        name
                    },
                    rssi: None, // 经典 Inquiry 不提供信号强度
                    // 已配对（fAuthenticated）或系统已记住（fRemembered）的设备
                    paired: info.fRemembered != 0 || info.fAuthenticated != 0,
                });
            }
            info = BLUETOOTH_DEVICE_INFO::default();
            info.dwSize = std::mem::size_of::<BLUETOOTH_DEVICE_INFO>() as u32;
            if BluetoothFindNextDevice(find, &mut info) == 0 {
                break;
            }
        }
        BluetoothFindDeviceClose(find);
        // SCANPROBE（仅日志）：本轮每台设备的原始结构逐字段分段
        let mut dump = vec![format!(
            "SCANPROBE 经典Inquiry 一节开始：本轮 {} 台（原始结构全字段）",
            raws.len()
        )];
        for raw in &raws {
            dump.extend(dump_inquiry_device(raw));
        }
        dump.push(format!(
            "SCANPROBE 在场门：本轮原始 {} 台，滤掉记住未应答 {} 台，列表保留 {} 台",
            raws.len(),
            filtered_out,
            out.len()
        ));
        dump.push("SCANPROBE 经典Inquiry 一节结束".to_string());
        Ok((out, dump))
    }

    /// 把一台 Inquiry 设备的 BLUETOOTH_DEVICE_INFO 全字段 dump 成 SCANPROBE 分段行。
    fn dump_inquiry_device(info: &BLUETOOTH_DEVICE_INFO) -> Vec<String> {
        // Address 是联合体，读 ullLong 需 unsafe（调用方保证结构有效）
        let mac = mac_to_string(unsafe { info.Address.Anonymous.ullLong });
        let end = info
            .szName
            .iter()
            .position(|&c| c == 0)
            .unwrap_or(info.szName.len());
        let name = String::from_utf16_lossy(&info.szName[..end]);
        let cod = info.ulClassofDevice;
        let systime = |t: &windows_sys::Win32::Foundation::SYSTEMTIME| -> String {
            if t.wYear == 0 {
                "（空）".to_string()
            } else {
                format!(
                    "{:04}-{:02}-{:02} {:02}:{:02}:{:02}",
                    t.wYear, t.wMonth, t.wDay, t.wHour, t.wMinute, t.wSecond
                )
            }
        };
        vec![
            format!("SCANPROBE 设备开始 [classic-inquiry] {mac}"),
            format!("SCANPROBE 地址={mac}"),
            format!(
                "SCANPROBE 名称={}",
                if name.trim().is_empty() {
                    "（空）".to_string()
                } else {
                    name
                }
            ),
            format!("SCANPROBE CoD原始=0x{cod:06X}"),
            format!("SCANPROBE CoD大类={}", (cod >> 8) & 0x1F),
            format!("SCANPROBE CoD小类={}", (cod >> 2) & 0x3F),
            format!("SCANPROBE CoD服务位=0x{:03X}", (cod >> 13) & 0x7FF),
            format!("SCANPROBE 已认证={}", info.fAuthenticated != 0),
            format!("SCANPROBE 已记住={}", info.fRemembered != 0),
            format!("SCANPROBE 已连接={}", info.fConnected != 0),
            format!("SCANPROBE 最近见过={}", systime(&info.stLastSeen)),
            format!("SCANPROBE 最近使用={}", systime(&info.stLastUsed)),
            format!("SCANPROBE 设备结束 [classic-inquiry] {mac}"),
        ]
    }

    // ================= 服务端（RFCOMM 监听 / SDP 注册） =================

    struct ServerShared {
        listen_sock: Mutex<Option<SOCKET>>,
        /// getsockname 取回的实际绑定地址，注销 SDP 时重建查询集用；
        /// QA 306 重建监听后更新为新绑定地址。
        local_sa: Mutex<SOCKADDR_BTH>,
        registered: AtomicBool,
        /// 入站连接发送端：重建监听（QA 306）时新 accept 线程复用
        /// 同一通道，应用层入站接收任务无感知。
        inbound_tx: mpsc::Sender<Conn>,
        /// 监听代际：重建/stop 时递增，旧 accept 线程据此静默退出
        /// （不误报 accept 出错、不与新线程抢同一 socket）。
        gen: AtomicU64,
    }

    /// 经典蓝牙服务端句柄：RFCOMM 监听中，SPP 服务已（尝试）注册到系统 SDP。
    pub struct ClassicServer {
        shared: Arc<ServerShared>,
    }

    impl ClassicServer {
        /// 本机 SPP 服务是否已成功注册到系统 SDP。
        /// 注册失败时对方按 SPP UUID 找不到本机（老版本同样在注册失败时保留监听）。
        pub fn is_registered(&self) -> bool {
            self.shared.registered.load(Ordering::SeqCst)
        }

        /// 停止服务：注销 SDP 记录并关闭监听 socket（accept 线程随之退出）。
        pub fn stop(&self) {
            self.shared.gen.fetch_add(1, Ordering::SeqCst);
            if self.shared.registered.swap(false, Ordering::SeqCst) {
                if let Ok(sa) = self.shared.local_sa.lock() {
                    let _ = set_service(&sa, RNRSERVICE_DELETE);
                }
            }
            if let Ok(mut slot) = self.shared.listen_sock.lock() {
                if let Some(sock) = slot.take() {
                    unsafe {
                        shutdown(sock, SD_BOTH);
                        closesocket(sock);
                    }
                }
            }
        }

        /// 重建监听与 SDP 注册（QA 306）：睡眠唤醒/10049 自愈时调用。
        /// 旧监听 socket 与 SDP 记录是睡眠前建立的，唤醒后无线电
        /// 重新枚举，旧状态失效（双机日志：唤醒后 connect 恒 10049、
        /// 重启应用必好）；进程内整套重建等价于新进程的初始化，
        /// 用户无须重启应用。入站通道不变，应用层无感知。
        pub fn restart(&self) -> Result<(), TransportError> {
            crate::probe::log(
                "classic",
                "essential: 经典服务端重建监听与 SDP 注册（QA 306 睡眠唤醒/自愈）",
            );
            self.stop();
            wsa_startup()?;
            unsafe {
                let sock = socket(AF_BTH as i32, SOCK_STREAM, BTHPROTO_RFCOMM as i32);
                if sock == INVALID_SOCKET {
                    let e = wsa_err("重建服务端 socket");
                    crate::probe::log("classic", &format!("essential: 经典服务端重建失败：{e}"));
                    return Err(e);
                }
                // QA 311：stop() 已先关旧监听（shutdown + closesocket），但旧
                // accept 线程可能仍卡在 accept() 里、内核端口释放有瞬时
                // 延迟——12-15 日志：重建第 1 次撞 10048、2 秒后重试即成。
                // bind 本身短间隔重试吸收该竞态（5 次 × 200ms），不许
                // 一击失败就把重建判死；最终失败才记 essential 交外层退避。
                let mut bound = None;
                let mut last_err = None;
                for attempt in 1..=5u32 {
                    match bind_listen_getname(sock) {
                        Ok(b) => {
                            bound = Some(b);
                            break;
                        }
                        Err(e) => {
                            if attempt == 1 {
                                crate::probe::log(
                                    "classic",
                                    &format!("经典服务端重建 bind 暂撞 {e}，短间隔重试"),
                                );
                            }
                            last_err = Some(e);
                            if attempt < 5 {
                                std::thread::sleep(std::time::Duration::from_millis(200));
                            }
                        }
                    }
                }
                let bound = match bound {
                    Some(b) => b,
                    None => {
                        let e = last_err.expect("bind 五次全败必有错");
                        closesocket(sock);
                        crate::probe::log(
                            "classic",
                            &format!("essential: 经典服务端重建失败：{e}"),
                        );
                        return Err(e);
                    }
                };
                let registered = set_service(&bound, RNRSERVICE_REGISTER).is_ok();
                if let Ok(mut sa) = self.shared.local_sa.lock() {
                    *sa = bound;
                }
                self.shared.registered.store(registered, Ordering::SeqCst);
                if let Ok(mut slot) = self.shared.listen_sock.lock() {
                    *slot = Some(sock);
                }
                let gen = self.shared.gen.load(Ordering::SeqCst);
                let accept_shared = self.shared.clone();
                let tx = self.shared.inbound_tx.clone();
                std::thread::spawn(move || accept_loop(accept_shared, tx, gen));
                crate::probe::log(
                    "classic",
                    &format!(
                        "essential: 经典服务端重建完成（SDP 注册{}）",
                        if registered {
                            "成功"
                        } else {
                            "失败，监听保留"
                        }
                    ),
                );
                Ok(())
            }
        }
    }

    /// 刷新进程内经典栈视图（QA 306 自愈前置）：重新 WSAStartup
    /// （引用计数 +1，与既有口径一致从不 Cleanup）并重新枚举一遍
    /// 无线电后立即释放，逼栈按唤醒后的无线电状态重建进程级视图。
    /// 返回适配器此刻是否在场。
    pub fn refresh_classic_stack() -> bool {
        let _ = wsa_startup();
        radio_present()
    }

    /// 启动经典蓝牙服务端：同步完成 bind / listen / SDP 注册，失败如实返回错误。
    /// 与 BLE 服务端并行存在，哪个通道连进来就走哪个，服务层不区分。
    /// 返回句柄与入站连接接收端：每个连入的对端产生一个 Conn。
    pub fn start_classic_server() -> Result<(ClassicServer, mpsc::Receiver<Conn>), TransportError> {
        wsa_startup()?;
        unsafe {
            let sock = socket(AF_BTH as i32, SOCK_STREAM, BTHPROTO_RFCOMM as i32);
            if sock == INVALID_SOCKET {
                return Err(wsa_err("创建服务端 socket"));
            }
            let bound = match bind_listen_getname(sock) {
                Ok(b) => b,
                Err(e) => {
                    closesocket(sock);
                    return Err(e);
                }
            };
            // 向系统 SDP 注册标准 SPP 服务，客户端才能按 UUID 找到本机（老版本关键一步）。
            // 注册失败不致命：状态经 ClassicServer::is_registered 如实上报，监听继续。
            let registered = set_service(&bound, RNRSERVICE_REGISTER).is_ok();
            let (inbound_tx, inbound_rx) = mpsc::channel::<Conn>(4);
            let shared = Arc::new(ServerShared {
                listen_sock: Mutex::new(Some(sock)),
                local_sa: Mutex::new(bound),
                registered: AtomicBool::new(registered),
                inbound_tx: inbound_tx.clone(),
                gen: AtomicU64::new(0),
            });
            let accept_shared = shared.clone();
            std::thread::spawn(move || accept_loop(accept_shared, inbound_tx, 0));
            Ok((ClassicServer { shared }, inbound_rx))
        }
    }

    /// bind（端口 7）→ listen → getsockname 取回实际绑定地址（老版本同序）。
    ///
    /// # Safety
    /// sock 必须是刚创建的 AF_BTH socket。
    unsafe fn bind_listen_getname(sock: SOCKET) -> Result<SOCKADDR_BTH, TransportError> {
        let mut sa = SOCKADDR_BTH::default();
        sa.addressFamily = AF_BTH;
        sa.port = SERVER_PORT; // btAddr = 0：任意本地适配器，与老版本一致
        if bind(
            sock,
            std::ptr::addr_of!(sa) as *const SOCKADDR,
            std::mem::size_of::<SOCKADDR_BTH>() as i32,
        ) == SOCKET_ERROR
        {
            return Err(wsa_err("绑定端口"));
        }
        if listen(sock, 5) == SOCKET_ERROR {
            return Err(wsa_err("监听"));
        }
        let mut bound = SOCKADDR_BTH::default();
        let mut len = std::mem::size_of::<SOCKADDR_BTH>() as i32;
        if getsockname(
            sock,
            std::ptr::addr_of_mut!(bound) as *mut SOCKADDR,
            &mut len,
        ) == SOCKET_ERROR
        {
            return Err(wsa_err("获取本地地址"));
        }
        Ok(bound)
    }

    fn accept_loop(shared: Arc<ServerShared>, inbound_tx: mpsc::Sender<Conn>, gen: u64) {
        loop {
            // QA 306：监听已重建/stop（代际变化）时旧线程静默退出
            if shared.gen.load(Ordering::SeqCst) != gen {
                break;
            }
            let listen_sock = match shared.listen_sock.lock() {
                Ok(slot) => match *slot {
                    Some(s) => s,
                    None => break, // stop() 已关
                },
                Err(_) => break,
            };
            let mut peer_sa = SOCKADDR_BTH::default();
            let mut len = std::mem::size_of::<SOCKADDR_BTH>() as i32;
            let client = unsafe {
                accept(
                    listen_sock,
                    std::ptr::addr_of_mut!(peer_sa) as *mut SOCKADDR,
                    &mut len,
                )
            };
            if client == INVALID_SOCKET {
                // stop() 关监听 socket 时 accept 在此失败退出，属正常
                // 收尾、不记；监听 socket 还在册却是 accept 失败（适
                // 配器消失等）必须留痕（QA 269）：服务端在出事时是
                // 死是活，过去完全看不出来。
                let stopped = shared.gen.load(Ordering::SeqCst) != gen
                    || shared
                        .listen_sock
                        .lock()
                        .map(|slot| slot.is_none())
                        .unwrap_or(false);
                if !stopped {
                    let code = unsafe { WSAGetLastError() };
                    crate::probe::log(
                        "classic",
                        &format!("essential: 经典服务端 accept 出错（WSA 错误 {code}），监听结束"),
                    );
                }
                break;
            }
            let conn =
                conn_from_socket(client, format!("classic:{}", mac_to_string(peer_sa.btAddr)));
            if inbound_tx.blocking_send(conn).is_err() {
                break; // 应用已退出
            }
        }
    }

    /// 向系统 SDP 注册/注销 SPP 服务（WSAQUERYSET 组法照老版本 BluetoothServer：
    /// 服务名 BlueLink Server、CSADDR 的 Local/Remote 都填 getsockname 的绑定地址）。
    fn set_service(local_sa: &SOCKADDR_BTH, op: WSAESETSERVICEOP) -> Result<(), TransportError> {
        unsafe {
            let mut name: Vec<u16> = "BlueLink Server"
                .encode_utf16()
                .chain(std::iter::once(0))
                .collect();
            let mut comment: Vec<u16> = "BlueLink Bluetooth Service"
                .encode_utf16()
                .chain(std::iter::once(0))
                .collect();
            let mut guid = SPP_GUID;
            let sa_ptr = local_sa as *const SOCKADDR_BTH as *mut SOCKADDR;
            let mut csa = CSADDR_INFO::default();
            csa.iSocketType = SOCK_STREAM;
            csa.iProtocol = BTHPROTO_RFCOMM as i32;
            csa.LocalAddr.lpSockaddr = sa_ptr;
            csa.LocalAddr.iSockaddrLength = std::mem::size_of::<SOCKADDR_BTH>() as i32;
            csa.RemoteAddr.lpSockaddr = sa_ptr;
            csa.RemoteAddr.iSockaddrLength = std::mem::size_of::<SOCKADDR_BTH>() as i32;

            let mut qs = WSAQUERYSETW::default();
            qs.dwSize = std::mem::size_of::<WSAQUERYSETW>() as u32;
            qs.lpszServiceInstanceName = name.as_mut_ptr();
            qs.lpszComment = comment.as_mut_ptr();
            qs.lpServiceClassId = &mut guid;
            qs.dwNameSpace = NS_BTH;
            qs.dwNumberOfCsAddrs = 1;
            qs.lpcsaBuffer = &mut csa;
            if WSASetServiceW(&qs, op, 0) == SOCKET_ERROR {
                return Err(wsa_err(if op == RNRSERVICE_REGISTER {
                    "注册 SDP 服务"
                } else {
                    "注销 SDP 服务"
                }));
            }
            Ok(())
        }
    }

    // ---------- SCANPROBE：AEP 属性探针 + 经典信号数据通路 ----------
    // 背景：经典 Inquiry 的结果结构 BLUETOOTH_DEVICE_INFO 没有 RSSI 字段，
    // 驱动层 BTH_DEVICE_INFO / BTH_RADIO_IN_RANGE 同样没有，WinRT 经典
    // BluetoothDevice 类也没有信号属性。唯一出路是 AEP 属性
    // System.Devices.Aep.SignalStrength——2026-11-19 用户真机日志已定案：
    // 已配对电脑确实带值（未连接时 -42 为标准 dBm 刻度；已连接时报 5，
    // 疑为连接态相对刻度）。自 v2.5.0 起本节从「仅日志探针」转正为数据
    // 通路：枚举时把 (DeviceAddress, SignalStrength) 原始值写入
    // AEP_RSSI_CACHE，list_found 按地址并入（刻度护栏在 merge_aep_rssi）。
    // SCANPROBE 全字段 dump 保留：>-25 的相对刻度样本靠它继续积累，
    // 也便于日后复查 AEP 还给了什么。60 秒节流沿用，不拖慢扫描出表。
    // 属性申请走防御式（choose_aep_props + 枚举降级链）：v2.4.0 首测时整组
    // 申请被一个不存在的键 ModelNumber 拖垮（0x8002802B），本轮起坏键只会被
    // 逐个剔除并记日志，AEP 一节必有产出。

    static AEP_PROBE_RUNNING: AtomicBool = AtomicBool::new(false);
    static AEP_PROBE_LAST_RUN: AtomicU64 = AtomicU64::new(0);

    /// AEP 信号缓存：MAC(u64) → SignalStrength 原始值（未过刻度护栏的原值，
    /// 护栏在合并时应用）。由 AEP 枚举（60 秒节流）刷新，list_found 读取。
    static AEP_RSSI_CACHE: std::sync::LazyLock<Mutex<std::collections::HashMap<u64, i32>>> =
        std::sync::LazyLock::new(|| Mutex::new(std::collections::HashMap::new()));

    /// AEP 核心键：逐项与微软官方《Device information properties》的
    /// AssociationEndpoint 属性表核对无误；探针的重点 SignalStrength 在此组，
    /// 降级重试时以此组保底。
    const AEP_PROPS_CORE: &[&str] = &[
        "System.Devices.Aep.SignalStrength",
        "System.Devices.Aep.IsPaired",
        "System.Devices.Aep.CanPair",
        "System.Devices.Aep.IsConnected",
        "System.Devices.Aep.IsPresent",
        "System.Devices.Aep.DeviceAddress",
    ];

    /// AEP 扩展键：同样逐项核对官方属性表，与核心键分开申请，单个坏键只会被
    /// 剔除、不会连累整组枚举。
    /// 注：v2.4.0 及之前曾申请 `System.Devices.Aep.ModelNumber`——官方属性表里
    /// 根本没有这个键（型号只有 ModelId（GUID）/ ModelName（String）两个键），
    /// 它就是让整组枚举报「Property key syntax error」(0x8002802B)、AEP 一节
    /// 一条没产出的坏键（用户 2026-11-19 真机日志实证），本轮已剔除并改用
    /// ModelId / ModelName。
    const AEP_PROPS_EXT: &[&str] = &[
        "System.Devices.Aep.AepId",
        "System.Devices.Aep.Category",
        "System.Devices.Aep.ContainerId",
        "System.Devices.Aep.Manufacturer",
        "System.Devices.Aep.ModelId",
        "System.Devices.Aep.ModelName",
        "System.Devices.Aep.ProtocolId",
        "System.ItemNameDisplay",
    ];

    /// 启动一次 AEP 探针（后台线程；60 秒内重复调用直接跳过）。
    pub fn spawn_aep_probe() {
        let now = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map(|d| d.as_secs())
            .unwrap_or(0);
        if AEP_PROBE_RUNNING.swap(true, Ordering::SeqCst) {
            return;
        }
        if now.saturating_sub(AEP_PROBE_LAST_RUN.load(Ordering::SeqCst)) < 60 {
            AEP_PROBE_RUNNING.store(false, Ordering::SeqCst);
            return;
        }
        AEP_PROBE_LAST_RUN.store(now, Ordering::SeqCst);
        std::thread::spawn(move || {
            match run_aep_probe() {
                Ok(lines) => lines.into_iter().for_each(crate::probe::push_line),
                Err(e) => crate::probe::push_line(format!("SCANPROBE WinRT-AEP 枚举失败：{e}")),
            }
            AEP_PROBE_RUNNING.store(false, Ordering::SeqCst);
        });
    }

    /// 试建一个带给定附加属性的 DeviceWatcher（不启动）：创建期即解析属性键，
    /// 键不合法时在此报错——用来逐键/逐组校验，避免坏键连累整组枚举。
    fn aep_watcher_creates(selector: &windows::core::HSTRING, keys: &[&str]) -> Result<(), String> {
        use windows::core::HSTRING;
        use windows::Devices::Enumeration::DeviceInformation;
        let props: windows_collections::IIterable<HSTRING> = keys
            .iter()
            .map(|s| HSTRING::from(*s))
            .collect::<Vec<_>>()
            .into();
        DeviceInformation::CreateWatcherAqsFilterAndAdditionalProperties(selector, &props)
            .map(|_| ())
            .map_err(|e| e.to_string())
    }

    /// 防御式选定本轮申请的属性集：先整组（核心+扩展）试建；不行则核心组打底、
    /// 扩展键逐个增补校验；再不行则全部键逐个校验。被判无效的键逐个记一行
    /// 「SCANPROBE AEP 属性键无效：<键>」，保证坏键永远只影响它自己。
    /// 返回 (最终属性集, 说明行)。
    fn choose_aep_props(selector: &windows::core::HSTRING) -> (Vec<&'static str>, Vec<String>) {
        let mut notes = Vec::new();
        let all: Vec<&'static str> = AEP_PROPS_CORE
            .iter()
            .chain(AEP_PROPS_EXT.iter())
            .copied()
            .collect();
        // 第一级：整组试建，成功就整组用
        if aep_watcher_creates(selector, &all).is_ok() {
            return (all, notes);
        }
        // 第二级：核心组打底，扩展键逐个增补
        if aep_watcher_creates(selector, AEP_PROPS_CORE).is_ok() {
            let mut accepted: Vec<&'static str> = AEP_PROPS_CORE.to_vec();
            for key in AEP_PROPS_EXT {
                let mut trial = accepted.clone();
                trial.push(key);
                if aep_watcher_creates(selector, &trial).is_ok() {
                    accepted.push(key);
                } else {
                    notes.push(format!("SCANPROBE AEP 属性键无效：{key}"));
                }
            }
            return (accepted, notes);
        }
        // 第三级：核心组整组都建不出来——全部键逐个校验，只留能用的
        let mut accepted: Vec<&'static str> = Vec::new();
        for key in all {
            if aep_watcher_creates(selector, &[key]).is_ok() {
                accepted.push(key);
            } else {
                notes.push(format!("SCANPROBE AEP 属性键无效：{key}"));
            }
        }
        (accepted, notes)
    }

    /// 探针主流程：选定属性集 → 枚举；枚举失败则逐级降级（已选集 → 核心键组
    /// → 空属性集），保证 AEP 一节必有产出；只有连裸枚举都失败才整体报错。
    fn run_aep_probe() -> Result<Vec<String>, String> {
        use windows::Devices::Bluetooth::BluetoothDevice;
        use windows::Win32::System::Com::{CoInitializeEx, CoUninitialize, COINIT_MULTITHREADED};

        // WinRT 要求线程先初始化 COM（MTA）；本线程专用，结束时反初始化。
        unsafe {
            let _ = CoInitializeEx(None, COINIT_MULTITHREADED);
        }
        let body = || -> Result<Vec<String>, String> {
            let selector = BluetoothDevice::GetDeviceSelector().map_err(|e| e.to_string())?;
            let (props, mut out) = choose_aep_props(&selector);
            match enumerate_aep(&selector, &props) {
                Ok(lines) => {
                    out.extend(lines);
                    Ok(out)
                }
                Err(e) => {
                    if props.is_empty() {
                        return Err(e);
                    }
                    out.push(format!("SCANPROBE WinRT-AEP 枚举失败：{e}"));
                    // 降级一：只用核心键（与已选集取交集，已选集本身即核心子集时跳过）
                    let core: Vec<&'static str> = props
                        .iter()
                        .copied()
                        .filter(|k| AEP_PROPS_CORE.contains(k))
                        .collect();
                    if core.len() < props.len() {
                        out.push("SCANPROBE WinRT-AEP 降级：改用核心键组重试".to_string());
                        match enumerate_aep(&selector, &core) {
                            Ok(lines) => {
                                out.extend(lines);
                                return Ok(out);
                            }
                            Err(e2) => {
                                out.push(format!("SCANPROBE WinRT-AEP 核心键组枚举失败：{e2}"))
                            }
                        }
                    }
                    // 降级二：空属性集裸枚举，无论如何要把一节产出来
                    out.push("SCANPROBE WinRT-AEP 降级：改用空属性集重试".to_string());
                    match enumerate_aep(&selector, &[]) {
                        Ok(lines) => {
                            out.extend(lines);
                            Ok(out)
                        }
                        Err(e3) => Err(format!("全部降级均失败，最后错误：{e3}")),
                    }
                }
            }
        };
        let result = body();
        unsafe {
            CoUninitialize();
        }
        result
    }

    /// 用给定属性集跑一轮 DeviceWatcher 枚举并逐项 dump（阻塞，最长约 15 秒）。
    fn enumerate_aep(
        selector: &windows::core::HSTRING,
        props: &[&'static str],
    ) -> Result<Vec<String>, String> {
        use windows::core::{Ref, HSTRING};
        use windows::Devices::Enumeration::{DeviceInformation, DeviceWatcher};
        use windows::Foundation::TypedEventHandler;

        // 申请附加属性：windows 0.61 绑定要 IIterable<HSTRING>，由 Vec 转换
        let props_param: windows_collections::IIterable<HSTRING> = props
            .iter()
            .map(|s| HSTRING::from(*s))
            .collect::<Vec<_>>()
            .into();
        let watcher = DeviceInformation::CreateWatcherAqsFilterAndAdditionalProperties(
            selector,
            &props_param,
        )
        .map_err(|e| e.to_string())?;
        let collected: Arc<Mutex<Vec<String>>> = Arc::new(Mutex::new(Vec::new()));
        let (tx, rx) = std::sync::mpsc::channel::<()>();
        let c2 = collected.clone();
        let dump_props: Vec<&'static str> = props.to_vec();
        watcher
            .Added(&TypedEventHandler::new(
                move |_sender: Ref<DeviceWatcher>, info: Ref<DeviceInformation>| {
                    if let Some(info) = info.as_ref() {
                        // 数据通路：地址 + 信号原始值进缓存，供 list_found 按址并入
                        if let (Some(addr), Some(sig)) = (
                            aep_prop_string(info, "System.Devices.Aep.DeviceAddress"),
                            aep_prop_i32(info, "System.Devices.Aep.SignalStrength"),
                        ) {
                            if let Some(mac) = super::parse_mac(&addr) {
                                if let Ok(mut cache) = AEP_RSSI_CACHE.lock() {
                                    cache.insert(mac, sig);
                                }
                            }
                        }
                        if let Ok(mut g) = c2.lock() {
                            g.extend(dump_aep_device(info, &dump_props));
                        }
                    }
                    Ok(())
                },
            ))
            .map_err(|e| e.to_string())?;
        watcher
            .EnumerationCompleted(&TypedEventHandler::new(
                move |_sender: Ref<DeviceWatcher>, _args: Ref<windows::core::IInspectable>| {
                    let _ = tx.send(());
                    Ok(())
                },
            ))
            .map_err(|e| e.to_string())?;
        watcher.Start().map_err(|e| e.to_string())?;
        let timed_out = rx.recv_timeout(std::time::Duration::from_secs(15)).is_err();
        let _ = watcher.Stop();
        let mut lines = vec![format!(
            "SCANPROBE WinRT-AEP 一节开始（经典设备选择器，申请 {} 项属性）",
            props.len()
        )];
        let count_note;
        if let Ok(mut g) = collected.lock() {
            count_note = g.iter().filter(|l| l.contains("设备开始")).count();
            lines.append(&mut g);
        } else {
            count_note = 0;
        }
        lines.push(format!(
            "SCANPROBE WinRT-AEP 一节结束：共 {count_note} 台{}",
            if timed_out {
                "（15 秒超时未完成，以上为已枚举部分）"
            } else {
                ""
            }
        ));
        Ok(lines)
    }

    /// 把一台 AEP 设备的全部可读信息 dump 成 SCANPROBE 分段行。
    /// props 为本轮实际申请到的属性集，逐项 dump（有值记值、缺失标「（空）」）。
    fn dump_aep_device(
        info: &windows::Devices::Enumeration::DeviceInformation,
        props: &[&str],
    ) -> Vec<String> {
        let id = info.Id().unwrap_or_default();
        let mut lines = vec![format!("SCANPROBE 设备开始 [winrt-aep] {id}")];
        lines.push(format!(
            "SCANPROBE 名称={}",
            info.Name()
                .map(|n| n.to_string())
                .unwrap_or_else(|_| "（空）".to_string())
        ));
        lines.push(format!("SCANPROBE AepId={id}"));
        if let Ok(kind) = info.Kind() {
            lines.push(format!("SCANPROBE 设备种类={kind:?}"));
        }
        if let Ok(pairing) = info.Pairing() {
            if let Ok(v) = pairing.IsPaired() {
                lines.push(format!("SCANPROBE Pairing.IsPaired={v}"));
            }
            if let Ok(v) = pairing.CanPair() {
                lines.push(format!("SCANPROBE Pairing.CanPair={v}"));
            }
        }
        for key in props {
            lines.push(format!("SCANPROBE 属性 {key}={}", fmt_aep_prop(info, key)));
        }
        lines.push(format!("SCANPROBE 设备结束 [winrt-aep] {id}"));
        lines
    }

    /// 读一台设备的一个 AEP 属性并格式化：有值按类型记值，缺失/未填充记「（空）」。
    fn fmt_aep_prop(info: &windows::Devices::Enumeration::DeviceInformation, key: &str) -> String {
        use windows::core::{Interface, HSTRING};
        use windows::Foundation::{IPropertyValue, PropertyType};
        let Ok(map) = info.Properties() else {
            return "（空）".to_string();
        };
        let Ok(val) = map.Lookup(&HSTRING::from(key)) else {
            return "（空）".to_string();
        };
        let Ok(pv) = val.cast::<IPropertyValue>() else {
            return "（非属性值，无法解析）".to_string();
        };
        let Ok(ty) = pv.Type() else {
            return "（空）".to_string();
        };
        match ty {
            PropertyType::Empty => "（空）".to_string(),
            PropertyType::Boolean => pv
                .GetBoolean()
                .map(|v| v.to_string())
                .unwrap_or_else(|_| "（空）".into()),
            PropertyType::Int16 => pv
                .GetInt16()
                .map(|v| v.to_string())
                .unwrap_or_else(|_| "（空）".into()),
            PropertyType::Int32 => pv
                .GetInt32()
                .map(|v| v.to_string())
                .unwrap_or_else(|_| "（空）".into()),
            PropertyType::Int64 => pv
                .GetInt64()
                .map(|v| v.to_string())
                .unwrap_or_else(|_| "（空）".into()),
            PropertyType::UInt8 => pv
                .GetUInt8()
                .map(|v| v.to_string())
                .unwrap_or_else(|_| "（空）".into()),
            PropertyType::UInt16 => pv
                .GetUInt16()
                .map(|v| v.to_string())
                .unwrap_or_else(|_| "（空）".into()),
            PropertyType::UInt32 => pv
                .GetUInt32()
                .map(|v| v.to_string())
                .unwrap_or_else(|_| "（空）".into()),
            PropertyType::UInt64 => pv
                .GetUInt64()
                .map(|v| v.to_string())
                .unwrap_or_else(|_| "（空）".into()),
            PropertyType::Single => pv
                .GetSingle()
                .map(|v| v.to_string())
                .unwrap_or_else(|_| "（空）".into()),
            PropertyType::Double => pv
                .GetDouble()
                .map(|v| v.to_string())
                .unwrap_or_else(|_| "（空）".into()),
            PropertyType::String => pv
                .GetString()
                .map(|v| v.to_string())
                .unwrap_or_else(|_| "（空）".into()),
            // Category 是 String[]，展开成一行分号分隔，别落进「未展开」
            // （windows 0.61 的 GetStringArray 是出参式签名）
            PropertyType::StringArray => {
                let mut arr = windows::core::Array::<HSTRING>::new();
                match pv.GetStringArray(&mut arr) {
                    Ok(()) => {
                        let items: Vec<String> = arr.iter().map(|s| s.to_string()).collect();
                        if items.is_empty() {
                            "（空）".to_string()
                        } else {
                            items.join("; ")
                        }
                    }
                    Err(_) => "（空）".to_string(),
                }
            }
            PropertyType::Guid => pv
                .GetGuid()
                .map(|v| format!("{:?}", v))
                .unwrap_or_else(|_| "（空）".into()),
            PropertyType::DateTime => pv
                .GetDateTime()
                .map(|v| format!("UniversalTime={}", v.UniversalTime))
                .unwrap_or_else(|_| "（空）".into()),
            other => format!("（类型 {other:?}，未展开）"),
        }
    }

    /// 读一个 AEP 属性的原始 IPropertyValue（缓存填充用，与 fmt_aep_prop 同读法）。
    fn aep_prop_value(
        info: &windows::Devices::Enumeration::DeviceInformation,
        key: &str,
    ) -> Option<windows::Foundation::IPropertyValue> {
        use windows::core::{Interface, HSTRING};
        let map = info.Properties().ok()?;
        let val = map.Lookup(&HSTRING::from(key)).ok()?;
        val.cast::<windows::Foundation::IPropertyValue>().ok()
    }

    /// 读字符串型 AEP 属性（如 DeviceAddress="c8:94:02:47:20:62"）。
    fn aep_prop_string(
        info: &windows::Devices::Enumeration::DeviceInformation,
        key: &str,
    ) -> Option<String> {
        let pv = aep_prop_value(info, key)?;
        if pv.Type().ok()? != windows::Foundation::PropertyType::String {
            return None;
        }
        pv.GetString().ok().map(|s| s.to_string())
    }

    /// 读整数型 AEP 属性（如 SignalStrength）：按实际数值类型取 i32。
    fn aep_prop_i32(
        info: &windows::Devices::Enumeration::DeviceInformation,
        key: &str,
    ) -> Option<i32> {
        use windows::Foundation::PropertyType;
        let pv = aep_prop_value(info, key)?;
        match pv.Type().ok()? {
            PropertyType::Int16 => pv.GetInt16().ok().map(i32::from),
            PropertyType::Int32 => pv.GetInt32().ok(),
            PropertyType::Int64 => pv
                .GetInt64()
                .ok()
                .map(|v| v.clamp(i32::MIN as i64, i32::MAX as i64) as i32),
            PropertyType::UInt8 => pv.GetUInt8().ok().map(i32::from),
            PropertyType::UInt16 => pv.GetUInt16().ok().map(i32::from),
            PropertyType::UInt32 => pv.GetUInt32().ok().map(|v| v.min(i32::MAX as u32) as i32),
            _ => None,
        }
    }
}

#[cfg(not(windows))]
mod imp {
    use super::{unsupported, Conn, FoundDevice, TransportError};
    use tokio::sync::mpsc;

    /// 经典蓝牙中心端（非 Windows 空壳：所有操作返回不支持）。
    pub struct ClassicCentral;

    /// 非 Windows 上经典蓝牙不可用，返回明确错误。
    pub fn classic_central() -> Result<ClassicCentral, TransportError> {
        Err(unsupported())
    }

    /// 非 Windows 恒无经典蓝牙适配器。
    pub fn radio_present() -> bool {
        false
    }

    /// 非 Windows 恒无经典蓝牙适配器（与 radio_present 同口径）。
    pub fn radio_probe() -> super::RadioProbe {
        super::RadioProbe::Absent
    }

    impl ClassicCentral {
        pub fn start_scan(&self) -> Result<(), TransportError> {
            Err(unsupported())
        }

        pub fn stop_scan(&self) -> Result<(), TransportError> {
            Err(unsupported())
        }

        pub fn is_scanning(&self) -> bool {
            false
        }

        pub fn list_found(&self) -> Result<Vec<FoundDevice>, TransportError> {
            Err(unsupported())
        }

        pub async fn connect(&self, _device_id: &str) -> Result<Conn, TransportError> {
            Err(unsupported())
        }
    }

    /// 经典蓝牙服务端句柄（非 Windows 空壳）。
    pub struct ClassicServer;

    impl ClassicServer {
        pub fn is_registered(&self) -> bool {
            false
        }

        pub fn stop(&self) {}

        /// 非 Windows 无经典服务端可重建（QA 306 空壳）。
        pub fn restart(&self) -> Result<(), TransportError> {
            Err(unsupported())
        }
    }

    /// 非 Windows 无经典栈可刷新（QA 306 空壳）。
    pub fn refresh_classic_stack() -> bool {
        false
    }

    /// 非 Windows 上经典蓝牙不可用，返回明确错误。
    pub fn start_classic_server() -> Result<(ClassicServer, mpsc::Receiver<Conn>), TransportError> {
        Err(unsupported())
    }

    /// AEP 探针仅 Windows 有实现（WinRT），其他平台为空操作。
    pub fn spawn_aep_probe() {}
}

#[cfg(not(windows))]
fn unsupported() -> TransportError {
    TransportError::Ble("经典蓝牙仅支持 Windows".to_string())
}

pub use imp::{
    classic_central, radio_present, radio_probe, refresh_classic_stack, spawn_aep_probe,
    start_classic_server, ClassicCentral, ClassicServer,
};

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn 睡眠唤醒墙钟跳变判定() {
        // QA 311：正常采样两拍间隔 5 秒上下，不误报
        let mut w = WakeWatch::new();
        assert_eq!(w.observe(1_000), None, "首次采样只建基线");
        assert_eq!(w.observe(1_005), None);
        assert_eq!(w.observe(1_010), None);
        // 冻结 30 分钟：下一拍墙钟多走 1805 秒，冻结估计扣 5 秒采样间隔
        assert_eq!(w.observe(2_815), Some(1_800));
        // 解冻后恢复同步，不再报
        assert_eq!(w.observe(2_820), None);
        // 阈值边界：跳变 59 不报、60 报（均已扣 5 秒间隔）
        let mut w2 = WakeWatch::new();
        assert_eq!(w2.observe(0), None);
        assert_eq!(w2.observe(64), None);
        assert_eq!(w2.observe(129), Some(60));
        // 墙钟往回跳（改时钟）不报
        let mut w3 = WakeWatch::new();
        assert_eq!(w3.observe(10_000), None);
        assert_eq!(w3.observe(5_000), None);
    }

    #[test]
    fn 自愈闸只认10049且适配器在场且未自愈过() {
        // QA 306：三条件全满足才自愈，任一不满足不自愈（防死循环）
        assert!(should_self_heal_classic(Some(10049), true, false));
        assert!(!should_self_heal_classic(Some(10049), true, true));
        assert!(!should_self_heal_classic(Some(10049), false, false));
        assert!(!should_self_heal_classic(Some(10022), true, false));
        assert!(!should_self_heal_classic(None, true, false));
    }

    #[test]
    fn 提取_wsa_码与_rfcomm_通道范围() {
        // QA 311：wsa_err 串形如 "连接：蓝牙连接失败（WSA 错误 10049）"
        assert_eq!(
            extract_wsa_code("连接：蓝牙连接失败（WSA 错误 10049）"),
            Some(10049)
        );
        assert_eq!(extract_wsa_code("SDP 查询未找到对方 SPP 服务"), None);
        assert_eq!(extract_wsa_code(""), None);
        assert_eq!(extract_wsa_code("（WSA 错误 abc）"), None);
        // RFCOMM 通道合法 1–30；0 未赋值、31/32 保留，均非法
        assert!(is_valid_rfcomm_channel(1));
        assert!(is_valid_rfcomm_channel(7));
        assert!(is_valid_rfcomm_channel(30));
        assert!(!is_valid_rfcomm_channel(0));
        assert!(!is_valid_rfcomm_channel(31));
        assert!(!is_valid_rfcomm_channel(32));
    }

    #[test]
    fn sdp未就绪只认10110() {
        // QA 318：10110 = 对端 SDP 暂无登记（刚唤醒未就绪），才延长
        // 等待；其他码与无码串都不延长。
        assert!(is_sdp_not_ready(&TransportError::Ble(
            "经典蓝牙SDP 查询失败（WSA 错误 10110）".into()
        )));
        assert!(!is_sdp_not_ready(&TransportError::Ble(
            "经典蓝牙连接失败（WSA 错误 10049）".into()
        )));
        assert!(!is_sdp_not_ready(&TransportError::Ble(
            "SDP 查询未找到对方 SPP 服务".into()
        )));
        assert!(!is_sdp_not_ready(&TransportError::Ble(
            "经典蓝牙SDP 查询失败（WSA 错误 10108）".into()
        )));
    }

    #[test]
    fn sdp阶梯非10110即停() {
        // QA 322：前两阶必跑；第 3 阶只在已延长且最近一阶仍为 10110 时跑；
        // 第 3 阶返回非 10110 后不许再进第 4 阶。
        assert!(ladder_continue(1, false, false));
        assert!(ladder_continue(2, false, false));
        assert!(!ladder_continue(3, false, false));
        assert!(ladder_continue(3, true, true));
        assert!(!ladder_continue(3, true, false));
        assert!(ladder_continue(4, true, true));
        assert!(!ladder_continue(4, true, false));
    }

    #[test]
    fn 切片偏好默认与自定义钳制() {
        // QA 266：出厂默认 Default（8KB）；Custom 写入时钳制到
        // [SLICE_MIN, SLICE_MAX]；测完恢复默认，不污染其他测试。
        assert_eq!(slice_pref(), SlicePref::Default);
        set_slice_pref(SlicePref::Custom(100));
        assert_eq!(slice_pref(), SlicePref::Custom(SLICE_MIN));
        set_slice_pref(SlicePref::Custom(999_999));
        assert_eq!(slice_pref(), SlicePref::Custom(SLICE_MAX));
        set_slice_pref(SlicePref::Custom(4096));
        assert_eq!(slice_pref(), SlicePref::Custom(4096));
        set_slice_pref(SlicePref::FollowMtu);
        assert_eq!(slice_pref(), SlicePref::FollowMtu);
        set_slice_pref(SlicePref::Default);
        assert_eq!(slice_pref(), SlicePref::Default);
        // 协商 MTU 展示值：未连接为 None（本测试环境无真实连接）
        assert_eq!(active_mtu(), None);
        // 代际令牌（评审修复）：同值重写后，旧连接的代际清不掉新值，
        // 只有本连接的代际才清得掉——防快速重连同设备时 ABA 误清。
        let g1 = set_active_mtu(1011);
        assert_eq!(active_mtu(), Some(1011));
        let g2 = set_active_mtu(1011);
        clear_active_mtu(g1, 1011);
        assert_eq!(active_mtu(), Some(1011));
        clear_active_mtu(g2, 1011);
        assert_eq!(active_mtu(), None);
    }

    #[test]
    fn mac格式化与解析互逆() {
        // 老版本 formatAddress：高字节在前，冒号分隔，大写十六进制
        assert_eq!(mac_to_string(0xA1B2_C3D4_E5F6), "A1:B2:C3:D4:E5:F6");
        assert_eq!(mac_to_string(0), "00:00:00:00:00:00");
        assert_eq!(parse_mac("A1:B2:C3:D4:E5:F6"), Some(0xA1B2_C3D4_E5F6));
        assert_eq!(parse_mac("a1:b2:c3:d4:e5:f6"), Some(0xA1B2_C3D4_E5F6));
        assert_eq!(parse_mac("A1:B2:C3"), None);
        assert_eq!(parse_mac("ZZ:B2:C3:D4:E5:F6"), None);
    }

    #[test]
    fn 设备id带前缀且可还原() {
        let id = device_id(0xA1B2_C3D4_E5F6);
        assert_eq!(id, "classic:A1:B2:C3:D4:E5:F6");
        assert_eq!(mac_from_device_id(&id), Some(0xA1B2_C3D4_E5F6));
        // 裸 MAC 也接受
        assert_eq!(
            mac_from_device_id("A1:B2:C3:D4:E5:F6"),
            Some(0xA1B2_C3D4_E5F6)
        );
        assert_eq!(mac_from_device_id("ble-device-id"), None);
    }

    #[test]
    fn 非windows平台报告不支持() {
        if !cfg!(windows) {
            assert!(!classic_supported());
            assert!(classic_central().is_err());
            assert!(start_classic_server().is_err());
        }
    }

    fn cdev(mac: u64, rssi: Option<i16>) -> FoundDevice {
        FoundDevice {
            id: device_id(mac),
            name: "LAPTOP-X".to_string(),
            rssi,
            paired: true,
        }
    }

    /// AEP 合并：绝对 dBm（-42）并入；相对刻度（5）被护栏挡住不画格；
    /// 查不到的设备保持无信号；已有信号不被覆盖。地址对齐靠 MAC 数值，
    /// AEP 的小写地址与经典 id 的大写形式经 parse_mac 归一（互逆测试已覆盖）。
    #[test]
    fn aep信号合并与刻度护栏() {
        let mac_a = 0xC894_0247_2062; // 真机样本 LAPTOP-QN3CQGC7，未连接 -42
        let mac_b = 0x34C9_3DAC_1E57; // 真机样本 LAPTOP-VE2P2MLC，已连接 5
        let mac_c = 0x0011_2233_4455; // AEP 里没有的陌生设备
        let cache: std::collections::HashMap<u64, i32> =
            [(mac_a, -42), (mac_b, 5)].into_iter().collect();
        let mut devs = vec![
            cdev(mac_a, None),
            cdev(mac_b, None),
            cdev(mac_c, None),
            cdev(mac_a, Some(-60)),
        ];
        merge_aep_rssi(&mut devs, &|mac| cache.get(&mac).copied());
        assert_eq!(devs[0].rssi, Some(-42));
        assert_eq!(devs[1].rssi, None); // 5 > -25：护栏挡住
        assert_eq!(devs[2].rssi, None); // 无数据：保持无信号
        assert_eq!(devs[3].rssi, Some(-60)); // 已有值不覆盖
                                             // 护栏边界：-25 并入、-24 挡住
        let cache2: std::collections::HashMap<u64, i32> =
            [(mac_a, -25), (mac_b, -24)].into_iter().collect();
        let mut devs2 = vec![cdev(mac_a, None), cdev(mac_b, None)];
        merge_aep_rssi(&mut devs2, &|mac| cache2.get(&mac).copied());
        assert_eq!(devs2[0].rssi, Some(-25));
        assert_eq!(devs2[1].rssi, None);
    }

    /// 在场门三类设备（2026-11-20 v2.5.2 修正口径，实证依据见
    /// heard_this_round 说明）：①本轮枚举返回、无 lastSeen→放行（枚举
    /// 返回本身是在场证据）；②lastSeen 在本轮窗口内→放行（UTC 与本地
    /// 任一基准读法新鲜都算——v2.5.1 只认本地读法、把 UTC 基准的新鲜戳
    /// 全员误杀，正是真机扫描 0 台的复现场景，必须放行）；③lastSeen
    /// 九个月前、两基准读法都明确古老→拦下。已连接恒放行。
    #[test]
    fn 在场门三类设备() {
        // 一轮扫描开始：UTC 基准 2026-11-19 09:30:00（unix 秒经 date 核对）；
        // 本地基准（UTC+8）同一时刻的 civil 读数 = UTC 读数 + 28800
        let utc = 1_795_080_600_i64;
        let local = utc + 28_800;
        // ① 本轮枚举返回、无 lastSeen、未连接：放行（v2.5.1 此处为拦，已改）
        assert!(heard_this_round(None, false, utc, local));
        // 无 lastSeen 但已连接：放行
        assert!(heard_this_round(None, true, utc, local));
        // ② 窗口内新鲜戳（UTC 读法，轮始后 3 秒）：放行
        assert!(heard_this_round(Some(utc + 3), false, utc, local));
        // ②' 窗口内新鲜戳（本地读法）：放行——它在 UTC 读法下差约 8 小时，
        // v2.5.1 的单基准门正是死在这里
        assert!(heard_this_round(Some(local + 3), false, utc, local));
        // ②'' UTC 基准轮次的统一轮时刻戳（2026-11-20 真机转储形态）：放行
        assert!(heard_this_round(Some(utc), false, utc, local));
        // 容差边界：任一基准轮始前 2 秒内：放行
        assert!(heard_this_round(Some(utc - 2), false, utc, local));
        // 同日旧戳（7.5 小时前，两读法都不足 24 小时近期线）：放行（宁可放过）
        assert!(heard_this_round(
            Some(utc - 7 * 3600 - 1800),
            false,
            utc,
            local
        ));
        // 负偏移时区（UTC-5）下本地读法的新鲜戳：放行
        let local_west = utc - 18_000;
        assert!(heard_this_round(
            Some(local_west + 3),
            false,
            utc,
            local_west
        ));
        // ③ 九个月前（2026-02-24 12:00 UTC = 1771934400，用户实证
        // LAPTOP-QN3CQGC7 的旧戳，两基准读法都明确古老）：拦下
        assert!(!heard_this_round(Some(1_771_934_400), false, utc, local));
        // ③' 九个月前但当前已连接：放行
        assert!(heard_this_round(Some(1_771_934_400), true, utc, local));
        // civil→unix 换算自检（数值经 date -u 核对）
        assert_eq!(civil_to_unix_secs(1970, 1, 1, 0, 0, 0), Some(0));
        assert_eq!(
            civil_to_unix_secs(2026, 2, 24, 12, 0, 0),
            Some(1_771_934_400)
        );
        assert_eq!(
            civil_to_unix_secs(2026, 11, 19, 9, 30, 0),
            Some(1_795_080_600)
        );
    }

    #[test]
    fn 看门狗只在状态迁移时报() {
        // QA 269：首次喂入是基线 (None, 当前)；同状态反复喂入不
        // 重复报；消失/恢复/报错各算一次迁移；Error 错误码变了
        // 算新迁移、同码不算。
        let mut w = RadioWatch::new();
        assert_eq!(
            w.observe(RadioProbe::Present),
            Some((None, RadioProbe::Present))
        );
        assert_eq!(w.observe(RadioProbe::Present), None);
        assert_eq!(
            w.observe(RadioProbe::Absent),
            Some((Some(RadioProbe::Present), RadioProbe::Absent))
        );
        assert_eq!(w.observe(RadioProbe::Absent), None);
        assert_eq!(
            w.observe(RadioProbe::Error(5)),
            Some((Some(RadioProbe::Absent), RadioProbe::Error(5)))
        );
        assert_eq!(w.observe(RadioProbe::Error(5)), None);
        assert_eq!(
            w.observe(RadioProbe::Error(6)),
            Some((Some(RadioProbe::Error(5)), RadioProbe::Error(6)))
        );
        assert_eq!(
            w.observe(RadioProbe::Present),
            Some((Some(RadioProbe::Error(6)), RadioProbe::Present))
        );
    }
}
