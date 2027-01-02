// BlueLink 桌面应用（Tauri 2）：命令层把前端调用转给服务层节点，
// 事件层把节点事件转发给前端。命令清单与详细设计第三章对应。
#![cfg_attr(not(debug_assertions), windows_subsystem = "windows")]

mod local_api;
#[cfg(windows)]
mod power_wake;
mod win_clipboard;
#[cfg(windows)]
mod win_notify;
mod win_snapshot;
mod win_v_hotkey;

use bluelink_ai::{AiClient, AiConfig, ChatMessage};
use bluelink_domain::{
    CategorizedMessage, Category, Conversation, MarkKind, Message, MessageCategory, Tag,
};
use bluelink_services::{Event, Node};
use serde::Serialize;
use std::sync::Arc;
use tauri::{AppHandle, Emitter, Manager, State};
use tokio::sync::Mutex;

/// 应用状态：持有节点、AI 任务取消通道与蓝牙运行时（中心端 + 服务端）。
/// 蓝牙不可用（无适配器/未开启）时对应字段为 None，界面据 bt_state 如实展示。
struct AppState {
    node: Arc<Node>,
    data_dir: std::path::PathBuf,
    ai_cancel: Mutex<Option<bluelink_ai::CancelToken>>,
    central: Option<Arc<bluelink_transport::ble::BleCentral>>,
    server: Option<Arc<bluelink_transport::ble::BleServer>>,
    /// 蓝牙广播（服务端）启动失败时的原始错误，界面据此如实提示原因。
    server_error: Option<String>,
    /// 蓝牙广播未启动但不是失败（如启动时选了 SimpleBLE 而主动跳过）时的说明，
    /// 界面据此如实展示，别让用户对着「未启动」猜原因。
    server_note: Option<String>,
    /// BLE 家族因普通模式门控未启动（QA 270）：central/server 等为 None
    /// 是故意而非故障，bt_state 与各 BLE 路径的错误文案据此如实说明，
    /// 不许误报「未检测到适配器 / 蓝牙不可用」。
    ble_deferred: bool,
    /// 连接尝试令牌（取消机制）：每次发起连接领取一个新代号，点「取消」即
    /// 把代号作废；连接命令在关键节点核对代号，作废的尝试即使迟到成功
    /// 也必须自行断开、不进会话（经典 connect 阻塞在系统调用里掐不断，
    /// 靠这套令牌保证状态机立刻响应、迟到结果被丢弃）。
    connect_gen: std::sync::atomic::AtomicU64,
    /// 经典蓝牙运行时（仅 Windows）：Inquiry 中心端 + RFCOMM 服务端，与 BLE 并行。
    classic_central: Option<Arc<bluelink_transport::classic::ClassicCentral>>,
    classic_server: Option<Arc<bluelink_transport::classic::ClassicServer>>,
    /// 经典蓝牙服务端启动失败时的原始错误，界面据此如实提示原因。
    classic_server_error: Option<String>,
    /// SimpleBLE 运行时（第三个蓝牙实现，开发者模式可选）：中心端在编译了
    /// simpleble feature 时创建；服务端仅在启动时设置已选 simpleble 才拉起
    /// （避免与 BLE 服务端同时抢同一适配器的外设角色）。
    sble_central: Option<Arc<bluelink_transport::simpleble::SbleCentral>>,
    sble_server: Option<Arc<bluelink_transport::simpleble::SbleServer>>,
    /// SimpleBLE 服务端启动失败时的原始错误，界面据此如实提示原因。
    sble_server_error: Option<String>,
    /// SimpleBLE 中心端初始化失败时的原始错误：与「未编译」区分——编译了但
    /// 初始化失败时扫描/连接要如实回落并在日志与界面写明是哪一种（用户真机
    /// 实证：另一台机器选 SimpleBLE「跑不起来」时旧版无声无息，无从诊断）。
    sble_central_error: Option<String>,
    scan_task: Mutex<Option<tokio::task::JoinHandle<()>>>,
    listening: Mutex<Option<tokio::task::JoinHandle<()>>>,
    local_api: Mutex<Option<tauri::async_runtime::JoinHandle<()>>>,
}

/// 本机身份信息（连接页与设置页用）。
#[derive(Serialize)]
struct Identity {
    device_id: String,
    name: String,
    code: String,
    code_display: String,
    download_dir: String,
    connected: bool,
    connected_conv_id: Option<String>,
    peer_name: Option<String>,
}

async fn identity_of(node: &Arc<Node>) -> Identity {
    let active = node.active_conversation_info().await;
    let connected = active.is_some();
    let (connected_conv_id, peer_name) = match active {
        Some((cid, pname)) => (Some(cid), Some(pname)),
        None => (None, None),
    };
    Identity {
        device_id: node.device_id.clone(),
        name: node.device_name.clone(),
        code: node.my_code(),
        code_display: bluelink_domain::format_code(&node.my_code()),
        download_dir: node.download_dir().to_string_lossy().to_string(),
        connected,
        connected_conv_id,
        peer_name,
    }
}

#[tauri::command]
async fn get_identity(state: State<'_, AppState>) -> Result<Identity, String> {
    Ok(identity_of(&state.node).await)
}

/// 蓝牙状态（连接页展示）：适配器是否可用、广播（可被发现）是否已开启；
/// classic_* 三个字段是经典蓝牙通道的同构状态（仅 Windows 有意义，
/// 前端据 classic_available 决定是否显示「经典蓝牙 / BLE」连接方式选择）。
#[derive(Serialize)]
struct BtState {
    available: bool,
    advertising: bool,
    message: String,
    /// BLE 家族因普通模式门控未启动（QA 270）：前端据此把 BLE 行
    /// 显示为「未启动（普通模式）」，不许显示成「未检测到适配器」。
    ble_deferred: bool,
    classic_available: bool,
    classic_serving: bool,
    classic_message: String,
    /// SimpleBLE 状态（开发者模式切换时展示）：compiled 为 false 表示此版本
    /// 构建时未开启 simpleble feature，选了也会回落经典蓝牙，message 里写明。
    simpleble_compiled: bool,
    simpleble_available: bool,
    simpleble_serving: bool,
    simpleble_message: String,
}

#[tauri::command]
async fn bt_state(state: State<'_, AppState>) -> Result<BtState, String> {
    let available = state.central.is_some();
    // start_ble_server 只有在广播真正启动后才返回 Ok，server 存在即正在广播
    let advertising = state.server.is_some();
    // QA 270：普通模式门控未启动时 central 为 None 是故意而非故障，
    // 门控说明（server_note）优先，绝不落到「未检测到适配器」分支。
    let message = if state.ble_deferred {
        state
            .server_note
            .clone()
            .unwrap_or_else(|| "BLE 未启动（普通模式）".to_string())
    } else if !available {
        "未检测到蓝牙适配器或蓝牙未开启".to_string()
    } else if advertising {
        "蓝牙已开启，本机可被附近设备发现".to_string()
    } else if let Some(err) = &state.server_error {
        // QA 293：原始错误已在启动日志里完整记录，状态文案过人话映射
        format!(
            "蓝牙已开启，但本机广播启动失败：{}",
            bluelink_transport::errtext::humanize_error(err)
        )
    } else if let Some(note) = &state.server_note {
        note.clone()
    } else {
        "蓝牙已开启，但本机广播未启动".to_string()
    };
    // v1.0.7：经典蓝牙可用性改实时探活——适配器运行中整体消失
    // （固件挂死、设备管理器整栏不见）时启动时创建的中心端对象
    // 还在，静态快照会假报「可用」，扫描却必然失败，用户无从判
    // 断。现查现报；适配器不在时服务状态一并报假（没适配器就
    // 服务不了），文案直接给处置办法。
    let classic_available = bluelink_transport::classic::classic_supported()
        && bluelink_transport::classic::radio_present();
    // start_classic_server 同步完成 bind/listen 才返回 Ok，server 存在即在监听
    let classic_serving = state.classic_server.is_some() && classic_available;
    let classic_message = if !bluelink_transport::classic::classic_supported() {
        "经典蓝牙仅支持 Windows".to_string()
    } else if !classic_available {
        "经典蓝牙：未检测到蓝牙适配器。若设备管理器里也看不到蓝牙，多半是适配器掉线——请关机、断电放电后再开机（只重启往往不行）".to_string()
    } else if classic_serving {
        if state
            .classic_server
            .as_ref()
            .map(|s| s.is_registered())
            .unwrap_or(false)
        {
            "经典蓝牙已开启，本机可被附近设备发现".to_string()
        } else {
            "经典蓝牙服务已启动，但 SDP 注册失败，对方可能找不到本机".to_string()
        }
    } else if let Some(err) = &state.classic_server_error {
        if bluelink_transport::errtext::extract_wsa_code(err) == Some(10048) {
            // 端口 7 已被占用（多半是另一个 BlueLink 或老版本在运行）：给人话说明，
            // 原始错误已在启动日志里完整记录（setup 里的「经典蓝牙服务端启动失败」一行）。
            // QA 293：码提取改走 errtext 共用口径（原 contains("10048") 散点收编）。
            "经典蓝牙服务未能启动：端口被其他程序占用（多半是另一个 BlueLink 或老版本正在运行），关掉它再重启本应用；你主动连接别人不受影响"
                .to_string()
        } else {
            format!(
                "经典蓝牙已开启，但服务启动失败：{}",
                bluelink_transport::errtext::humanize_error(err)
            )
        }
    } else {
        "经典蓝牙已开启，但服务未启动".to_string()
    };
    let simpleble_compiled = bluelink_transport::simpleble::simpleble_compiled();
    let simpleble_available = state.sble_central.is_some();
    // start_sble_server 在广播真正启动后才返回 Ok，server 存在即正在广播
    let simpleble_serving = state.sble_server.is_some();
    let simpleble_message = if !simpleble_compiled {
        "SimpleBLE 未编译进此版本（构建时未开启 simpleble feature），已回落经典蓝牙".to_string()
    } else if state.ble_deferred {
        // QA 270 门控未启动：与「未检测到适配器」「初始化失败」分开说
        "SimpleBLE 未启动（普通模式）：开启开发者模式并重启应用后可用".to_string()
    } else if let Some(err) = &state.sble_central_error {
        // 已编译但初始化失败：与「未检测到蓝牙」严格区分，带原始错误 + 回落去向
        format!(
            "SimpleBLE 启动失败：{}，已回落经典蓝牙",
            bluelink_transport::errtext::humanize_error(err)
        )
    } else if !simpleble_available {
        "未检测到蓝牙适配器或蓝牙未开启".to_string()
    } else if simpleble_serving {
        "SimpleBLE 已开启，本机可被附近设备发现".to_string()
    } else if let Some(err) = &state.sble_server_error {
        format!(
            "SimpleBLE 已开启，但广播启动失败：{}",
            bluelink_transport::errtext::humanize_error(err)
        )
    } else {
        "SimpleBLE 可用，但本机广播未启动（切换到 SimpleBLE 后重启应用才会被对方发现；主动扫描连接不受影响）"
            .to_string()
    };
    Ok(BtState {
        available,
        advertising,
        message,
        ble_deferred: state.ble_deferred,
        classic_available,
        classic_serving,
        classic_message,
        simpleble_compiled,
        simpleble_available,
        simpleble_serving,
        simpleble_message,
    })
}

/// 扫描中心端的统一视图：经典蓝牙（Inquiry）、BLE 与 SimpleBLE 三套中心端
/// 方法签名对齐，扫描轮询逻辑共用一份。transport 参数由连接页的连接方式
/// 选择传入（"classic" / "ble" / "simpleble"，经 resolve_transport 归一化）。
enum ScanCentral {
    Ble(Arc<bluelink_transport::ble::BleCentral>),
    Classic(Arc<bluelink_transport::classic::ClassicCentral>),
    Simpleble(Arc<bluelink_transport::simpleble::SbleCentral>),
}

impl ScanCentral {
    async fn start_scan(&self) -> Result<(), String> {
        match self {
            ScanCentral::Ble(c) => c.start_scan().await.map_err(|e| e.to_string()),
            ScanCentral::Classic(c) => c.start_scan().map_err(|e| e.to_string()),
            ScanCentral::Simpleble(c) => c.start_scan().await.map_err(|e| e.to_string()),
        }
    }

    async fn list_found(&self) -> Result<Vec<bluelink_transport::ble::FoundDevice>, String> {
        match self {
            ScanCentral::Ble(c) => c.list_found().await.map_err(|e| e.to_string()),
            ScanCentral::Classic(c) => c.list_found().map_err(|e| e.to_string()),
            ScanCentral::Simpleble(c) => c.list_found().await.map_err(|e| e.to_string()),
        }
    }

    fn log_tag(&self) -> &'static str {
        match self {
            ScanCentral::Ble(_) => "ble",
            ScanCentral::Classic(_) => "classic",
            ScanCentral::Simpleble(_) => "simpleble",
        }
    }
}

/// 把前端请求的传输归一化为实际生效的传输。
/// 关键回落：请求 simpleble 但 SimpleBLE 用不了时，绝不假装在用 SimpleBLE——
/// 回落经典蓝牙（无经典通道的平台回落 BLE），并在运行日志里如实写明原因
/// （bt_state 的 simpleble_message 同步展示）。用不了分两种，日志必须分清：
/// ①未编译（feature 未开启）；②已编译但中心端初始化失败（原始错误见
/// sble_central_error，启动时已记一行「SimpleBLE 中心端不可用」）。
fn resolve_transport(state: &AppState, requested: &str) -> &'static str {
    match requested {
        "classic" => "classic",
        "simpleble" => {
            let compiled = bluelink_transport::simpleble::simpleble_compiled();
            if compiled && state.sble_central.is_some() {
                "simpleble"
            } else {
                let reason = if state.ble_deferred {
                    // QA 270 门控未启动不是初始化失败，原因如实分开
                    "普通模式未启动 SimpleBLE（开发者模式未开启）".to_string()
                } else if compiled {
                    format!(
                        "SimpleBLE 初始化失败（{}）",
                        state.sble_central_error.as_deref().unwrap_or("未知原因")
                    )
                } else {
                    "此版本未编译 SimpleBLE（构建时未开启 simpleble feature）".to_string()
                };
                if state.classic_central.is_some() {
                    bluelink_services::log_line(
                        "simpleble",
                        &format!("设置选择了 SimpleBLE，但{reason}，已回落经典蓝牙"),
                    );
                    "classic"
                } else {
                    bluelink_services::log_line(
                        "simpleble",
                        &format!("设置选择了 SimpleBLE，但{reason}，已回落 BLE"),
                    );
                    "ble"
                }
            }
        }
        _ => "ble",
    }
}

/// 开始扫描附近的设备：结果经 bt_devices 事件每秒推送快照。
/// transport 先经 resolve_transport 归一化："classic" 走经典 Inquiry
/// （不过滤，含已配对/记住的设备），"simpleble" 走 SimpleBLE 扫描
/// （未编译时回落并记日志），其余值走 BLE 扫描（按 BlueLink 服务过滤）。
#[tauri::command]
async fn bt_start_scan(
    state: State<'_, AppState>,
    app: AppHandle,
    transport: String,
) -> Result<(), String> {
    let central = match resolve_transport(&state, &transport) {
        "classic" => ScanCentral::Classic(
            state
                .classic_central
                .clone()
                .ok_or_else(|| "经典蓝牙不可用".to_string())?,
        ),
        "simpleble" => ScanCentral::Simpleble(
            state
                .sble_central
                .clone()
                .ok_or_else(|| ble_absent_err(&state, "SimpleBLE 不可用"))?,
        ),
        _ => ScanCentral::Ble(
            state
                .central
                .clone()
                .ok_or_else(|| ble_absent_err(&state, "蓝牙不可用"))?,
        ),
    };
    // 上一轮扫描可能有没写完的 SCANPROBE 诊断行，先补写
    for line in bluelink_transport::take_probe_lines() {
        bluelink_services::log::log_verbose("classic", &line);
    }
    let is_classic = matches!(central, ScanCentral::Classic(_));
    let tag = central.log_tag();
    if let Err(e) = central.start_scan().await {
        // 启动失败必须留痕（旧版静默返回，前端只剩一句无头绪的错误）
        bluelink_services::log_line(tag, &format!("扫描启动失败：{e}"));
        // QA 293：日志留原始串，界面文案过人话映射
        return Err(bluelink_transport::errtext::humanize_error(&e));
    }
    if is_classic {
        // 经典扫描顺带跑一次 AEP 探针（仅日志：DeviceWatcher 枚举经典设备
        // 并 dump AEP 属性全集，定案 SignalStrength 对经典是否填充；节流与
        // 实现在 transport 内，结果由下方轮询逐行写进运行日志）
        bluelink_transport::classic::spawn_aep_probe();
    }
    if let Some(h) = state.scan_task.lock().await.take() {
        h.abort();
    }
    let handle = tokio::spawn(async move {
        // 偶发读取错误不终止扫描（否则界面还显示「正在扫描」实际已停）；连续失败多次才停
        let mut consecutive_errors = 0u32;
        loop {
            // SCANPROBE 诊断行随扫描轮询写出（日志里搜「SCANPROBE」可定位）
            for line in bluelink_transport::take_probe_lines() {
                bluelink_services::log::log_verbose(tag, &line);
            }
            match central.list_found().await {
                Ok(devices) => {
                    consecutive_errors = 0;
                    let _ = app.emit("bt_devices", devices);
                }
                Err(e) => {
                    consecutive_errors += 1;
                    bluelink_services::log_line(
                        tag,
                        &format!("扫描读取设备列表失败（第 {consecutive_errors} 次）：{e}"),
                    );
                    if consecutive_errors >= 5 {
                        break;
                    }
                }
            }
            tokio::time::sleep(std::time::Duration::from_secs(1)).await;
        }
    });
    *state.scan_task.lock().await = Some(handle);
    Ok(())
}

/// 停止扫描（三套中心端都停，互不影响）。
#[tauri::command]
async fn bt_stop_scan(state: State<'_, AppState>) -> Result<(), String> {
    if let Some(h) = state.scan_task.lock().await.take() {
        h.abort();
    }
    if let Some(c) = &state.central {
        let _ = c.stop_scan().await;
    }
    if let Some(c) = &state.classic_central {
        let _ = c.stop_scan();
    }
    if let Some(c) = &state.sble_central {
        let _ = c.stop_scan().await;
    }
    Ok(())
}

/// 开发者模式开关（持久化在设置里，默认关）。
/// 局域网通道只供开发测试：正式版默认关闭，命令层也会拒绝未开启时的局域网调用。
fn dev_mode_on(state: &AppState) -> bool {
    state
        .node
        .storage
        .get_setting("dev_mode")
        .map(|v| v.as_deref() == Some("1"))
        .unwrap_or(false)
}

/// BLE 家族（内置 BLE 中心端/服务端、SimpleBLE 运行时）的启动门控
/// （QA 270）：普通模式不启动、开发者模式才启动——BLE 常驻是适配器
/// 消失的嫌疑之一，关掉兼作 A/B 定案。但无经典蓝牙的平台（非
/// Windows）上 BLE 是唯一蓝牙通道（前端在经典不可用时本就回落
/// BLE），普通模式也必须照常启动，否则那些平台蓝牙功能整体失效。
fn ble_family_enabled(dev_mode: bool, classic_supported: bool) -> bool {
    dev_mode || !classic_supported
}

/// BLE 家族组件缺席时的如实错误：普通模式门控未启动与真故障
/// （未检测到适配器等）严格分开说，不许谎报适配器缺失。
fn ble_absent_err(state: &AppState, unavailable: &str) -> String {
    if state.ble_deferred {
        "BLE 未启动：开启开发者模式后重启应用生效".to_string()
    } else {
        unavailable.to_string()
    }
}

#[tauri::command]
fn get_dev_mode(state: State<'_, AppState>) -> Result<bool, String> {
    Ok(dev_mode_on(&state))
}

#[tauri::command]
fn set_dev_mode(state: State<'_, AppState>, on: bool) -> Result<(), String> {
    state
        .node
        .storage
        .set_setting("dev_mode", if on { "1" } else { "0" })
        .map_err(|e| e.to_string())?;
    // 日志分级即时生效：开发者模式 = 全量日志（verbose），关 = 只记必要日志
    bluelink_services::log::set_verbose(on);
    Ok(())
}

/// 读取开发者模式里选定的蓝牙传输（设置键 bt_transport）：classic / ble / simpleble。
/// 普通模式不读它（连接页固定经典蓝牙），仅开发者模式开启时前端据此切换通道。
#[tauri::command]
fn get_bt_transport(state: State<'_, AppState>) -> Result<String, String> {
    Ok(state
        .node
        .storage
        .get_setting("bt_transport")
        .map_err(|e| e.to_string())?
        .filter(|v| matches!(v.as_str(), "classic" | "ble" | "simpleble"))
        .unwrap_or_else(|| "classic".to_string()))
}

/// 保存开发者模式里选定的蓝牙传输；非法值一律落回 classic（默认）。
#[tauri::command]
fn set_bt_transport(state: State<'_, AppState>, transport: String) -> Result<(), String> {
    let v = match transport.as_str() {
        "ble" => "ble",
        "simpleble" => "simpleble",
        _ => "classic",
    };
    state
        .node
        .storage
        .set_setting("bt_transport", v)
        .map_err(|e| e.to_string())
}

/// 读取开发者模式的经典蓝牙发送切片偏好（设置键 classic_send_slice）：
/// "default"（固定 8KB）/ "mtu"（跟随协商帧长）/ 数字字符串（自定义
/// 字节数）。非法或未设置一律按 "default" 返回。
#[tauri::command]
fn get_send_slice_pref(state: State<'_, AppState>) -> Result<String, String> {
    let raw = state
        .node
        .storage
        .get_setting("classic_send_slice")
        .map_err(|e| e.to_string())?;
    // 数字一律先钳制再返回：设置被外部改出界时，展示值与实际生效
    // 值（传输层载入时钳制）保持一致。
    Ok(match raw.as_deref() {
        Some("mtu") => "mtu".to_string(),
        Some(v) => v
            .parse::<usize>()
            .map(|n| {
                n.clamp(
                    bluelink_transport::classic::SLICE_MIN,
                    bluelink_transport::classic::SLICE_MAX,
                )
                .to_string()
            })
            .unwrap_or_else(|_| "default".to_string()),
        None => "default".to_string(),
    })
}

/// 保存发送切片偏好并即时推给传输层（下一次连接生效）；仅开发者
/// 模式可用。自定义值钳制到 [512, 65536]，非法值落回默认。
#[tauri::command]
fn set_send_slice_pref(state: State<'_, AppState>, pref: String) -> Result<(), String> {
    require_dev_mode(&state)?;
    use bluelink_transport::classic::SlicePref;
    let (stored, tpref) = if pref == "mtu" {
        ("mtu".to_string(), SlicePref::FollowMtu)
    } else if let Ok(n) = pref.parse::<usize>() {
        let n = n.clamp(
            bluelink_transport::classic::SLICE_MIN,
            bluelink_transport::classic::SLICE_MAX,
        );
        (n.to_string(), SlicePref::Custom(n))
    } else {
        ("default".to_string(), SlicePref::Default)
    };
    state
        .node
        .storage
        .set_setting("classic_send_slice", &stored)
        .map_err(|e| e.to_string())?;
    bluelink_transport::classic::set_slice_pref(tpref);
    Ok(())
}

/// 当前经典连接协商出的 RFCOMM MTU（开发者模式展示用；未连接为 null）。
#[tauri::command]
fn get_classic_mtu() -> Option<u32> {
    bluelink_transport::classic::active_mtu()
}

fn require_dev_mode(state: &AppState) -> Result<(), String> {
    if dev_mode_on(state) {
        Ok(())
    } else {
        Err("局域网通道仅在开发者模式下可用（设置中开启）".into())
    }
}

/// 【开发者模式】开始监听：局域网 TCP 等待连接（仅开发测试，正式版默认不可见）。
#[tauri::command]
async fn start_listening(state: State<'_, AppState>, port: Option<u16>) -> Result<String, String> {
    require_dev_mode(&state)?;
    let port = port.unwrap_or(7800);
    let addr = format!("0.0.0.0:{port}");
    let listener = bluelink_transport::listen_tcp(&addr)
        .await
        .map_err(|e| e.to_string())?;
    let node = state.node.clone();
    let handle = tokio::spawn(async move {
        if let Ok(conn) = bluelink_transport::accept_tcp(&listener).await {
            let _ = node.attach(conn, true, "").await;
        }
    });
    *state.listening.lock().await = Some(handle);
    Ok(addr)
}

/// 【开发者模式】发起局域网连接：addr 形如 192.168.1.10:7800（仅开发测试）。
#[tauri::command]
async fn connect_to(
    state: State<'_, AppState>,
    addr: String,
    code: String,
) -> Result<String, String> {
    require_dev_mode(&state)?;
    let gen = state.begin_connect();
    let conn = tokio::time::timeout(
        std::time::Duration::from_secs(20),
        bluelink_transport::connect_tcp(addr.trim()),
    )
    .await
    .map_err(|_| {
        // 失败定案必须落日志（essential，两级日志都要有）——旧版只回前端，
        // 日志里查不到这次失败（v2.5.1 实测缺口）。
        bluelink_services::log_line("app", "局域网连接失败：连接超时（20 秒），对方未响应");
        "连接超时（20 秒）：对方未响应".to_string()
    })?
    .map_err(|e| {
        let m = format!("连接失败：{e}");
        bluelink_services::log_line("app", &format!("局域网{m}"));
        // QA 293：日志留原始串，界面文案过人话映射（io 错误含 os error 码时生效）
        bluelink_transport::errtext::humanize_error(&m)
    })?;
    // 取消核对（一）：TCP 已连上但尝试已被取消——直接丢弃，不进握手
    if !state.connect_current(gen) {
        drop(conn);
        return Err("连接已取消".into());
    }
    state
        .node
        .set_pending_route(format!("tcp:{}", addr.trim()))
        .await;
    let code_clean: String = code.chars().filter(|c| c.is_ascii_digit()).collect();
    let peer = state
        .node
        .attach(conn, false, &code_clean)
        .await
        .map_err(|e| {
            let m = e.to_string();
            bluelink_services::log_line("app", &format!("局域网连接失败（握手阶段）：{m}"));
            bluelink_transport::errtext::humanize_error(&m)
        })?;
    // 取消核对（二）：握手期间被取消——立即断开，不进会话
    if !state.connect_current(gen) {
        state.node.disconnect().await;
        return Err("连接已取消".into());
    }
    Ok(peer.name)
}

/// 读取上次成功连接的设备（JSON 字符串，存设置表 last_peer 键；前端负责序列化）。
/// 连接页据此渲染「上次连接」一键重连入口（用户 2026-11-18 要求：记住上次设备、点一下直接连）。
#[tauri::command]
async fn get_last_peer(state: State<'_, AppState>) -> Result<Option<String>, String> {
    state
        .node
        .storage
        .get_setting("last_peer")
        .map_err(|e| e.to_string())
}

/// 保存上次连接设备（json 为空串 = 清除记录）。
#[tauri::command]
async fn set_last_peer(state: State<'_, AppState>, json: String) -> Result<(), String> {
    state
        .node
        .storage
        .set_setting("last_peer", &json)
        .map_err(|e| e.to_string())
}

/// 连接扫描到的设备（访客模式）：code 为对方屏幕上显示的连接码，握手时校验。
/// transport 与扫描时一致（经 resolve_transport 归一化）："classic" 经 SDP
/// 连经典蓝牙，"simpleble" 走 SimpleBLE（未编译时回落），其余走 BLE。
#[tauri::command]
async fn bt_connect(
    state: State<'_, AppState>,
    device_id: String,
    code: String,
    transport: String,
    name: String,
    rssi: Option<i32>,
) -> Result<String, String> {
    // QA 318：已有活连接时不许再拨出向——12-15 日志：入站好连接已在
    // 位时手动又拨第二条（17:39:25），拨号失败前后好连接即断（同时
    // 互拨打架）。同一台对端已连接时直接按成功返回，不拨号、不扰动活
    // 连接；换一台设备仍走正常拨号，attach 会按设计替换。
    // QA 322：同一台的判断改比传输层地址（session_is_peer），不再只比
    // 设备名——两台同名设备会被误判为已连接而直接返回成功、不拨号。
    if state.node.is_connected().await && state.node.session_is_peer(&device_id).await {
        if let Some((peer_name, _)) = state.node.session_context().await {
            bluelink_services::log_line("conn", &format!("已有与 {name} 的活连接，不再重复拨号"));
            return Ok(peer_name);
        }
    }
    let gen = state.begin_connect();
    let resolved = resolve_transport(&state, &transport);
    // 目标身份记全（名称/地址/信号）：列表里同名重复时，凭这行就能断定
    // 用户点到的是哪条身份（真身还是已轮换走的旧地址）。
    bluelink_services::log_line(
        resolved,
        &format!(
            "开始连接：目标 {name}（{device_id}，信号 {}，请求传输 {transport}，实际 {resolved}）",
            rssi.map(|v| format!("{v} dBm"))
                .unwrap_or_else(|| "无信号值".to_string())
        ),
    );
    let code_clean: String = code.chars().filter(|c| c.is_ascii_digit()).collect();
    // 双边同连仲裁登记（v2.6.1）：握手期间若对方同时连进来，服务层按
    // 设备 ID 字典序裁决让行/拒绝（见 services 的 handshake）。整个连接
    // 流程（含可能的重试）结束才注销。
    let out_gen = state.node.begin_outbound_attempt(&name).await;
    let result = bt_connect_once(&state, gen, resolved, &device_id, &name, &code_clean).await;
    // QA 311：经典 10049 自愈已下沉到 transport 的 connect_blocking
    // 内（SDP 重查 + 显式通道直连阶梯），手动与自动拨号共用；本处
    // 不再重建监听重试——QA 306 旧臂两次实证无效（12-15 日志：重建
    // 成功、重试仍 10049）。
    // SimpleBLE「bad exception」= 适配器状态损坏（v2.6.5，#18 日志定案）：
    // 用同一坏句柄重试只会连环失败——先重初始化适配器、重新扫描捕获
    // 目标，再重试一次。
    let result = match result {
        Err(e)
            if resolved == "simpleble"
                && state.connect_current(gen)
                && e.to_lowercase().contains("bad exception") =>
        {
            bluelink_services::log_line(
                resolved,
                &format!(
                    "首次连接失败（适配器状态损坏：{e}），重初始化适配器并重新捕获后自动重试一次"
                ),
            );
            let mut retried = None;
            if let Some(central) = state.sble_central.clone() {
                central.reinit().await;
                if let Some((fresh_id, fresh_name)) =
                    rescan_fresh_id(&state, resolved, &device_id, &name).await
                {
                    retried = Some(
                        bt_connect_once(&state, gen, resolved, &fresh_id, &fresh_name, &code_clean)
                            .await,
                    );
                }
            }
            match retried {
                Some(r) => r,
                None => Err(e),
            }
        }
        other => other,
    };
    let result = match result {
        Err(e)
            if matches!(resolved, "ble" | "simpleble")
                && state.connect_current(gen)
                && is_stale_endpoint_failure(&e) =>
        {
            // 缓存过期家族（v2.6.1，2026-11-21 双机日志定案）：对端重启后
            // 本机连到缓存里的旧端点——无线电/GATT 能通但对端应用层零
            // 入站，握手必然超时。清缓存 + 强制重扫拿到新地址后自动重试
            // 一次，不让用户手动重扫重连。
            bluelink_services::log_line(
                resolved,
                &format!("首次连接失败（疑似缓存旧端点：{e}），清缓存并重新扫描后自动重试一次"),
            );
            match rescan_fresh_id(&state, resolved, &device_id, &name).await {
                Some((fresh_id, fresh_name)) => {
                    bluelink_services::log_line(
                        resolved,
                        &format!(
                            "重扫已定位目标新地址 {fresh_id}（广播名 {fresh_name}），开始重试"
                        ),
                    );
                    bt_connect_once(&state, gen, resolved, &fresh_id, &fresh_name, &code_clean)
                        .await
                }
                None => {
                    bluelink_services::log_line(resolved, "重扫 8 秒内未再发现目标设备，放弃重试");
                    Err(e)
                }
            }
        }
        other => other,
    };
    state.node.end_outbound_attempt(out_gen).await;
    // 双边同连让行不是失败：本机出站虽收尾，但对方连入的链路已把会话
    // 建立起来——按成功返回（目标名即用户点的那台，不会记错上次连接）。
    if let Err(e) = &result {
        if e.contains("已让行入站连接") && state.node.is_connected().await {
            return Ok(name);
        }
    }
    // QA 293：最终错误在出口处人话化。重试判定（bad exception / 缓存旧
    // 端点）用的是原始串、已在上面跑完；日志在 bt_connect_once 内已按
    // 原始串落盘——这里只换给用户看的文案，原始码不进界面。
    result.map_err(|e| user_facing_connect_error(resolved, &e))
}

/// QA 293：手动连接失败的用户文案分层——经典蓝牙失败且此刻本机适配器
/// 明确不在场时，优先给「本机蓝牙不可用」（原始码再准也不如直接说适
/// 配器没了，处置办法与连接页状态文案同口径）；其余走共用 WSA 人话
/// 映射（errtext），无码的既有人话原样返回。追加口径：本优先文案若
/// 原始串带码，同样在整句最后标「（错误码 N）」（与 errtext 共用收尾
/// 函数）；原始串无码可标时不编造，保持原文案。
fn user_facing_connect_error(resolved: &str, raw: &str) -> String {
    if resolved == "classic"
        && bluelink_transport::classic::classic_supported()
        && !bluelink_transport::classic::radio_present()
    {
        let base = "连接失败：本机蓝牙不可用（未检测到蓝牙适配器）。若设备管理器里也看不到蓝牙，多半是适配器掉线——请关机、断电放电后再开机（只重启往往不行）";
        return match bluelink_transport::errtext::extract_wsa_code(raw) {
            Some(code) => bluelink_transport::errtext::with_error_code(base, code),
            None => base.to_string(),
        };
    }
    bluelink_transport::errtext::humanize_error(raw)
}

/// 经典栈刷新 + 服务端重建（QA 306 立项，QA 311 改为唤醒处理
/// 专用）：刷新进程内栈视图 + 重建服务端监听/SDP。10049 自愈
/// 已下沉到 transport（SDP 阶梯），本函数不再用于出向连接失败；
/// 只在系统唤醒/显示点亮时重建入站监听。唤醒后蓝牙栈可能未就绪，
/// 重建带退避重试（共 3 次、间隔 2/5 秒），不许一击失败就放弃；
/// 全程 essential 日志留痕。同步阻塞（bind/listen 都是快调用），
/// 调用方在连接路径上直接 await 前执行即可。
fn heal_classic_stack(server: &Option<std::sync::Arc<bluelink_transport::classic::ClassicServer>>) {
    let present = bluelink_transport::classic::refresh_classic_stack();
    bluelink_services::log_line(
        "classic",
        &format!(
            "essential: 经典栈自愈：刷新栈视图（适配器{}）",
            if present { "在场" } else { "不在场" }
        ),
    );
    if let Some(srv) = server {
        for attempt in 1..=3u32 {
            match srv.restart() {
                Ok(()) => break,
                Err(e) => {
                    bluelink_services::log_line(
                        "classic",
                        &format!("essential: 经典服务端重建第 {attempt} 次失败：{e}"),
                    );
                    if attempt < 3 {
                        std::thread::sleep(std::time::Duration::from_secs(if attempt == 1 {
                            2
                        } else {
                            5
                        }));
                    }
                }
            }
        }
    }
}

/// 睡眠/熄屏唤醒统一处理（QA 306 立项，QA 311 扩到显示点亮）：
/// 30 秒内去重（电源广播双消息、显示通知与墙钟看门狗同轮只处理
/// 一次）；唤醒后蓝牙栈可能未就绪，先等 2 秒再重建经典监听/SDP
/// （重建带退避重试，见 heal_classic_stack），最后通知服务层重启
/// 自动重连窗口（并自增唤醒纪元，叫醒后台重连等待循环）。
async fn handle_system_wake(
    source: &'static str,
    node: Arc<Node>,
    classic_server: Option<std::sync::Arc<bluelink_transport::classic::ClassicServer>>,
    ble_server: Option<std::sync::Arc<bluelink_transport::ble::BleServer>>,
) {
    static LAST_WAKE: std::sync::Mutex<Option<std::time::Instant>> = std::sync::Mutex::new(None);
    {
        let mut last = LAST_WAKE.lock().unwrap_or_else(|e| e.into_inner());
        if last.is_some_and(|t| t.elapsed() < std::time::Duration::from_secs(30)) {
            return; // 同一次唤醒的重复信号
        }
        *last = Some(std::time::Instant::now());
    }
    bluelink_services::log_line(
        "app",
        &format!(
            "essential: 系统睡眠唤醒（来源：{source}），2 秒后重建经典蓝牙监听、核查 BLE 广播并重启自动重连窗口"
        ),
    );
    tokio::time::sleep(std::time::Duration::from_secs(2)).await;
    heal_classic_stack(&classic_server);
    if let Some(srv) = &ble_server {
        let _ = srv.ensure_advertising(source).await;
    }
    node.on_system_wake().await;
}

/// 是否为「缓存旧端点」家族的失败：握手超时（连到不应答的旧端点）、
/// 握手期连接被关（旧端点残链）、步骤1 等 10 秒仍不在扫描缓存、
/// 连接/服务发现/订阅超时或特征缺失（对端重启/地址轮换）。
/// 都是「地址/缓存过期」的一种表现，清缓存重扫后值得自动重试一次；
/// 连接码错误、用户取消等不在此列，重试只会再错一次。
fn is_stale_endpoint_failure(err: &str) -> bool {
    let lower = err.to_lowercase();
    err.contains("握手超时")
        || err.contains("不在扫描范围内")
        || err.contains("连接已关闭")
        || err.contains("连接超时")
        || err.contains("缺少 BlueLink")
        || err.contains("通知发送失败")
        || lower.contains("not connected")
        || lower.contains("disconnected")
        || lower.contains("timed out")
}

/// BLE 重连/重扫候选匹配（v1.5.3）：按「精确广播名 → 精确设备名 → 忽略大小写 → BLE 31 字节
/// 截断前缀」优先级挑选目标设备；在 allow_old_id=false 的前 3 秒窗口内，优先避开刚失败的
/// old_id，确保轮换后的新地址第一时间胜出；3 秒后若只有 old_id 出现（对端未换地址）再采纳。
fn match_ble_candidate(
    devices: &[bluelink_transport::ble::FoundDevice],
    peer_name: &str,
    scan_name: Option<&str>,
    old_id: &str,
    allow_old_id: bool,
) -> Option<(String, String)> {
    let mut wanted: Vec<String> = Vec::new();
    for cand in [scan_name, Some(peer_name)].into_iter().flatten() {
        let t = cand.trim();
        if !t.is_empty() && t != "未知设备" && !wanted.iter().any(|w| w == t) {
            wanted.push(t.to_string());
        }
    }
    if wanted.is_empty() {
        return None;
    }
    let find_pass = |fresh_only: bool| -> Option<(String, String)> {
        let usable = |d: &&bluelink_transport::ble::FoundDevice| -> bool {
            let n = d.name.trim();
            !n.is_empty() && n != "未知设备" && (!fresh_only || d.id != old_id)
        };
        // 1. 精确名匹配
        for w in &wanted {
            if let Some(d) = devices.iter().filter(usable).find(|d| d.name.trim() == w) {
                return Some((d.id.clone(), d.name.clone()));
            }
        }
        // 2. 忽略 ASCII 大小写匹配
        for w in &wanted {
            if let Some(d) = devices
                .iter()
                .filter(usable)
                .find(|d| d.name.trim().eq_ignore_ascii_case(w))
            {
                return Some((d.id.clone(), d.name.clone()));
            }
        }
        // 3. BLE 31 字节广播名截断前缀匹配（两端至少 4 UTF-8 字节：ASCII 4 字符或中文 2 汉字，
        // 兼容 macOS 12+ 8 字节短广播名如「MacBook」/「张三」匹配完整电脑名，同时避免短词误配）
        for w in &wanted {
            let w_low = w.to_lowercase();
            if w_low.len() < 4 {
                continue;
            }
            if let Some(d) = devices.iter().filter(usable).find(|d| {
                let dn = d.name.trim().to_lowercase();
                dn.len() >= 4 && (dn.starts_with(&w_low) || w_low.starts_with(&dn))
            }) {
                return Some((d.id.clone(), d.name.clone()));
            }
        }
        None
    };

    if let Some(hit) = find_pass(true) {
        return Some(hit);
    }
    if allow_old_id {
        return find_pass(false);
    }
    None
}

/// 清缓存 + 强制重新扫描，按设备名找回目标的新鲜条目（最长等 8 秒）。
/// BLE 与 SimpleBLE 各走自己的中心端；经典蓝牙不经此路（无此缓存问题）。
/// 扫前先 stop_scan 刷新会话、留 600ms 让新鲜广播落地、找到或超时后必 stop_scan 释放无线电。
async fn rescan_fresh_id(
    state: &AppState,
    resolved: &str,
    old_id: &str,
    name: &str,
) -> Option<(String, String)> {
    match resolved {
        "simpleble" => {
            let central = state.sble_central.clone()?;
            let _ = central.stop_scan().await;
            central.forget_device(old_id).await;
            let _ = central.start_scan().await;
            let hit = poll_ble_candidate(8, name, None, old_id, || central.list_found()).await;
            let _ = central.stop_scan().await;
            hit
        }
        _ => {
            let central = state.central.clone()?;
            let _ = central.stop_scan().await;
            central.forget_device(old_id).await;
            let _ = central.start_scan().await;
            let hit = poll_ble_candidate(8, name, None, old_id, || central.list_found()).await;
            let _ = central.stop_scan().await;
            hit
        }
    }
}

/// 一次完整的连接尝试：传输连接 → 取消核对 → 握手接管 → 取消核对。
/// bt_connect 的重试逻辑复用它（参数与原 bt_connect 主体一致）。
async fn bt_connect_once(
    state: &AppState,
    gen: u64,
    resolved: &str,
    device_id: &str,
    scan_name: &str,
    code_clean: &str,
) -> Result<String, String> {
    // 自动重连路线登记（v2.6.2 / v1.5.3 附带广播名）：attach 成功时被服务层消费为回拨
    // 目标；连接失败则留着也无妨（下次 attach 前会被覆盖）。
    state
        .node
        .set_pending_route_with_scan_name(
            format!("bt:{resolved}:{device_id}"),
            Some(scan_name.to_string()),
        )
        .await;
    let conn = match resolved {
        "classic" => {
            let central = state
                .classic_central
                .clone()
                .ok_or_else(|| "经典蓝牙不可用".to_string())?;
            central.connect(device_id).await.map_err(|e| {
                let m = format!("经典蓝牙连接失败：{e}");
                bluelink_services::log_line("app", &m);
                m
            })?
        }
        "simpleble" => {
            let central = state
                .sble_central
                .clone()
                .ok_or_else(|| ble_absent_err(state, "SimpleBLE 不可用"))?;
            // 连前停扫释放 BLE 无线电时隙，减少 Mac ↔ Windows 连接超时与掉线
            let _ = central.stop_scan().await;
            central.connect(device_id).await.map_err(|e| {
                let m = format!("SimpleBLE 连接失败：{e}");
                bluelink_services::log_line("app", &m);
                m
            })?
        }
        _ => {
            let central = state
                .central
                .clone()
                .ok_or_else(|| ble_absent_err(state, "蓝牙不可用"))?;
            // 连前停扫释放 BLE 无线电时隙，减少 Mac ↔ Windows 连接超时与掉线
            let _ = central.stop_scan().await;
            central.connect(device_id).await.map_err(|e| {
                let m = format!("蓝牙连接失败：{e}");
                bluelink_services::log_line("app", &m);
                m
            })?
        }
    };
    // 取消核对（一）：传输层已连上但尝试已被取消（经典 connect 可能阻塞很久
    // 才迟到成功）——直接丢弃连接，不进握手
    if !state.connect_current(gen) {
        drop(conn);
        return Err("连接已取消".into());
    }
    let peer = state
        .node
        .attach(conn, false, code_clean)
        .await
        .map_err(|e| {
            let m = e.to_string();
            bluelink_services::log_line("app", &format!("蓝牙连接失败（握手阶段）：{m}"));
            m
        })?;
    // 取消核对（二）：握手期间被取消——立即断开，不进会话
    if !state.connect_current(gen) {
        state.node.disconnect().await;
        return Err("连接已取消".into());
    }
    Ok(peer.name)
}

/// 自动重连拨号器（v2.6.2 / v1.5.3 加固）：服务层在意外断线时回调。按 attach 时
/// 登记的路线重新拨号——"tcp:<addr>" 走局域网（开发者模式测试路），
/// "bt:<kind>:<扫描id>" 走对应蓝牙中心端；BLE/SimpleBLE 先停扫清旧缓存、重扫按名捕获
/// 新鲜地址、再停扫建链，全程纳入双边同连仲裁并在拿到新地址后刷新回拨路线。
fn make_reconnect_dialer(
    central: Option<std::sync::Arc<bluelink_transport::ble::BleCentral>>,
    classic: Option<std::sync::Arc<bluelink_transport::classic::ClassicCentral>>,
    sble: Option<std::sync::Arc<bluelink_transport::simpleble::SbleCentral>>,
    // QA 311：10049 自愈已下沉 transport，拨号器不再重建监听；
    // 参数保留（调用方仍传），以下划线标明未使用。
    _classic_server: Option<std::sync::Arc<bluelink_transport::classic::ClassicServer>>,
    ble_server: Option<std::sync::Arc<bluelink_transport::ble::BleServer>>,
) -> bluelink_services::ReconnectDialer {
    std::sync::Arc::new(move |node, target, gen| {
        let (central, classic, sble, ble_server) = (
            central.clone(),
            classic.clone(),
            sble.clone(),
            ble_server.clone(),
        );
        Box::pin(async move {
            // QA 318：拨号前再核对一次——循环里 is_connected 检查与拨号
            // 之间仍有窗口，入站可能刚连上；已连接时不拨号。循环收到
            // 此错时 is_connected 为真，不记失败、直接判重连成功停手。
            if node.is_connected().await {
                return Err("已连接，无需重拨".to_string());
            }
            // v1.5.3：断线重连期间顺手核查本机 BLE 广播是否活着，
            // 防止对端尝试反向连回时因本机广播曾被系统暂停而扫不到。
            if let Some(srv) = &ble_server {
                let _ = srv.ensure_advertising("自动重连前检查").await;
            }
            // 纳入双边同连仲裁（与手动 bt_connect 同口径），双端同时重连时确定让行不打架
            let out_gen = node.begin_outbound_attempt(&target.name).await;
            let dial_res = async {
                let (conn, fresh_route) =
                    dial_reconnect_route(&central, &classic, &sble, &target).await?;
                if !node.reconnect_should_continue(gen) {
                    drop(conn);
                    return Err("重连已被取消".to_string());
                }
                // 重扫拿到新鲜地址/广播名时刷新回拨目标，下次断线不再死抱陈旧旧 ID
                if let Some((route, scan_name)) = fresh_route {
                    node.set_pending_route_with_scan_name(route, scan_name)
                        .await;
                }
                node.attach(conn, false, &target.code)
                    .await
                    .map_err(|e| e.to_string())?;
                Ok(())
            }
            .await;
            node.end_outbound_attempt(out_gen).await;
            dial_res
        })
    })
}

async fn dial_reconnect_route(
    central: &Option<std::sync::Arc<bluelink_transport::ble::BleCentral>>,
    classic: &Option<std::sync::Arc<bluelink_transport::classic::ClassicCentral>>,
    sble: &Option<std::sync::Arc<bluelink_transport::simpleble::SbleCentral>>,
    target: &bluelink_services::ReconnectTarget,
) -> Result<(bluelink_transport::Conn, Option<(String, Option<String>)>), String> {
    if let Some(addr) = target.route.strip_prefix("tcp:") {
        let conn = bluelink_transport::connect_tcp(addr)
            .await
            .map_err(|e| e.to_string())?;
        return Ok((conn, None));
    }
    let rest = target
        .route
        .strip_prefix("bt:")
        .ok_or_else(|| "未知重连路线".to_string())?;
    let (kind, id) = rest
        .split_once(':')
        .ok_or_else(|| "重连路线格式错误".to_string())?;
    match kind {
        "classic" => {
            let c = classic.clone().ok_or("经典蓝牙不可用")?;
            let conn = c.connect(id).await.map_err(|e| e.to_string())?;
            Ok((conn, None))
        }
        "simpleble" => {
            let c = sble.clone().ok_or("SimpleBLE 不可用")?;
            // #19 / v1.5.3 捕获先行：先停扫清旧缓存、重启扫描捕获新鲜条目、停扫后再连，
            // 绝不带扫描抢占无线电、也不拿缓存旧句柄硬连。
            let _ = c.stop_scan().await;
            c.forget_device(id).await;
            let _ = c.start_scan().await;
            let fresh =
                poll_ble_candidate(10, &target.name, target.scan_name.as_deref(), id, || {
                    c.list_found()
                })
                .await;
            let _ = c.stop_scan().await;
            let (first_id, fresh_meta) = match fresh {
                Some((fid, fname)) => (
                    fid.clone(),
                    Some((format!("bt:simpleble:{fid}"), Some(fname))),
                ),
                None => (id.to_string(), None),
            };
            match c.connect(&first_id).await {
                Ok(conn) => Ok((conn, fresh_meta)),
                Err(e) if e.to_string().to_lowercase().contains("bad exception") => {
                    // #18：bad exception = 适配器状态损坏，先重初始化再捕获重连
                    bluelink_services::log_line(
                        "simpleble",
                        "自动重连撞上 bad exception：重初始化适配器后重新捕获",
                    );
                    c.reinit().await;
                    let _ = c.start_scan().await;
                    let fresh2 = poll_ble_candidate(
                        10,
                        &target.name,
                        target.scan_name.as_deref(),
                        id,
                        || c.list_found(),
                    )
                    .await;
                    let _ = c.stop_scan().await;
                    match fresh2 {
                        Some((fid, fname)) => {
                            let conn = c.connect(&fid).await.map_err(|e| e.to_string())?;
                            Ok((conn, Some((format!("bt:simpleble:{fid}"), Some(fname)))))
                        }
                        None => Err("重初始化后重扫未找到目标设备".to_string()),
                    }
                }
                Err(e) => Err(e.to_string()),
            }
        }
        _ => {
            let c = central.clone().ok_or("蓝牙不可用")?;
            // #19 / v1.5.3 捕获先行：停扫 → 退订并标记旧 ID 陈旧 → 重启扫描 →
            // 优先捕获新鲜地址 → 停扫释放无线电 → 建立全新 GATT 连接。
            let _ = c.stop_scan().await;
            c.forget_device(id).await;
            let _ = c.start_scan().await;
            let fresh =
                poll_ble_candidate(10, &target.name, target.scan_name.as_deref(), id, || {
                    c.list_found()
                })
                .await;
            let _ = c.stop_scan().await;
            let (first_id, fresh_meta) = match fresh {
                Some((fid, fname)) => (fid.clone(), Some((format!("bt:ble:{fid}"), Some(fname)))),
                None => (id.to_string(), None),
            };
            let conn = c.connect(&first_id).await.map_err(|e| e.to_string())?;
            Ok((conn, fresh_meta))
        }
    }
}

/// 在给定秒数内轮询扫描结果，按广播名/设备名捕获新鲜条目（重连与清缓存重试共用）：
/// 先静待 600ms 让真实新广播落地（避免第 0ms 抓到 btleplug 未淘汰的旧缓存）；
/// 前 3 秒仅接受非 old_id 的新鲜地址，超过 3 秒仍未见新地址再允许回落原地址（未换地址场景）。
async fn poll_ble_candidate<F, Fut>(
    secs: u64,
    peer_name: &str,
    scan_name: Option<&str>,
    old_id: &str,
    mut list: F,
) -> Option<(String, String)>
where
    F: FnMut() -> Fut,
    Fut: std::future::Future<
        Output = Result<
            Vec<bluelink_transport::ble::FoundDevice>,
            bluelink_transport::TransportError,
        >,
    >,
{
    let started = std::time::Instant::now();
    let deadline = started + std::time::Duration::from_secs(secs);
    let fresh_only_until = started + std::time::Duration::from_secs(3);
    tokio::time::sleep(std::time::Duration::from_millis(600)).await;
    loop {
        let allow_old_id = std::time::Instant::now() >= fresh_only_until;
        if let Ok(devices) = list().await {
            if let Some(hit) =
                match_ble_candidate(&devices, peer_name, scan_name, old_id, allow_old_id)
            {
                return Some(hit);
            }
        }
        if std::time::Instant::now() >= deadline {
            return None;
        }
        tokio::time::sleep(std::time::Duration::from_millis(450)).await;
    }
}

#[tauri::command]
async fn disconnect(state: State<'_, AppState>) -> Result<(), String> {
    state.node.disconnect().await;
    Ok(())
}

/// 连接尝试令牌：发起连接时领取代号；取消时把计数推进，旧代号即作废。
impl AppState {
    fn begin_connect(&self) -> u64 {
        self.connect_gen
            .fetch_add(1, std::sync::atomic::Ordering::SeqCst)
            + 1
    }

    fn connect_current(&self, gen: u64) -> bool {
        self.connect_gen.load(std::sync::atomic::Ordering::SeqCst) == gen
    }
}

/// 取消正在进行的连接尝试：立即作废其令牌。底层连接（尤其经典蓝牙阻塞在
/// 系统 connect 里）可能迟到才返回，连接命令会在接管前/后核对令牌，
/// 作废的尝试自行收尾（断开），绝不进会话、不写上次连接记录。
#[tauri::command]
async fn cancel_connect(state: State<'_, AppState>) -> Result<(), String> {
    state
        .connect_gen
        .fetch_add(1, std::sync::atomic::Ordering::SeqCst);
    bluelink_services::log_line("app", "用户取消了正在进行的连接尝试（令牌已作废）");
    Ok(())
}

#[tauri::command]
async fn send_text(
    state: State<'_, AppState>,
    text: String,
    reply_to: Option<String>,
    conversation_id: Option<String>,
) -> Result<Message, String> {
    state
        .node
        .send_text(&text, reply_to, conversation_id.as_deref())
        .await
        .map_err(|e| e.to_string())
}

#[tauri::command]
async fn send_file_path(
    state: State<'_, AppState>,
    path: String,
    conversation_id: Option<String>,
) -> Result<String, String> {
    state
        .node
        .send_file(std::path::Path::new(&path), conversation_id.as_deref())
        .await
        .map_err(|e| e.to_string())
}

/// 批量发送文件（v1.0.4 #8）：待发队列里的普通文件整批下发——整批
/// 消息先全部上屏并标「排队中」，再由服务层逐个真传；返回逐个的
/// 失败说明（空数组 = 全部发出），前端逐条 toast。
#[tauri::command]
async fn send_files_batch(
    state: State<'_, AppState>,
    paths: Vec<String>,
    conversation_id: Option<String>,
) -> Result<Vec<String>, String> {
    let paths: Vec<std::path::PathBuf> = paths.iter().map(std::path::PathBuf::from).collect();
    state
        .node
        .send_files_batch(&paths, conversation_id.as_deref())
        .await
        .map_err(|e| e.to_string())
}

/// 发送图片组（v2.6.0）：多张图片合并为一条消息发送，返回组消息 ID。
#[tauri::command]
async fn send_image_group(
    state: State<'_, AppState>,
    paths: Vec<String>,
    conversation_id: Option<String>,
) -> Result<String, String> {
    let paths: Vec<std::path::PathBuf> = paths.iter().map(std::path::PathBuf::from).collect();
    state
        .node
        .send_image_group(&paths, conversation_id.as_deref())
        .await
        .map_err(|e| e.to_string())
}

/// 图片组成员文件信息（组气泡缩略图/查看器/保存全部用），顺序与组内一致。
#[tauri::command]
fn group_files(
    state: State<'_, AppState>,
    message_id: String,
) -> Result<Vec<FileInfoView>, String> {
    Ok(state
        .node
        .group_files(&message_id)
        .map_err(|e| e.to_string())?
        .into_iter()
        .map(|f| FileInfoView {
            name: f.name,
            size: f.size,
            path: f.path,
            exists: f.exists,
        })
        .collect())
}

/// 「保存全部图片」：组内图片按序复制到目标目录（1、2、3…保留扩展名）。
/// 返回（成功数， 总数），前端据此提示。
#[tauri::command]
async fn save_group_images(
    state: State<'_, AppState>,
    message_id: String,
    dir: String,
) -> Result<(usize, usize), String> {
    let node = state.node.clone();
    tokio::task::spawn_blocking(move || {
        node.save_group_images(&message_id, std::path::Path::new(&dir))
            .map_err(|e| e.to_string())
    })
    .await
    .map_err(|e| e.to_string())?
}

/// 把一段文本（代码/长文）落成本地文档后按文件发送：前端负责识别类型与命名，
/// 这里消毒文件名防路径穿越，写入数据目录的 outbox 再走文件引擎发送。
#[tauri::command]
async fn send_document(
    state: State<'_, AppState>,
    name: String,
    content: String,
    conversation_id: Option<String>,
) -> Result<String, String> {
    state
        .node
        .verify_active_conversation(conversation_id.as_deref())
        .await
        .map_err(|e| e.to_string())?;
    let safe: String = name
        .chars()
        .map(|c| {
            if c.is_alphanumeric() || matches!(c, '.' | '-' | '_') {
                c
            } else {
                '_'
            }
        })
        .collect();
    let safe = safe.trim_matches('.').to_string();
    if safe.is_empty() || !safe.contains('.') {
        return Err("文件名无效".into());
    }
    let dir = state.data_dir.join("outbox");
    std::fs::create_dir_all(&dir).map_err(|e| e.to_string())?;
    let path = dir.join(&safe);
    std::fs::write(&path, content).map_err(|e| e.to_string())?;
    state
        .node
        .send_file(&path, conversation_id.as_deref())
        .await
        .map_err(|e| e.to_string())
}

#[tauri::command]
async fn send_typing(
    state: State<'_, AppState>,
    typing: bool,
    conversation_id: Option<String>,
) -> Result<(), String> {
    state
        .node
        .send_typing(typing, conversation_id.as_deref())
        .await;
    Ok(())
}

#[tauri::command]
fn list_conversations(state: State<'_, AppState>) -> Result<Vec<Conversation>, String> {
    state
        .node
        .storage
        .list_conversations()
        .map_err(|e| e.to_string())
}

#[tauri::command]
async fn list_messages(
    state: State<'_, AppState>,
    conversation_id: String,
    before: Option<i64>,
    limit: Option<i64>,
) -> Result<Vec<Message>, String> {
    let node = state.node.clone();
    let lim = limit.unwrap_or(200);
    tokio::task::spawn_blocking(move || {
        node.storage
            .list_messages(&conversation_id, before, lim)
            .map_err(|e| e.to_string())
    })
    .await
    .map_err(|e| e.to_string())?
}

/// 向下翻页（QA 333）：取某条之后的消息，时间正序返回
#[tauri::command]
async fn list_messages_after(
    state: State<'_, AppState>,
    conversation_id: String,
    after: i64,
    limit: Option<i64>,
) -> Result<Vec<Message>, String> {
    let node = state.node.clone();
    let lim = limit.unwrap_or(200);
    tokio::task::spawn_blocking(move || {
        node.storage
            .list_messages_after(&conversation_id, after, lim)
            .map_err(|e| e.to_string())
    })
    .await
    .map_err(|e| e.to_string())?
}

/// 围绕目标消息的定位窗口（v1.4.1）：突破 2000 条冷定位上限，仅返回窗口内行
#[tauri::command]
async fn list_messages_around(
    state: State<'_, AppState>,
    conversation_id: String,
    message_id: String,
    before: Option<i64>,
    after: Option<i64>,
) -> Result<Option<bluelink_domain::MessageWindow>, String> {
    let node = state.node.clone();
    let b = before.unwrap_or(60);
    let a = after.unwrap_or(60);
    tokio::task::spawn_blocking(move || {
        node.storage
            .list_messages_around(&conversation_id, &message_id, b, a)
            .map_err(|e| e.to_string())
    })
    .await
    .map_err(|e| e.to_string())?
}

/// 会话自然日锚点列表（v1.4.1）：轻量构建全历史日期点列
#[tauri::command]
async fn list_conversation_day_anchors(
    state: State<'_, AppState>,
    conversation_id: String,
) -> Result<Vec<bluelink_domain::DayAnchor>, String> {
    let node = state.node.clone();
    tokio::task::spawn_blocking(move || {
        node.storage
            .list_conversation_day_anchors(&conversation_id)
            .map_err(|e| e.to_string())
    })
    .await
    .map_err(|e| e.to_string())?
}

#[tauri::command]
async fn search_messages(
    state: State<'_, AppState>,
    query: String,
) -> Result<Vec<Message>, String> {
    let node = state.node.clone();
    tokio::task::spawn_blocking(move || {
        node.storage
            .search_messages(&query)
            .map_err(|e| e.to_string())
    })
    .await
    .map_err(|e| e.to_string())?
}

#[tauri::command]
fn set_message_tags(
    state: State<'_, AppState>,
    message_id: String,
    tags: Vec<String>,
) -> Result<(), String> {
    state
        .node
        .storage
        .set_message_tags(&message_id, &tags)
        .map_err(|e| e.to_string())
}

#[tauri::command]
fn get_message_tags(state: State<'_, AppState>, message_id: String) -> Result<Vec<String>, String> {
    state
        .node
        .storage
        .get_message_tags(&message_id)
        .map_err(|e| e.to_string())
}

#[tauri::command]
fn list_tags(state: State<'_, AppState>) -> Result<Vec<Tag>, String> {
    state.node.storage.list_tags().map_err(|e| e.to_string())
}

/// 设置标签颜色（调色板序号 0–8，0 为默认），供聊天页右上角彩签自定义颜色。
#[tauri::command]
fn set_tag_color(state: State<'_, AppState>, tag: String, color: i64) -> Result<(), String> {
    if !(0..=8).contains(&color) {
        return Err("颜色序号无效".into());
    }
    state
        .node
        .storage
        .set_tag_color(&tag, color)
        .map_err(|e| e.to_string())
}

#[tauri::command]
async fn list_messages_by_tag(
    state: State<'_, AppState>,
    tag: String,
) -> Result<Vec<Message>, String> {
    let node = state.node.clone();
    tokio::task::spawn_blocking(move || node.storage.list_messages_by_tag(&tag))
        .await
        .map_err(|e| e.to_string())?
        .map_err(|e| e.to_string())
}

fn parse_mark(kind: &str) -> Result<MarkKind, String> {
    match kind {
        "favorite" => Ok(MarkKind::Favorite),
        "pin" => Ok(MarkKind::Pin),
        _ => Err("未知标记类型".into()),
    }
}

#[tauri::command]
fn toggle_mark(
    state: State<'_, AppState>,
    message_id: String,
    kind: String,
) -> Result<bool, String> {
    state
        .node
        .storage
        .toggle_mark(&message_id, parse_mark(&kind)?)
        .map_err(|e| e.to_string())
}

#[tauri::command]
async fn list_marked(state: State<'_, AppState>, kind: String) -> Result<Vec<Message>, String> {
    let mark = parse_mark(&kind)?;
    let node = state.node.clone();
    tokio::task::spawn_blocking(move || node.storage.list_marked(mark))
        .await
        .map_err(|e| e.to_string())?
        .map_err(|e| e.to_string())
}

#[tauri::command]
fn save_draft(
    state: State<'_, AppState>,
    conversation_id: String,
    text: String,
) -> Result<(), String> {
    state
        .node
        .storage
        .save_draft(&conversation_id, &text)
        .map_err(|e| e.to_string())
}

/// 把文本写入指定路径（聊天记录导出用，路径由保存对话框选定）。
#[tauri::command]
async fn save_text_file(path: String, content: String) -> Result<(), String> {
    tokio::task::spawn_blocking(move || {
        std::fs::write(&path, content).map_err(|e| format!("写入失败：{e}"))
    })
    .await
    .map_err(|e| e.to_string())?
}

/// AI 文本附件入参（v1.0.1）：前端已解码为文本全文（类型/大小在入队
/// 时按查看器同口径校验过），后端在 services 里还有第二道上限闸。
#[derive(serde::Deserialize)]
struct AiAttachmentArg {
    name: String,
    content: String,
}

#[tauri::command]

async fn ai_send(
    state: State<'_, AppState>,
    text: String,
    thinking: Option<bool>,
    conversation_id: Option<String>,
    attachments: Option<Vec<AiAttachmentArg>>,
) -> Result<Message, String> {
    let atts: Vec<bluelink_services::AiAttachmentIn> = attachments
        .unwrap_or_default()
        .into_iter()
        .map(|a| bluelink_services::AiAttachmentIn {
            name: a.name,
            content: a.content,
        })
        .collect();
    let token = arm_ai_cancel(&state).await;
    let result = state
        .node
        .ai_send(&text, thinking, conversation_id, atts, Some(token.clone()))
        .await;
    disarm_cancel_slot(&state.ai_cancel, &token).await;
    result.map_err(ai_err_text)
}

/// AI 调用错误转前端文案：被用户停止时沿用既有口径「已停止生成」
/// （QA 277 前停止靠命令层 select 丢弃 future 实现、文案即此句；
/// 现改走协作式取消令牌，错误从服务层以 Cancelled 回来，文案对齐）。
fn ai_err_text(e: bluelink_services::ServiceError) -> String {
    match e {
        bluelink_services::ServiceError::Ai(bluelink_ai::AiError::Cancelled) => {
            "已停止生成".to_string()
        }
        e => e.to_string(),
    }
}

/// 给一条 AI 命令装上与停止按钮共用的取消令牌（QA 277）：登记到
/// 全局槽，ai_stop 触发后令牌沿服务层透传——直连关上游连接、经
/// 对端转发时真发取消帧请宿主停生成，不再只是本机不再等。
async fn arm_ai_cancel(state: &AppState) -> bluelink_ai::CancelToken {
    arm_cancel_slot(&state.ai_cancel).await
}

/// 令牌槽装填（FF03-1）：新命令接管停止按钮时先作废旧令牌——
/// 恢复 QA 277 前 oneshot 槽的语义（覆盖即 drop 旧 tx、先行命令
/// 随即中止）。AI 页与聊天页 @AI 是两个独立入口、可先后各起
/// 一条，若不作废，先行那条的令牌只剩任务自持、停止按钮够不
/// 着，生成会跑完为止。
async fn arm_cancel_slot(
    slot: &Mutex<Option<bluelink_ai::CancelToken>>,
) -> bluelink_ai::CancelToken {
    let token = bluelink_ai::CancelToken::new();
    let mut guard = slot.lock().await;
    if let Some(old) = guard.replace(token.clone()) {
        old.cancel();
    }
    token
}

/// 命令收尾清槽（FF03-2）：只清仍属本命令的令牌。清早了（无条
/// 件清）会误伤已接管的新命令；不清则槽里长期躺着已完成令牌，
/// ai_stop 会对着它空转返回 Ok、前端状态与实际不符。
async fn disarm_cancel_slot(
    slot: &Mutex<Option<bluelink_ai::CancelToken>>,
    token: &bluelink_ai::CancelToken,
) {
    let mut guard = slot.lock().await;
    if guard.as_ref().is_some_and(|t| t.is_same(token)) {
        *guard = None;
    }
}

/// AI 文本附件清单（v1.0.1）：整个会话一调用，前端按 message_id 分组
/// 给用户消息气泡挂文件片（名+大小，点击打开落盘副本）。
#[tauri::command]
async fn ai_attachments_map(
    state: State<'_, AppState>,
    conversation_id: String,
) -> Result<std::collections::HashMap<String, Vec<bluelink_domain::AiAttachment>>, String> {
    let node = state.node.clone();
    tokio::task::spawn_blocking(move || {
        let rows = node
            .storage
            .ai_attachments_for_conversation(&conversation_id)
            .map_err(|e| e.to_string())?;
        let mut map: std::collections::HashMap<String, Vec<bluelink_domain::AiAttachment>> =
            std::collections::HashMap::new();
        for r in rows {
            map.entry(r.message_id.clone()).or_default().push(r);
        }
        Ok(map)
    })
    .await
    .map_err(|e| e.to_string())?
}

/// ㉕ 新建 AI 会话（AI 页「新建会话」）。
#[tauri::command]
fn create_ai_conversation(
    state: State<'_, AppState>,
    title: Option<String>,
) -> Result<Conversation, String> {
    state
        .node
        .create_ai_conversation(title)
        .map_err(|e| e.to_string())
}

/// ㉕ AI 会话改名。
#[tauri::command]
fn rename_ai_conversation(
    state: State<'_, AppState>,
    conversation_id: String,
    title: String,
) -> Result<(), String> {
    state
        .node
        .rename_ai_conversation(&conversation_id, &title)
        .map_err(|e| e.to_string())
}

#[tauri::command]
fn delete_ai_conversation(
    state: State<'_, AppState>,
    conversation_id: String,
) -> Result<(), String> {
    state
        .node
        .delete_ai_conversation(&conversation_id)
        .map_err(|e| e.to_string())
}

/// v2.6.6 #10②：清空一条 AI 会话的聊天记录（默认会话唯一放行的编辑操作）。
/// v1.0.2 ④：delete_files=true 时连同本会话关联的托管边界内实体文件一并删除。
#[tauri::command]
async fn clear_ai_conversation_messages(
    state: State<'_, AppState>,
    conversation_id: String,
    delete_files: Option<bool>,
) -> Result<ClearHistoryResult, String> {
    let node = state.node.clone();
    let del = delete_files.unwrap_or(false);
    let (messages, files_deleted) = tokio::task::spawn_blocking(move || {
        node.clear_ai_conversation_messages(&conversation_id, del)
            .map_err(|e| e.to_string())
    })
    .await
    .map_err(|e| e.to_string())??;
    Ok(ClearHistoryResult {
        messages,
        files_deleted,
    })
}

/// 确保默认会话「AI 助手」（ai-default）的行存在（v2.6.2 补）：它原先
/// 只在首次发 AI 消息时才落库，会话条在那之前不显它、删除回落也被
/// 顶掉。前端加载会话条时缺了就调本命令补行（INSERT OR IGNORE 幂等）。
#[tauri::command]
fn ensure_ai_conversation(state: State<'_, AppState>) -> Result<String, String> {
    state
        .node
        .ensure_ai_conversation()
        .map_err(|e| e.to_string())
}

/// 聊天页「问AI」：把指定聊天消息作为上下文发给默认 AI，问答落在 AI 会话。
#[tauri::command]
async fn ai_ask_message(
    state: State<'_, AppState>,
    conversation_id: String,
    message_id: String,
    thinking: Option<bool>,
    extra: Option<String>,
) -> Result<Message, String> {
    let token = arm_ai_cancel(&state).await;
    let result = state
        .node
        .ai_ask_message(
            &conversation_id,
            &message_id,
            thinking,
            extra,
            Some(token.clone()),
        )
        .await;
    disarm_cancel_slot(&state.ai_cancel, &token).await;
    result.map_err(ai_err_text)
}

/// 聊天框 @AI 提问：source = local / peer / default，问答落在当前聊天会话（仅本机保存）。
#[tauri::command]
async fn chat_ask_ai(
    state: State<'_, AppState>,
    conversation_id: String,
    source: String,
    text: String,
    thinking: Option<bool>,
) -> Result<Message, String> {
    let token = arm_ai_cancel(&state).await;
    let result = state
        .node
        .chat_ask_ai(
            &conversation_id,
            bluelink_services::AiSource::parse(&source),
            &text,
            thinking,
            Some(token.clone()),
        )
        .await;
    disarm_cancel_slot(&state.ai_cancel, &token).await;
    result.map_err(ai_err_text)
}

/// 聊天里 @AI 回答的重新生成（v2.6.1）：按回答消息 ID 定位原问题重答。
#[tauri::command]
async fn chat_regenerate_ai(
    state: State<'_, AppState>,
    message_id: String,
    thinking: Option<bool>,
) -> Result<Message, String> {
    let token = arm_ai_cancel(&state).await;
    let result = state
        .node
        .chat_regenerate_ai(&message_id, thinking, Some(token.clone()))
        .await;
    disarm_cancel_slot(&state.ai_cancel, &token).await;
    result.map_err(ai_err_text)
}

/// 读取默认 AI 来源（auto / local / peer）。
#[tauri::command]
fn get_ai_source(state: State<'_, AppState>) -> Result<String, String> {
    Ok(state
        .node
        .storage
        .get_setting("ai_default_source")
        .map_err(|e| e.to_string())?
        .unwrap_or_else(|| "auto".to_string()))
}

/// 保存默认 AI 来源。
#[tauri::command]
fn set_ai_source(state: State<'_, AppState>, source: String) -> Result<(), String> {
    let v = match source.as_str() {
        "local" => "local",
        "peer" => "peer",
        _ => "auto",
    };
    state
        .node
        .storage
        .set_setting("ai_default_source", v)
        .map_err(|e| e.to_string())
}

#[tauri::command]
async fn ai_regenerate(
    state: State<'_, AppState>,
    thinking: Option<bool>,
    conversation_id: Option<String>,
) -> Result<Message, String> {
    let token = arm_ai_cancel(&state).await;
    let result = state
        .node
        .ai_regenerate(thinking, conversation_id, Some(token.clone()))
        .await;
    disarm_cancel_slot(&state.ai_cancel, &token).await;
    result.map_err(ai_err_text)
}

#[tauri::command]
async fn ai_stop(state: State<'_, AppState>) -> Result<(), String> {
    if let Some(token) = state.ai_cancel.lock().await.take() {
        token.cancel();
    }
    Ok(())
}

/// 从设置里组装完整 AI 配置（全字段唯一出处：命令层与启动恢复共用）。
fn load_ai_config(s: &bluelink_storage::Storage) -> AiConfig {
    let get = |k: &str| s.get_setting(k).ok().flatten().unwrap_or_default();
    AiConfig {
        base_url: get("ai_base"),
        api_key: get("ai_key"),
        model: get("ai_model"),
        stream: get("ai_stream") != "0",
        temperature: get("ai_temp")
            .parse::<f32>()
            .ok()
            .filter(|t| (0.0..=2.0).contains(t)),
        max_tokens: get("ai_max_tokens").parse::<u32>().ok().filter(|n| *n > 0),
        system_prompt: get("ai_prompt"),
    }
}

/// AI 配置回显（不回传密钥明文，只报是否已配置）。
#[derive(Serialize)]
struct AiConfigView {
    base_url: String,
    model: String,
    has_key: bool,
    /// 是否已完整配置（地址/密钥/模型齐全，与 AI 层 is_ready 同口径）：
    /// 前端据此在点「问AI」/@AI/AI 发送时先提醒未配置，不静默失败。
    configured: bool,
    stream: bool,
    temperature: Option<f32>,
    max_tokens: Option<u32>,
    system_prompt: String,
}

#[tauri::command]
fn get_ai_config(state: State<'_, AppState>) -> Result<AiConfigView, String> {
    let cfg = load_ai_config(&state.node.storage);
    Ok(AiConfigView {
        configured: cfg.is_ready(),
        has_key: !cfg.api_key.is_empty(),
        base_url: cfg.base_url,
        model: cfg.model,
        stream: cfg.stream,
        temperature: cfg.temperature,
        max_tokens: cfg.max_tokens,
        system_prompt: cfg.system_prompt,
    })
}

// 参数即前端 IPC 契约（AI 配置全字段），逐个平铺比打包对象更贴合现有调用方式。
#[allow(clippy::too_many_arguments)]
#[tauri::command]
async fn set_ai_config(
    state: State<'_, AppState>,
    base_url: String,
    api_key: String,
    model: String,
    stream: bool,
    temperature: Option<f64>,
    max_tokens: Option<u32>,
    system_prompt: String,
) -> Result<(), String> {
    let s = &state.node.storage;
    let set = |k: &str, v: &str| s.set_setting(k, v).map_err(|e| e.to_string());
    set("ai_base", &base_url)?;
    // 密钥留空表示不修改
    if !api_key.is_empty() {
        set("ai_key", &api_key)?;
    }
    set("ai_model", &model)?;
    set("ai_stream", if stream { "1" } else { "0" })?;
    set(
        "ai_temp",
        &temperature.map(|t| t.to_string()).unwrap_or_default(),
    )?;
    set(
        "ai_max_tokens",
        &max_tokens.map(|n| n.to_string()).unwrap_or_default(),
    )?;
    set("ai_prompt", &system_prompt)?;
    let cfg = load_ai_config(s);
    state
        .node
        .set_ai_config(if cfg.is_ready() { Some(cfg) } else { None })
        .await;
    Ok(())
}

/// 测试连接（v2.6.1 改）：用设置表单的当前值直测，不必先保存。
/// 密钥框留空 = 沿用已保存的密钥（表单从不回显密钥明文，留空语义即不修改），
/// 其余字段（地址/模型）一律以表单为准；测通了再保存也不迟。
#[tauri::command]
async fn test_ai_connection(
    state: State<'_, AppState>,
    base_url: String,
    api_key: String,
    model: String,
) -> Result<String, String> {
    let mut cfg = load_ai_config(&state.node.storage);
    cfg.base_url = base_url.trim().to_string();
    if !api_key.trim().is_empty() {
        cfg.api_key = api_key.trim().to_string();
    }
    cfg.model = model.trim().to_string();
    // 测试连接前刷新系统代理快照，避免切换代理/VPN 后沿用旧客户端
    state.node.refresh_ai_http_client();
    let client = AiClient::with_http(cfg, state.node.ai_http_client());
    let t0 = std::time::Instant::now();
    let reply = client
        .chat_once(&[ChatMessage {
            role: "user".into(),
            content: "ping".into(),
        }])
        .await
        .map_err(|e| e.to_string())?;
    Ok(format!(
        "连接成功（延迟约 {} ms），接口回复：{}",
        t0.elapsed().as_millis(),
        reply.chars().take(50).collect::<String>()
    ))
}

/// 用系统浏览器打开网址（设置页「项目」地址点击跳转用，v2.6.1）。
#[tauri::command]
fn open_external_url(url: String) -> Result<(), String> {
    bluelink_services::open_url(&url).map_err(|e| e.to_string())
}

/// 前端把关键错误原文写进运行日志（检查更新失败的插件原文等，
/// 界面上只展示人话版，原文留日志备查，v2.6.1）。
#[tauri::command]
fn log_frontend(msg: String) {
    let brief: String = msg.chars().take(300).collect();
    bluelink_services::log_line("ui", &brief);
}

/// 前端诊断日志（仅开发者模式落盘）：窗口恢复还焦点这类高频自检
/// 流水走这里，普通模式不记——用户口径：普通日志只留重要的。
#[tauri::command]
fn log_frontend_verbose(msg: String) {
    let brief: String = msg.chars().take(300).collect();
    bluelink_services::log_verbose("ui", &brief);
}

/// 主题切换像素快照（v1.3.11）：异步调用 WebView2 CapturePreview 捕获当前整窗
/// 真实帧缓冲 PNG 字节并经原始二进制通道返回，彻底消除克隆 DOM 交接时小字 ±1
/// 设备像素跳变。非 Windows 平台返回错误，前端自动降级到克隆遮罩。
#[tauri::command]
async fn capture_window_snapshot(
    window: tauri::WebviewWindow,
) -> Result<tauri::ipc::Response, String> {
    let png = win_snapshot::capture(&window).await?;
    Ok(tauri::ipc::Response::new(png))
}

/// 图片查看器「复制图片」（⑱）：按路径把当前显示的那张图经原生通道
/// 写进系统剪贴板（解码 + arboard 写图都在 services，阻塞活放
/// spawn_blocking）。成功返回尺寸文案供前端 toast。
#[tauri::command]
async fn copy_image_clipboard(state: State<'_, AppState>, path: String) -> Result<String, String> {
    let node = state.node.clone();
    let p = std::path::PathBuf::from(path);
    let (w, h) = tokio::task::spawn_blocking(move || node.copy_image_blocking(&p))
        .await
        .map_err(|e| format!("复制失败：{e}"))?
        .map_err(|e| e.to_string())?;
    Ok(format!("{w}×{h}"))
}

/// 复制纯文本到系统剪贴板（v1.4.2 兜底）：独立查看器窗口等场景下
/// `navigator.clipboard.writeText` 可能被拒绝，由后端原生剪贴板通道兜底写入。
#[tauri::command]
async fn copy_text_clipboard(state: State<'_, AppState>, text: String) -> Result<(), String> {
    let node = state.node.clone();
    tokio::task::spawn_blocking(move || node.copy_text_blocking(&text))
        .await
        .map_err(|e| format!("复制失败：{e}"))?
        .map_err(|e| e.to_string())
}

// ---------- 彩签分类（v2.2：颜色即分类） ----------
#[tauri::command]
fn list_categories(state: State<'_, AppState>) -> Result<Vec<Category>, String> {
    state
        .node
        .storage
        .list_categories()
        .map_err(|e| e.to_string())
}

#[tauri::command]
fn rename_category(state: State<'_, AppState>, color: i64, name: String) -> Result<(), String> {
    let name = name.trim();
    if !(0..=8).contains(&color) {
        return Err("颜色序号无效".into());
    }
    if name.is_empty() || name.chars().count() > 20 {
        return Err("分类名需为 1–20 字".into());
    }
    state
        .node
        .storage
        .rename_category(color, name)
        .map_err(|e| e.to_string())
}

#[tauri::command]
fn set_message_category(
    state: State<'_, AppState>,
    message_id: String,
    color: Option<i64>,
    note: Option<String>,
) -> Result<(), String> {
    if let Some(c) = color {
        if !(0..=8).contains(&c) {
            return Err("颜色序号无效".into());
        }
    }
    state
        .node
        .storage
        .set_message_category(&message_id, color.map(|c| (c, note)))
        .map_err(|e| e.to_string())
}

#[tauri::command]
fn get_message_category(
    state: State<'_, AppState>,
    message_id: String,
) -> Result<Option<MessageCategory>, String> {
    state
        .node
        .storage
        .get_message_category(&message_id)
        .map_err(|e| e.to_string())
}

#[tauri::command]
async fn list_messages_by_category(
    state: State<'_, AppState>,
    color: i64,
) -> Result<Vec<CategorizedMessage>, String> {
    let node = state.node.clone();
    tokio::task::spawn_blocking(move || node.storage.list_messages_by_category(color))
        .await
        .map_err(|e| e.to_string())?
        .map_err(|e| e.to_string())
}

#[tauri::command]
fn get_message(state: State<'_, AppState>, message_id: String) -> Result<Option<Message>, String> {
    state
        .node
        .storage
        .get_message(&message_id)
        .map_err(|e| e.to_string())
}

/// 删除一条消息记录（文件菜单「删除」；只删记录与本地索引，不动已落地的文件本体）。
#[tauri::command]
fn delete_message(state: State<'_, AppState>, message_id: String) -> Result<(), String> {
    state
        .node
        .storage
        .delete_message(&message_id)
        .map_err(|e| e.to_string())
}

// ---------- 传输控制 / 存储 / 文件 ----------
#[tauri::command]
async fn cancel_transfer(
    state: State<'_, AppState>,
    transfer_id: String,
    msg_id: String,
) -> Result<(), String> {
    state.node.cancel_transfer(&transfer_id, &msg_id).await;
    Ok(())
}

/// 整组取消（v1.0.7）：图片组圆环点击走这里，全员停发并落定。
#[tauri::command]
async fn cancel_group(state: State<'_, AppState>, group_id: String) -> Result<(), String> {
    state.node.cancel_group(&group_id).await;
    Ok(())
}

#[tauri::command]
async fn resend_message(state: State<'_, AppState>, message_id: String) -> Result<(), String> {
    state
        .node
        .resend_message(&message_id)
        .await
        .map_err(|e| e.to_string())
}

#[derive(Serialize)]
struct StorageStatsView {
    chat_count: i64,
    chat_bytes: i64,
    files_bytes: u64,
    files_count: u64,
    cache_bytes: u64,
    /// 当前接收文件保存目录（设置页展示，可修改）。
    download_dir: String,
    /// 运行日志所在目录（设置页展示，可打开）。
    log_dir: String,
}

#[tauri::command]
async fn storage_stats(state: State<'_, AppState>) -> Result<StorageStatsView, String> {
    // 统计要扫下载目录逐个文件取大小，是同步重活：放阻塞线程池跑，
    // 别占 Tauri 主线程（v2.5.1 修设置页开页卡顿的头号嫌疑即此）。
    let node = state.node.clone();
    let (s, log_dir, download_dir) = tokio::task::spawn_blocking(move || {
        let s = node.storage_stats();
        let log_dir = bluelink_services::log::log_path()
            .and_then(|p| p.parent().map(|d| d.to_string_lossy().to_string()))
            .unwrap_or_default();
        let download_dir = node.download_dir().to_string_lossy().to_string();
        (s, log_dir, download_dir)
    })
    .await
    .map_err(|e| e.to_string())?;
    Ok(StorageStatsView {
        chat_count: s.chat_count,
        chat_bytes: s.chat_bytes,
        files_bytes: s.files_bytes,
        files_count: s.files_count,
        cache_bytes: s.cache_bytes,
        download_dir,
        log_dir,
    })
}

/// 修改日志目录（传空 = 恢复默认 <数据目录>/logs），返回生效后的目录。
/// 旧目录文件不搬不删，只切换后续写入目标；「打开日志目录」走 log_path 自然跟随。
#[tauri::command]
fn set_log_dir(state: State<'_, AppState>, path: Option<String>) -> Result<String, String> {
    let dir = path.as_deref().filter(|s| !s.trim().is_empty());
    let effective = state
        .node
        .set_log_dir(dir.map(std::path::Path::new))
        .map_err(|e| e.to_string())?;
    Ok(effective.to_string_lossy().to_string())
}

/// 系统通知开关（设置键 sys_notify，默认开）：收到对方新消息且窗口不在前台时弹通知。
#[tauri::command]
fn get_sys_notify(state: State<'_, AppState>) -> Result<bool, String> {
    Ok(state
        .node
        .storage
        .get_setting("sys_notify")
        .map(|v| v.as_deref() != Some("0"))
        .unwrap_or(true))
}

#[tauri::command]
fn set_sys_notify(state: State<'_, AppState>, on: bool) -> Result<(), String> {
    state
        .node
        .storage
        .set_setting("sys_notify", if on { "1" } else { "0" })
        .map_err(|e| e.to_string())
}

/// 修改接收文件保存目录（传空 = 恢复默认），返回生效后的目录。
#[tauri::command]
fn set_download_dir(state: State<'_, AppState>, path: Option<String>) -> Result<String, String> {
    let dir = path.as_deref().filter(|s| !s.trim().is_empty());
    let effective = state
        .node
        .set_download_dir(dir.map(std::path::Path::new))
        .map_err(|e| e.to_string())?;
    Ok(effective.to_string_lossy().to_string())
}

/// 在系统文件管理器中打开当前接收文件保存目录（若目录尚不存在则自动补建）。
#[tauri::command]
fn open_download_dir(state: State<'_, AppState>) -> Result<(), String> {
    let dir = state.node.download_dir();
    std::fs::create_dir_all(&dir).map_err(|e| format!("无法访问保存目录：{e}"))?;
    bluelink_services::open_dir(&dir).map_err(|e| e.to_string())
}

/// 在系统文件管理器中打开运行日志目录。
#[tauri::command]
fn open_log_dir(state: State<'_, AppState>) -> Result<(), String> {
    let _ = &state;
    let path = bluelink_services::log::log_path().ok_or("日志尚未初始化")?;
    let dir = path.parent().ok_or("日志目录不存在")?;
    bluelink_services::open_dir(dir).map_err(|e| e.to_string())
}

#[tauri::command]
async fn clean_cache(state: State<'_, AppState>) -> Result<u64, String> {
    Ok(state.node.clean_cache().await)
}

/// 清空聊天记录的结果（v1.0.2 ④）：消息条数与一并删除的文件个数。
#[derive(Serialize)]
struct ClearHistoryResult {
    messages: u64,
    files_deleted: u64,
}

#[tauri::command]
async fn clear_chat_history(
    state: State<'_, AppState>,
    range: Option<String>,
    delete_files: Option<bool>,
) -> Result<ClearHistoryResult, String> {
    // #14：带范围参数走按范围清理（24h/7d/30d/all），缺省 = 全部（旧调用兼容）
    // v1.0.2 ④：delete_files=true 时连同范围内消息关联的托管边界内
    // 实体文件一并删除（后端执行，前端只传开关）。
    let node = state.node.clone();
    let del = delete_files.unwrap_or(false);
    let (messages, files_deleted) = tokio::task::spawn_blocking(move || {
        // 缺省（旧调用）也走范围口径的「全部」，如实返回删除条数
        // （第三方评审采纳：旧实现硬编码返回 0，界面会误报）
        let r = range.as_deref().unwrap_or("all");
        node.clear_chat_history_range(r, del)
            .map_err(|e| e.to_string())
    })
    .await
    .map_err(|e| e.to_string())??;
    Ok(ClearHistoryResult {
        messages,
        files_deleted,
    })
}

#[derive(Serialize)]
struct FileInfoView {
    name: String,
    size: u64,
    path: Option<String>,
    exists: bool,
}

#[tauri::command]
fn file_info(
    state: State<'_, AppState>,
    message_id: String,
) -> Result<Option<FileInfoView>, String> {
    Ok(state
        .node
        .file_info(&message_id)
        .map_err(|e| e.to_string())?
        .map(|f| FileInfoView {
            name: f.name,
            size: f.size,
            path: f.path,
            exists: f.exists,
        }))
}

/// 查看器内手动改名（v2.6.6，#8）：改名即该文件的最终身份（落库、
/// 应用托管文件同步改磁盘名），返回最终生效的文件名。
#[tauri::command]
fn rename_message_file(
    app: AppHandle,
    state: State<'_, AppState>,
    message_id: String,
    new_name: String,
) -> Result<String, String> {
    let final_name = state
        .node
        .rename_message_file(&message_id, &new_name)
        .map_err(|e| e.to_string())?;
    let new_path = state
        .node
        .storage
        .get_message(&message_id)
        .ok()
        .flatten()
        .and_then(|m| m.file_id)
        .and_then(|fid| state.node.storage.get_file(&fid).ok().flatten())
        .map(|f| f.path)
        .unwrap_or_default();
    if !new_path.is_empty() {
        let new_key = normalize_viewer_path_key(&new_path);
        if let Ok(mut map) = viewer_windows_map().lock() {
            for entry in map.values_mut() {
                if entry.msg_id.as_deref() == Some(message_id.as_str()) {
                    entry.path_key = new_key.clone();
                }
            }
        }
    }
    let _ = app.emit(
        "file_renamed",
        serde_json::json!({
            "message_id": message_id,
            "name": final_name,
            "path": new_path,
        }),
    );
    Ok(final_name)
}

/// 打开文件（#9 定版）：返回 "viewer" 表示应走内置查看器（文本/
/// 代码/脚本，前端据此开查看器）；"ok" 表示后端已处理（系统打开
/// 或文件夹定位，可执行类只定位、永不打开）。
#[tauri::command]
fn open_file(state: State<'_, AppState>, path: String) -> Result<String, String> {
    if !state.node.is_file_path_allowed(std::path::Path::new(&path)) {
        return Err("拒绝访问：该文件不在允许访问的范围内".into());
    }
    match bluelink_services::open_file(std::path::Path::new(&path)).map_err(|e| e.to_string())? {
        bluelink_services::OpenOutcome::Viewer => Ok("viewer".to_string()),
        bluelink_services::OpenOutcome::Done => Ok("ok".to_string()),
    }
}

#[derive(Clone)]
struct ViewerWindowEntry {
    path_key: String,
    msg_id: Option<String>,
}

fn viewer_windows_map(
) -> &'static std::sync::Mutex<std::collections::HashMap<String, ViewerWindowEntry>> {
    static MAP: std::sync::OnceLock<
        std::sync::Mutex<std::collections::HashMap<String, ViewerWindowEntry>>,
    > = std::sync::OnceLock::new();
    MAP.get_or_init(|| std::sync::Mutex::new(std::collections::HashMap::new()))
}

fn normalize_viewer_path_key(path: &str) -> String {
    let resolved = std::fs::canonicalize(path)
        .map(|p| p.to_string_lossy().into_owned())
        .unwrap_or_else(|_| path.to_string());
    #[cfg(windows)]
    {
        resolved.to_ascii_lowercase()
    }
    #[cfg(not(windows))]
    {
        resolved
    }
}

fn compute_viewer_position(
    app: &AppHandle,
    logical_w: f64,
    logical_h: f64,
    cascade_idx: usize,
) -> Option<(f64, f64)> {
    let main = app.get_webview_window("main")?;
    if main.is_minimized().unwrap_or(false) {
        return None;
    }
    let pos = main.outer_position().ok()?;
    // Windows 最小化或异常离屏坐标（如 -32000）直接回落居中
    if pos.x <= -10_000 || pos.y <= -10_000 {
        return None;
    }
    let scale = main.scale_factor().unwrap_or(1.0).max(0.5);
    let off_logical = 48.0 + 48.0 * ((cascade_idx % 6) as f64);
    let mut lx = pos.x as f64 / scale + off_logical;
    let mut ly = pos.y as f64 / scale + off_logical;
    if let Ok(Some(mon)) = main.current_monitor().or_else(|_| main.primary_monitor()) {
        let wa = mon.work_area();
        let m_scale = mon.scale_factor().max(0.5);
        let min_x = wa.position.x as f64 / m_scale;
        let min_y = wa.position.y as f64 / m_scale;
        let max_x = (min_x + wa.size.width as f64 / m_scale - logical_w).max(min_x);
        let max_y = (min_y + wa.size.height as f64 / m_scale - logical_h).max(min_y);
        lx = lx.clamp(min_x, max_x);
        ly = ly.clamp(min_y, max_y);
    }
    Some((lx, ly))
}

/// QA 354 / v1.4.2：把文本查看器弹到独立系统窗口（边看边聊）。
/// 必须是 `async fn` 并在 `spawn_blocking` 中调用 `WebviewWindowBuilder::build()`：
/// 在 Windows 上，同步命令直接跑在 WebView2 的 UI 线程 IPC 回调里，同步建窗会
/// 触发 WebView2 重入死锁（wry#583），导致新窗口异常且整个应用无法关闭。
/// 同一文件若已在独立查看器打开则直接唤到前台复用，避免重复建窗；窗口坐标钳制在
/// 当前显示器工作区内，并按主题预设标题栏与首帧底色消除深色闪白。
#[tauri::command]
#[allow(clippy::too_many_arguments)]
async fn open_viewer_window(
    app: AppHandle,
    path: String,
    name: String,
    theme: Option<String>,
    msg_id: Option<String>,
    scroll_top: Option<f64>,
    find_q: Option<String>,
) -> Result<String, String> {
    tokio::task::spawn_blocking(move || {
        use tauri::WebviewUrl;
        if !std::path::Path::new(&path).is_file() {
            return Err("文件不存在或已被移动".into());
        }
        let path_key = normalize_viewer_path_key(&path);
        // 清理已销毁的旧记录，并检查同一文件是否已在某个查看器窗口打开
        let existing = {
            let mut map = viewer_windows_map()
                .lock()
                .unwrap_or_else(|e| e.into_inner());
            map.retain(|lbl, _| app.get_webview_window(lbl).is_some());
            map.iter()
                .find(|(_, e)| e.path_key == path_key)
                .map(|(lbl, _)| lbl.clone())
        };
        if let Some(existing_label) = existing {
            if let Some(win) = app.get_webview_window(&existing_label) {
                let _ = win.show();
                let _ = win.unminimize();
                let _ = win.set_focus();
                let wv: &tauri::Webview<tauri::Wry> = win.as_ref();
                let _ = wv.set_focus();
                return Ok(existing_label);
            }
        }

        static VIEWER_SEQ: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);
        let n = VIEWER_SEQ.fetch_add(1, std::sync::atomic::Ordering::SeqCst) + 1;
        let label = format!("viewer-{n}");
        let req = serde_json::json!({
            "path": path,
            "name": name,
            "label": label,
            "msgId": msg_id,
            "scrollTop": scroll_top.unwrap_or(0.0),
            "findQ": find_q,
        });
        let req_json = serde_json::to_string(&req)
            .map_err(|e| e.to_string())?
            .replace('\u{2028}', "\\u2028")
            .replace('\u{2029}', "\\u2029");
        let init_script = format!("window.__VIEWER_REQ__={req_json};");

        let explicit_theme = match theme.as_deref() {
            Some("dark") => Some(tauri::Theme::Dark),
            Some("light") => Some(tauri::Theme::Light),
            _ => None,
        };
        let effective_dark = match explicit_theme {
            Some(tauri::Theme::Dark) => true,
            Some(tauri::Theme::Light) => false,
            _ => app
                .get_webview_window("main")
                .and_then(|m| m.theme().ok())
                .map(|t| matches!(t, tauri::Theme::Dark))
                .unwrap_or(false),
        };
        let bg = if effective_dark {
            tauri::window::Color(0x17, 0x18, 0x1A, 0xFF)
        } else {
            tauri::window::Color(0xF5, 0xF5, 0xF4, 0xFF)
        };

        let logical_w = 900.0;
        let logical_h = 600.0;
        let cascade_idx = app
            .webview_windows()
            .keys()
            .filter(|l| l.starts_with("viewer-"))
            .count();

        let mut builder = tauri::WebviewWindowBuilder::new(
            &app,
            label.clone(),
            WebviewUrl::App("index.html".into()),
        )
        .title(&name)
        .inner_size(logical_w, logical_h)
        .min_inner_size(600.0, 400.0)
        .decorations(true)
        .theme(explicit_theme)
        .background_color(bg)
        .initialization_script(&init_script);

        if let Some((lx, ly)) = compute_viewer_position(&app, logical_w, logical_h, cascade_idx) {
            builder = builder.position(lx, ly);
        } else {
            builder = builder.center();
        }

        let win = builder.build().map_err(|e| e.to_string())?;
        {
            let mut map = viewer_windows_map()
                .lock()
                .unwrap_or_else(|e| e.into_inner());
            map.insert(label.clone(), ViewerWindowEntry { path_key, msg_id });
        }
        let cleanup_label = label.clone();
        win.on_window_event(move |event| {
            if let tauri::WindowEvent::Destroyed = event {
                if let Ok(mut map) = viewer_windows_map().lock() {
                    map.remove(&cleanup_label);
                }
            }
        });
        let _ = win.show();
        let _ = win.set_focus();
        Ok(label)
    })
    .await
    .map_err(|e| format!("弹出窗口失败：{e}"))?
}

/// QA 354 / v1.4.2：查看器窗口内关闭自己。仅允许 `viewer-*` 标签调用，防止误关主窗口；
/// 异步执行并使用 `destroy()` 立即释放窗口，避免在 IPC 回调里重入关窗事件导致卡死。
#[tauri::command]
async fn close_viewer_window(window: tauri::WebviewWindow) -> Result<(), String> {
    let label = window.label().to_string();
    if !label.starts_with("viewer-") {
        return Ok(());
    }
    if let Ok(mut map) = viewer_windows_map().lock() {
        map.remove(&label);
    }
    window.destroy().map_err(|e| e.to_string())
}

/// QA 354 / v1.4.2：强制销毁所有查看器弹出窗口（label 前缀 viewer-）。
/// 主窗口隐藏到托盘、托盘退出或应用重启前调用，不留孤儿窗口且不阻断退出流程。
fn close_viewer_windows(app: &AppHandle) {
    if let Ok(mut map) = viewer_windows_map().lock() {
        map.clear();
    }
    for (label, win) in app.webview_windows() {
        if label.starts_with("viewer-") {
            let _ = win.destroy();
        }
    }
}

/// 文本查看器的数据上限（v2.6.2 修订）：#9 定版——文本/代码大文件
/// 在查看器内降级打开（关高亮+虚拟渲染），不再以 10MB 为由回退
/// 系统打开（脚本类回退系统打开等于执行）。上限放宽到 100MB，
/// 超过才报错，且前端只许定位显示、不许系统打开。
const TEXT_VIEWER_MAX: u64 = 100 * 1024 * 1024;
/// 超过这个大小进入降级模式（关语法高亮，只保留虚拟滚动渲染）。
const TEXT_VIEWER_DEGRADE: u64 = 10 * 1024 * 1024;

#[derive(Serialize)]
struct TextFileView {
    size: u64,
    base64: String,
    /// 降级模式（大文件关高亮），前端据此跳过 tokenizer。
    degraded: bool,
}

/// 文本查看器数据源（v2.6.0）：读文件原始字节回前端（base64）。
/// 编码识别与解码由前端 TextDecoder 做（UTF-8 严格校验，失败回退
/// GBK）——WebView 自带解码器，后端零新增依赖、零体积增量。
#[tauri::command]
async fn read_text_file(
    window: tauri::Window,
    state: State<'_, AppState>,
    path: String,
) -> Result<TextFileView, String> {
    // 独立查看器等非主窗强制走白名单；主窗保留对任意本地文本的读取（供 AI 框选/拖/粘文本附件）。
    let is_main = window.label() == "main";
    let node = state.node.clone();
    tokio::task::spawn_blocking(move || {
        if !is_main && !node.is_file_path_allowed(std::path::Path::new(&path)) {
            return Err("拒绝访问：该文件不在允许访问的范围内".into());
        }
        use base64::{engine::general_purpose::STANDARD, Engine as _};
        let meta = std::fs::metadata(&path).map_err(|e| format!("文件不存在或不可读（{e}）"))?;
        if !meta.is_file() {
            return Err("不是文件".into());
        }
        if meta.len() > TEXT_VIEWER_MAX {
            return Err(format!("TOO_LARGE:{}", meta.len()));
        }
        let bytes = std::fs::read(&path).map_err(|e| format!("读取失败（{e}）"))?;
        Ok(TextFileView {
            size: bytes.len() as u64,
            degraded: meta.len() > TEXT_VIEWER_DEGRADE,
            base64: STANDARD.encode(&bytes),
        })
    })
    .await
    .map_err(|e| e.to_string())?
}

/// 把一个本地文件登记进 asset 协议可见范围（v2.6.0 查看器用）：
/// 图片/音视频经 convertFileSrc 直读本地文件，不经内存拷贝。
/// P0-2：只放行白名单内的文件——接收目录下的文件，或文件表里登记过
/// 的已发送/已接收文件原路径；其余（包括符号链接逃逸）一律拒绝，
/// 绝不因前端传入任意路径就放行本机文件。
#[tauri::command]
fn allow_asset_file(
    app: tauri::AppHandle,
    state: State<'_, AppState>,
    path: String,
) -> Result<(), String> {
    use tauri::Manager as _;
    if !state.node.is_asset_allowed(std::path::Path::new(&path)) {
        return Err("拒绝访问：该文件不在允许预览的范围内".into());
    }
    app.asset_protocol_scope()
        .allow_file(std::path::Path::new(&path))
        .map_err(|e| e.to_string())
}

#[tauri::command]
fn reveal_file(state: State<'_, AppState>, path: String) -> Result<(), String> {
    if !state.node.is_file_path_allowed(std::path::Path::new(&path)) {
        return Err("拒绝访问：该文件不在允许访问的范围内".into());
    }
    bluelink_services::reveal_file(std::path::Path::new(&path)).map_err(|e| e.to_string())
}

/// 把文件本体放进系统剪贴板（文件菜单「复制文件」）：Windows 写
/// CF_HDROP（等同资源管理器 Ctrl+C，粘到文件夹里出来的是文件本身，
/// 用户 2026-11-20 要求，路径回退在 Windows 作废）；其他平台返回
/// UNSUPPORTED 错误，前端维持原有回退（见 win_clipboard 模块说明）。
#[tauri::command]
async fn copy_file_to_clipboard(state: State<'_, AppState>, path: String) -> Result<(), String> {
    let node = state.node.clone();
    tokio::task::spawn_blocking(move || {
        if !node.is_file_path_allowed(std::path::Path::new(&path)) {
            return Err("拒绝访问：该文件不在允许访问的范围内".into());
        }
        win_clipboard::set_file_list(&[path.as_str()])
    })
    .await
    .map_err(|e| e.to_string())?
}

/// 读系统剪贴板里的文件列表（输入框粘贴文件时取真实路径）：在文件
/// 管理器里复制文件后剪贴板里就是文件对象格式。Ok(空)=没有文件对象；
/// UNSUPPORTED 错误=此平台暂未实现读取（见 win_clipboard 模块说明）。
/// 整个读取带 500ms 总截止（services 的 CLIPBOARD_READ_BUDGET）：
/// 剪贴板被占用/所有者无响应时降级为「没有文件」+ essential 日志，
/// 前端转走文字粘贴，绝不让粘贴被锁死的剪贴板无限期拖住。
#[tauri::command]
async fn clipboard_file_list() -> Result<Vec<String>, String> {
    tokio::task::spawn_blocking(|| {
        match bluelink_services::call_with_deadline(
            bluelink_services::CLIPBOARD_READ_BUDGET,
            win_clipboard::get_file_list,
        ) {
            Some(r) => r,
            None => {
                bluelink_services::log_line(
                    "clipboard",
                    "粘贴读取剪贴板文件列表降级：500ms 内无响应，按没有文件处理（文字粘贴不受影响）",
                );
                Ok(Vec::new())
            }
        }
    })
    .await
    .map_err(|e| e.to_string())?
}

/// 剪贴板里是否有图片（只查存在性，不落盘、不返回数据）：AI 框粘贴
/// 图片时，WebKitGTK 不向页面暴露图片项（DataTransfer 里什么都没有），
/// 文件路线也落空，前端用它补判，给「只收文本」的明确提示；有图片才
/// 返回 true，空剪贴板直接 false。只在既无文字又无文件对象时调用，
/// 不影响正常粘贴路径。存在性由 services 的轻量检查完成（不走 PNG
/// 编码，第三方评审）。
#[tauri::command]
async fn clipboard_has_image() -> Result<bool, String> {
    tokio::task::spawn_blocking(|| {
        bluelink_services::clipboard_has_image().map_err(|e| e.to_string())
    })
    .await
    .map_err(|e| e.to_string())?
}

/// 待发附件的一条入队信息（路径 + 大小）。
#[derive(Serialize)]
struct StagedFile {
    path: String,
    size: u64,
}

/// 粘贴图像回落：读系统剪贴板里的原始图像（截图等无文件形态的图），
/// 编码 PNG 落盘暂存，返回入队信息；剪贴板里没有图片返回 null——
/// 前端在文件路线、DataTransfer 图片都落空后才调它，两条路线都
/// 确实没有时才给用户提示（见 ui 粘贴分流注释）。
#[tauri::command]
async fn clipboard_take_image(state: State<'_, AppState>) -> Result<Option<StagedFile>, String> {
    let data_dir = state.data_dir.clone();
    tokio::task::spawn_blocking(move || {
        let Some(png) = bluelink_services::clipboard_image_png().map_err(|e| e.to_string())? else {
            return Ok(None);
        };
        if png.is_empty() || png.len() > 32 * 1024 * 1024 {
            return Err("图片数据无效或过大".into());
        }
        let dir = data_dir.join("pasted");
        std::fs::create_dir_all(&dir).map_err(|e| e.to_string())?;
        let name = format!("粘贴的图片-{}.png", bluelink_domain::now_ms());
        let path = dir.join(name);
        std::fs::write(&path, &png).map_err(|e| e.to_string())?;
        Ok(Some(StagedFile {
            path: path.to_string_lossy().to_string(),
            size: png.len() as u64,
        }))
    })
    .await
    .map_err(|e| e.to_string())?
}

/// 待发附件的入队校验信息：文件须存在且是普通文件，返回文件名与大小。
#[derive(Serialize)]
struct AttachInfo {
    name: String,
    size: u64,
}

#[tauri::command]
fn file_attach_info(path: String) -> Result<AttachInfo, String> {
    let p = std::path::Path::new(&path);
    let meta = std::fs::metadata(p).map_err(|e| format!("文件不存在或不可读（{e}）"))?;
    if !meta.is_file() {
        return Err("不是文件（文件夹不能直接发送）".to_string());
    }
    let name = p
        .file_name()
        .map(|s| s.to_string_lossy().to_string())
        .ok_or_else(|| "文件名无效".to_string())?;
    Ok(AttachInfo {
        name,
        size: meta.len(),
    })
}

/// 复制文件到目标路径（文件菜单「另存为」，目标由保存对话框选定）。
#[tauri::command]
async fn copy_file_as(state: State<'_, AppState>, src: String, dst: String) -> Result<(), String> {
    let node = state.node.clone();
    tokio::task::spawn_blocking(move || {
        if !node.is_file_path_allowed(std::path::Path::new(&src)) {
            return Err("拒绝访问：该文件不在允许访问的范围内".into());
        }
        if bluelink_services::is_same_file_path(
            std::path::Path::new(&src),
            std::path::Path::new(&dst),
        ) {
            return Ok(());
        }
        std::fs::copy(&src, &dst)
            .map(|_| ())
            .map_err(|e| format!("复制失败：{e}"))
    })
    .await
    .map_err(|e| e.to_string())?
}

/// 把超大段文字落盘暂存为文档文件，返回路径（v2.6.5，#2）：粘贴/发送
/// 遇到几十万行量级时，文字绝不进输入框、绝不当聊天正文发——前端在
/// 插入前采样判量级，超限直接调这里转成文件入待发队列。文件名由前端
/// 按采样分类给（代码后缀或 长文.txt），这里只做基本清洗。
#[tauri::command]
async fn stage_text_document(
    state: State<'_, AppState>,
    name: String,
    content: String,
) -> Result<String, String> {
    let data_dir = state.data_dir.clone();
    tokio::task::spawn_blocking(move || {
        let name: String = name
            .chars()
            .filter(|c| !matches!(c, '/' | '\\' | ':' | '*' | '?' | '"' | '<' | '>' | '|'))
            .collect();
        // 清洗后为空、或只剩 "." / ".." 这类相对路径名时回落默认名
        // （第三方评审采纳：dir.join(".") 会把暂存目录本身当写入目标）
        let trimmed = name.trim();
        let name = if trimmed.is_empty() || trimmed == "." || trimmed == ".." {
            "长文.txt".to_string()
        } else {
            name
        };
        if content.len() > 64 * 1024 * 1024 {
            return Err("内容过大，无法转为文件".into());
        }
        let dir = data_dir.join("pasted");
        std::fs::create_dir_all(&dir).map_err(|e| e.to_string())?;
        // 文件名就用分类名（收方看到的也是这个名）；同名冲突时加序号后缀
        let mut path = dir.join(&name);
        if path.exists() {
            let (stem, ext) = match name.rsplit_once('.') {
                Some((s, e)) if !s.is_empty() => (s.to_string(), format!(".{e}")),
                _ => (name.clone(), String::new()),
            };
            for n in 2..1000 {
                let candidate = dir.join(format!("{stem} ({n}){ext}"));
                if !candidate.exists() {
                    path = candidate;
                    break;
                }
            }
        }
        std::fs::write(&path, content).map_err(|e| e.to_string())?;
        Ok(path.to_string_lossy().to_string())
    })
    .await
    .map_err(|e| e.to_string())?
}

/// 把粘贴的图片落盘暂存，返回路径（前端在点发送时按文件发送；剪贴板图片只在无文字时走这里）。
#[tauri::command]
async fn stage_pasted_image(
    state: State<'_, AppState>,
    data_base64: String,
    ext: String,
) -> Result<String, String> {
    let data_dir = state.data_dir.clone();
    tokio::task::spawn_blocking(move || {
        let ext = match ext.to_lowercase().as_str() {
            "jpg" | "jpeg" => "jpg",
            "gif" => "gif",
            "webp" => "webp",
            _ => "png",
        };
        let bytes = base64_decode(&data_base64).ok_or("图片数据无效")?;
        if bytes.is_empty() || bytes.len() > 32 * 1024 * 1024 {
            return Err("图片数据无效或过大".into());
        }
        let dir = data_dir.join("pasted");
        std::fs::create_dir_all(&dir).map_err(|e| e.to_string())?;
        let name = format!("粘贴的图片-{}.{}", bluelink_domain::now_ms(), ext);
        let path = dir.join(name);
        std::fs::write(&path, bytes).map_err(|e| e.to_string())?;
        Ok(path.to_string_lossy().to_string())
    })
    .await
    .map_err(|e| e.to_string())?
}

/// 极简 Base64 解码（标准字母表，容忍空白与缺省填充）。
fn base64_decode(s: &str) -> Option<Vec<u8>> {
    fn val(c: u8) -> Option<u8> {
        match c {
            b'A'..=b'Z' => Some(c - b'A'),
            b'a'..=b'z' => Some(c - b'a' + 26),
            b'0'..=b'9' => Some(c - b'0' + 52),
            b'+' => Some(62),
            b'/' => Some(63),
            _ => None,
        }
    }
    let bytes: Vec<u8> = s.bytes().filter(|c| !c.is_ascii_whitespace()).collect();
    let mut out = Vec::with_capacity(bytes.len() * 3 / 4);
    for chunk in bytes.chunks(4) {
        let mut vals = [0u8; 4];
        let mut n = 0;
        let mut pad = 0;
        for (i, c) in chunk.iter().enumerate() {
            if *c == b'=' {
                pad += 1;
                vals[i] = 0;
            } else {
                vals[i] = val(*c)?;
                n += 1;
            }
        }
        if n + pad != 4 && chunk.len() == 4 {
            return None;
        }
        out.push((vals[0] << 2) | (vals[1] >> 4));
        if pad < 2 && chunk.len() > 2 {
            out.push((vals[1] << 4) | (vals[2] >> 2));
        }
        if pad < 1 && chunk.len() > 3 {
            out.push((vals[2] << 6) | vals[3]);
        }
        if chunk.len() < 4 {
            break;
        }
    }
    Some(out)
}

// ---------- AI 网关（转发许可 + 本地 API 服务） ----------
#[derive(Serialize)]
struct GatewaySettingsView {
    proxy_allow: bool,
    proxy_count: u64,
    proxy_tokens: u64,
    local_enabled: bool,
    local_running: bool,
    local_addr: String,
    local_has_key: bool,
    /// ㉙ 可用模型提示的数据面：model 取网关现成的 gateway_model()
    /// （本机配了是真实模型名，未配是占位名 bluelink-proxy），
    /// connected 是当前连接状态，前端据此区分三态口径。
    model: String,
    connected: bool,
}

fn gateway_view(state: &AppState) -> GatewaySettingsView {
    let s = &state.node.storage;
    let get = |k: &str| s.get_setting(k).ok().flatten().unwrap_or_default();
    let (count, tokens) = state.node.proxy_today_stats();
    GatewaySettingsView {
        proxy_allow: get("ai_proxy_allow") == "1",
        proxy_count: count,
        proxy_tokens: tokens,
        local_enabled: get("local_api_enabled") == "1",
        local_running: false, // 由命令层按任务句柄补齐
        local_addr: format!("http://127.0.0.1:{}/v1", local_api::PORT),
        local_has_key: !get("local_api_key").is_empty(),
        model: String::new(), // 由命令层异步补齐（gateway_model 是异步的）
        connected: false,
    }
}

#[tauri::command]
async fn get_gateway_settings(state: State<'_, AppState>) -> Result<GatewaySettingsView, String> {
    let mut v = gateway_view(&state);
    v.local_running = local_api::is_running();
    v.model = state.node.gateway_model().await;
    v.connected = state.node.is_connected().await;
    Ok(v)
}

/// 剪贴板同步状态（设置页展示）：本机开关、对方开关、是否已连接，
/// 以及触发方式/条数/快捷键与快捷键实际注册状态。
#[derive(Serialize)]
struct ClipboardSyncView {
    local: bool,
    peer: bool,
    connected: bool,
    mode: String,
    count: u32,
    hotkey: String,
    hotkey_registered: bool,
    force: bool,
    auto_max_kb: u32,
    manual_max_kb: u32,
}

#[tauri::command]
async fn get_clipboard_sync(state: State<'_, AppState>) -> Result<ClipboardSyncView, String> {
    let (local, peer, connected) = state.node.clipboard_status().await;
    let hotkey = state.node.clipboard_sync_hotkey();
    let hotkey_registered = CLIP_HOTKEY_ACTIVE
        .lock()
        .map(|a| a.as_deref() == Some(hotkey.as_str()))
        .unwrap_or(false);
    Ok(ClipboardSyncView {
        local,
        peer,
        connected,
        mode: state.node.clipboard_sync_mode().to_string(),
        count: state.node.clipboard_sync_count() as u32,
        hotkey,
        hotkey_registered,
        force: state.node.clipboard_force_sync(),
        auto_max_kb: state.node.clipboard_auto_max_kb() as u32,
        manual_max_kb: state.node.clipboard_manual_max_kb() as u32,
    })
}

#[tauri::command]
async fn set_clipboard_sync(
    state: State<'_, AppState>,
    app: AppHandle,
    on: bool,
) -> Result<(), String> {
    state
        .node
        .set_clipboard_sync(on)
        .await
        .map_err(|e| e.to_string())?;
    // 开关影响快捷键注册条件（同步开 + 手动方式才注册）
    refresh_clipboard_hotkey(&app, &state.node);
    refresh_win_v_hotkey(&app, &state.node);
    Ok(())
}

/// 设置剪贴板同步触发方式（auto/manual）：落库后刷新快捷键注册。
#[tauri::command]
async fn set_clipboard_sync_mode(
    state: State<'_, AppState>,
    app: AppHandle,
    mode: String,
) -> Result<(), String> {
    state
        .node
        .set_clipboard_sync_mode(&mode)
        .map_err(|e| e.to_string())?;
    refresh_clipboard_hotkey(&app, &state.node);
    refresh_win_v_hotkey(&app, &state.node);
    Ok(())
}

/// 设置占用时强制同步开关（QA 256：开启后遇占用 5 秒内持续重试）。
#[tauri::command]
async fn set_clipboard_force_sync(state: State<'_, AppState>, on: bool) -> Result<(), String> {
    state
        .node
        .set_clipboard_force_sync(on)
        .map_err(|e| e.to_string())
}

/// 设置一次同步的条数（1/2/3/5，其余在服务层回落 1）。
#[tauri::command]
async fn set_clipboard_sync_count(state: State<'_, AppState>, count: u32) -> Result<(), String> {
    state
        .node
        .set_clipboard_sync_count(count as usize)
        .map_err(|e| e.to_string())
}

/// 设置自动同步单份上限（KB，钳制与落库在服务层，即时生效）。
#[tauri::command]
async fn set_clipboard_auto_max_kb(state: State<'_, AppState>, kb: u32) -> Result<(), String> {
    state
        .node
        .set_clipboard_auto_max_kb(kb as usize)
        .map_err(|e| e.to_string())
}

/// 设置手动同步单份上限（KB，钳制与落库在服务层，即时生效）。
#[tauri::command]
async fn set_clipboard_manual_max_kb(state: State<'_, AppState>, kb: u32) -> Result<(), String> {
    state
        .node
        .set_clipboard_manual_max_kb(kb as usize)
        .map_err(|e| e.to_string())
}

/// 设置手动同步快捷键：先验格式（解析不过直接报错、不落库坏值），
/// 落库后刷新注册；手动方式下注册失败会经 refresh 发事件+日志上报。
#[tauri::command]
async fn set_clipboard_sync_hotkey(
    state: State<'_, AppState>,
    app: AppHandle,
    hotkey: String,
) -> Result<(), String> {
    if hotkey
        .parse::<tauri_plugin_global_shortcut::Shortcut>()
        .is_err()
    {
        return Err("这个组合键的格式不对，换一个试试".to_string());
    }
    state
        .node
        .set_clipboard_sync_hotkey(&hotkey)
        .map_err(|e| e.to_string())?;
    refresh_clipboard_hotkey(&app, &state.node);
    Ok(())
}

/// 手动同步结果（界面据 kind 给人话提示）。
#[derive(Serialize, Clone)]
struct ManualSyncView {
    kind: String,
    count: u32,
}

fn manual_sync_view(outcome: bluelink_services::ManualSyncOutcome) -> ManualSyncView {
    use bluelink_services::ManualSyncOutcome as O;
    let (kind, count) = match outcome {
        O::Sent(n) => ("sent", n as u32),
        O::NotConnected => ("not_connected", 0),
        O::LocalOff => ("local_off", 0),
        O::PeerOff => ("peer_off", 0),
        O::Empty => ("empty", 0),
        O::Occupied => ("occupied", 0),
    };
    ManualSyncView {
        kind: kind.to_string(),
        count,
    }
}

/// 立即同步一次（设置页按钮）：与全局快捷键走同一条服务层路径。
#[tauri::command]
async fn sync_clipboard_now(state: State<'_, AppState>) -> Result<ManualSyncView, String> {
    Ok(manual_sync_view(state.node.sync_clipboard_now().await))
}

/// 当前实际注册中的手动同步快捷键（用户设置的字符串）：注册/注销
/// 只走 refresh_clipboard_hotkey，设置页据此显示是否真生效。
static CLIP_HOTKEY_ACTIVE: std::sync::Mutex<Option<String>> = std::sync::Mutex::new(None);

/// 窗口曾被隐藏到托盘（v1.0.4 #5）：关闭拦截 hide 时置位，窗口重新
/// 获得焦点时由 setup 的窗口事件处理器消费并补发 window-restored——
/// v1.0.3 的后端信号只认「曾最小化」，关到托盘再打开这条最高频路径
/// 没信号、前端只剩不可靠的页面 focus 路径，托盘恢复后焦点仍丢。
static WINDOW_WAS_HIDDEN: std::sync::atomic::AtomicBool = std::sync::atomic::AtomicBool::new(false);
/// v1.4.2：进程已进入退出/重启流程的全局标记，置位后 CloseRequested 绝不再 prevent_close。
static APP_QUITTING: std::sync::atomic::AtomicBool = std::sync::atomic::AtomicBool::new(false);

/// 前端主界面已就绪（QA 303）：ui_ready 到达时置位。setup 的 8 秒兜底
/// 只在它从未置位（前端异常没调 ui_ready）时才亮窗——旧版兜底不查此
/// 标志，用户启动后 8 秒内关到托盘，8 秒一到窗口被兜底擅自亮出来
/// （用户实报「最小化到托盘，过一会自己弹出来一次」）。
static UI_READY: std::sync::atomic::AtomicBool = std::sync::atomic::AtomicBool::new(false);

/// 8 秒兜底是否该亮窗（QA 303 纯函数，单测钉死）：仅当前端从未就绪、
/// 用户没有主动藏窗、且窗口确实不可见时才亮。任一不满足都不许复活
/// 窗口——用户主动藏的窗，任何定时路径不得擅自打开。
fn fallback_should_show(ui_ready: bool, user_hidden: bool, visible: bool) -> bool {
    !ui_ready && !user_hidden && !visible
}

/// QA 288：任务栏/托盘「请求注意」的待处理标记——true 表示已请求
/// 注意且用户尚未回前台处理。连发多条只在 false→true 时真正请求
/// 一次，不叠加不重置；窗口获焦时清除（见 clear_attention）。
static ATTENTION_ACTIVE: std::sync::atomic::AtomicBool = std::sync::atomic::AtomicBool::new(false);
/// QA 288：托盘构建成功后登记的托盘 id 与原图标像素——tray-icon
/// 的默认 id 是随机唯一值，只能靠构建回执捕获，不能按固定名反查；
/// 闪烁线程据此在原图标与全透明图标间切换（QQ 式闪烁，槽位保留、
/// 邻位图标不动，QA 299）。
static ATTENTION_TRAY_ID: std::sync::OnceLock<tauri::tray::TrayIconId> = std::sync::OnceLock::new();
static ATTENTION_TRAY_ICON: std::sync::OnceLock<(Vec<u8>, u32, u32)> = std::sync::OnceLock::new();

/// 按当前设置刷新全局快捷键注册：仅在「同步开 + 手动方式」时注册
/// 存储的组合键；切回自动/关同步/改组合键时先注销旧的。注册失败
/// （多半被其他程序占用）不静默：打 essential 日志 + 发事件让界面
/// 弹提示，设置页也会显示快捷键未生效。
fn refresh_clipboard_hotkey(app: &AppHandle, node: &Arc<Node>) {
    use tauri_plugin_global_shortcut::GlobalShortcutExt as _;
    let want = if node.clipboard_local_on() && node.clipboard_sync_mode() == "manual" {
        Some(node.clipboard_sync_hotkey())
    } else {
        None
    };
    let mut active = CLIP_HOTKEY_ACTIVE.lock().unwrap_or_else(|e| {
        bluelink_services::log_line("clipboard", "快捷键状态锁中毒，已取回数据继续运行");
        e.into_inner()
    });
    if *active == want {
        return;
    }
    if let Some(old) = active.take() {
        let _ = app.global_shortcut().unregister(old.as_str());
    }
    let Some(hk) = want else { return };
    match app.global_shortcut().register(hk.as_str()) {
        Ok(()) => {
            bluelink_services::log_line("clipboard", &format!("手动同步快捷键已注册：{hk}"));
            *active = Some(hk);
        }
        Err(e) => {
            bluelink_services::log_line(
                "clipboard",
                &format!(
                    "手动同步快捷键注册失败：{hk}（{e}）——可能被其他程序占用，快捷键暂不生效，可用设置页的「立即同步一次」按钮"
                ),
            );
            let _ = app.emit(
                "clipboard_hotkey_error",
                format!("快捷键 {hk} 注册失败，可能被其他程序占用了，换一个组合键试试"),
            );
        }
    }
}

/// Win+V 观察触发（v1.0.4 #4，用户拍板「打开剪贴板的同时就是想同步
/// 一下」）：与全局快捷键同一生效条件（本机同步开 + 手动方式）。
/// 实现在 win_v_hotkey 模块：Windows 低级键盘钩子只观察不拦截——
/// Win+V 是系统保留组合、RegisterHotKey 注册不上；按键放行、系统
/// 剪贴板历史面板照常弹出，本机同时触发一次手动同步。红线：只认
/// Win+V，绝不记录任何其他按键。非 Windows 平台为空实现。
fn refresh_win_v_hotkey(app: &AppHandle, node: &Arc<Node>) {
    let _ = app;
    let want = node.clipboard_local_on() && node.clipboard_sync_mode() == "manual";
    win_v_hotkey::set_active(want);
}

#[tauri::command]
fn set_proxy_allow(state: State<'_, AppState>, on: bool) -> Result<(), String> {
    state
        .node
        .storage
        .set_setting("ai_proxy_allow", if on { "1" } else { "0" })
        .map_err(|e| e.to_string())
}

/// 开关本地 API 服务；key 为 Some 时更新本机访问密钥（空串 = 清除，None = 不修改）。
#[tauri::command]
async fn set_local_api(
    state: State<'_, AppState>,
    enabled: bool,
    key: Option<String>,
) -> Result<(), String> {
    let s = &state.node.storage;
    s.set_setting("local_api_enabled", if enabled { "1" } else { "0" })
        .map_err(|e| e.to_string())?;
    if let Some(k) = key {
        s.set_setting("local_api_key", k.trim())
            .map_err(|e| e.to_string())?;
    }
    let mut slot = state.local_api.lock().await;
    if let Some(h) = slot.take() {
        h.abort();
        local_api::mark_stopped();
    }
    if enabled {
        *slot = Some(local_api::spawn(state.node.clone()));
    }
    Ok(())
}

/// 软件更新安装完成后的重启（v2.5.2，前端 updater 流程专用命令）。
/// Linux 以 AppImage 运行时：updater 已把 $APPIMAGE 文件替换为新版，必须按
/// AppImage 路径重新拉起（进程内 current_exe 指向挂载/解压的旧副本路径，
/// 直接 restart 会启到旧版或失效路径）；其余情况走 Tauri 标准 restart。
#[tauri::command]
fn restart_app(app: AppHandle) {
    APP_QUITTING.store(true, std::sync::atomic::Ordering::SeqCst);
    close_viewer_windows(&app);
    #[cfg(target_os = "linux")]
    {
        if let Ok(img) = std::env::var("APPIMAGE") {
            if !img.is_empty() {
                let _ = std::process::Command::new(&img)
                    .arg("--appimage-extract-and-run")
                    .spawn();
                app.exit(0);
                return;
            }
        }
    }
    app.restart();
}

/// 中继更新要取的安装包平台键（与 latest.json 的 platforms 键一致）：
/// 按本机平台取本机要装的那一份，对端只按键代取、不做判断。
fn relay_update_platform() -> &'static str {
    #[cfg(target_os = "windows")]
    {
        "windows-x86_64-nsis"
    }
    #[cfg(target_os = "linux")]
    {
        "linux-x86_64-appimage"
    }
    #[cfg(target_os = "macos")]
    {
        "darwin-aarch64-app"
    }
    #[cfg(not(any(target_os = "windows", target_os = "linux", target_os = "macos")))]
    {
        "windows-x86_64-nsis"
    }
}

/// 中继更新分流状态：前端点「检查更新」直连失败后据此决定走中继
/// 还是给提示（未连接→提示先连对端；对端太旧不支持中继→如实提示）。
#[derive(serde::Serialize)]
struct RelayUpdateStatus {
    connected: bool,
    peer_name: String,
    peer_version: String,
    peer_relay: bool,
}

#[tauri::command]
async fn relay_update_status(state: State<'_, AppState>) -> Result<RelayUpdateStatus, String> {
    match state.node.peer_update_caps().await {
        Some((name, version, relay)) => Ok(RelayUpdateStatus {
            connected: true,
            peer_name: name,
            peer_version: version,
            peer_relay: relay,
        }),
        None => Ok(RelayUpdateStatus {
            connected: false,
            peer_name: String::new(),
            peer_version: String::new(),
            peer_relay: false,
        }),
    }
}

/// 中继查版本：请当前对端代取最新版信息（版本/说明/签名）。
#[tauri::command]
async fn relay_update_check(
    state: State<'_, AppState>,
) -> Result<bluelink_services::RelayUpdateInfo, String> {
    state
        .node
        .relay_update_check(relay_update_platform())
        .await
        .map_err(|e| e.to_string())
}

/// 中继取包的受理结果：请求 ID + 对端本次取包实际所据的版本与签名
/// （与下载同一次快照，前端据此核对所示版本、并以这份签名验包）。
#[derive(serde::Serialize)]
struct RelayFetchOutcome {
    req_id: String,
    version: Option<String>,
    signature: Option<String>,
}

/// 中继取包：请对端下载安装包并经蓝牙回传（进度与到达走传输/专用
/// 事件，前端按 update:{req_id} 对账）。
#[tauri::command]
async fn relay_update_fetch(state: State<'_, AppState>) -> Result<RelayFetchOutcome, String> {
    let (req_id, version, signature) = state
        .node
        .relay_update_fetch(relay_update_platform())
        .await
        .map_err(|e| e.to_string())?;
    Ok(RelayFetchOutcome {
        req_id,
        version,
        signature,
    })
}

/// 从应用配置里读 updater 公钥（tauri.conf.json 的
/// plugins.updater.pubkey，与插件读的是同一份——单一来源，不再在
/// 代码里硬编码第二份靠注释同步）。
fn updater_pubkey(app: &AppHandle) -> Result<String, String> {
    let cfg = serde_json::to_value(app.config()).map_err(|e| format!("读应用配置失败：{e}"))?;
    cfg.pointer("/plugins/updater/pubkey")
        .and_then(|v| v.as_str())
        .map(|s| s.to_string())
        .ok_or_else(|| "应用配置缺少更新公钥".to_string())
}

/// 中继更新包验签本体（与 updater 插件同口径）：minisign 验签 +
/// 签名可信注释里的版本必须等于用户确认过的预期版本——可信注释被
/// 签名覆盖、伪造不了，这一步把「所示版本—签名—包」钉成同一份，
/// 对端回传旧版包/错位签名都过不去。公钥是公开信息、非秘密。
fn do_verify_update_package(
    pubkey_b64: &str,
    path: &str,
    signature: &str,
    expected_version: &str,
) -> Result<(), String> {
    use base64::{engine::general_purpose::STANDARD, Engine as _};
    use minisign_verify::{PublicKey, Signature};
    let data = std::fs::read(path).map_err(|e| format!("读取更新包失败：{e}"))?;
    let pk_text = String::from_utf8(
        STANDARD
            .decode(pubkey_b64)
            .map_err(|e| format!("公钥解码失败：{e}"))?,
    )
    .map_err(|e| format!("公钥格式异常：{e}"))?;
    let public_key = PublicKey::decode(&pk_text).map_err(|e| format!("公钥解析失败：{e}"))?;
    let sig_text = String::from_utf8(
        STANDARD
            .decode(signature.trim())
            .map_err(|e| format!("签名解码失败：{e}"))?,
    )
    .map_err(|e| format!("签名格式异常：{e}"))?;
    let sig = Signature::decode(&sig_text).map_err(|e| format!("签名解析失败：{e}"))?;
    public_key
        .verify(&data, &sig, true)
        .map_err(|_| "更新包签名校验未通过，已取消更新".to_string())?;
    // 可信注释形如 timestamp:…\tfile:…\tversion:1.0.4（制表符分隔）
    let signed_version = sig
        .trusted_comment()
        .split('\t')
        .find_map(|kv| kv.strip_prefix("version:"))
        .map(|v| v.trim().trim_start_matches('v'));
    match signed_version {
        Some(v) if v == expected_version.trim_start_matches('v') => Ok(()),
        Some(v) => Err(format!(
            "更新包版本（{v}）与所示版本（{expected_version}）不一致，已取消更新"
        )),
        None => Err("更新包签名缺少版本信息，已取消更新".to_string()),
    }
}

/// 中继收到的更新包验签（前端在呈现「下载完成」前调用）：验不过
/// 直接报错，绝不进入安装。
#[tauri::command]
async fn verify_update_package(
    app: AppHandle,
    path: String,
    signature: String,
    expected_version: String,
) -> Result<(), String> {
    let pubkey = updater_pubkey(&app)?;
    tokio::task::spawn_blocking(move || {
        do_verify_update_package(&pubkey, &path, &signature, &expected_version)
    })
    .await
    .map_err(|e| e.to_string())?
}

/// 待装包路径守门：规范化后必须位于更新暂存目录内（防前端传来的
/// 路径被替换成任意文件执行）。返回规范化后的路径。
fn checked_update_package_path(state: &AppState, path: &str) -> Result<std::path::PathBuf, String> {
    let dir = state
        .node
        .updates_dir()
        .canonicalize()
        .map_err(|e| format!("更新暂存目录不可用：{e}"))?;
    let p = std::path::Path::new(path)
        .canonicalize()
        .map_err(|e| format!("更新包不存在：{e}"))?;
    if !p.starts_with(&dir) {
        return Err("更新包不在暂存目录内，已拒绝".into());
    }
    Ok(p)
}

/// 清理无主的中继更新包（用户中途取消、包随后才到时由前端调用）：
/// 只删更新暂存目录内的文件，其余路径一概不动。
#[tauri::command]
fn discard_update_package(state: State<'_, AppState>, path: String) -> Result<(), String> {
    let p = checked_update_package_path(&state, &path)?;
    std::fs::remove_file(&p).map_err(|e| format!("清理更新包失败：{e}"))
}

// ---------- QA 284：装在受保护目录（Program Files 等）时的更新提权 ----------
// v1.1.10 实报：应用装在 C 盘受保护目录时应用内更新失败，以管理员
// 身份重跑应用才成功。诊断（代码实证）：两条更新路径启动安装器时
// 都不提权——updater 插件 Windows 安装实现用 ShellExecuteW 的
// 「open」动词（非 runas），且启动成功即退出本进程，安装器随后的
// 失败无人知晓；中继路径 install_update_package 用普通
// Command::spawn（CreateProcess 继承本进程令牌）。安装器继承普通
// 用户令牌后写不进受保护的安装目录即失败；管理员重跑应用能成功，
// 正因整条链继承了管理员令牌。故修法：安装前先探安装目录可写性，
// 不可写时改走自取包（直连路径）+ 以 runas 提权启动安装器，用户
// 只需在 UAC 弹窗点一次「是」；UAC 被拒则回明确人话、不退出进程。

/// 更新安装包类型（按扩展名分）：启动方式与参数口径按类型不同。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
#[cfg_attr(not(windows), allow(dead_code))]
enum InstallerKind {
    Nsis,
    Msi,
}

#[cfg_attr(not(windows), allow(dead_code))]
fn installer_kind(path: &std::path::Path) -> Option<InstallerKind> {
    match path.extension().and_then(|s| s.to_str()) {
        Some(e) if e.eq_ignore_ascii_case("exe") => Some(InstallerKind::Nsis),
        Some(e) if e.eq_ignore_ascii_case("msi") => Some(InstallerKind::Msi),
        _ => None,
    }
}

/// 目录可写性探针：真在目录里建个临时文件、写一字节、再删——ACL
/// 推断不可靠（所有权/继承/组权限交织），以实际写入结果为准。
#[cfg_attr(not(windows), allow(dead_code))]
fn dir_writable(dir: &std::path::Path) -> bool {
    let probe = dir.join(format!(".bluelink-write-probe-{}", std::process::id()));
    match std::fs::File::create(&probe) {
        Ok(mut f) => {
            use std::io::Write as _;
            let ok = f.write_all(b"x").is_ok();
            drop(f);
            let _ = std::fs::remove_file(&probe);
            ok
        }
        Err(_) => false,
    }
}

/// 安装目录（本进程 exe 所在目录）是否不可写、更新安装需要提权。
/// 非 Windows 恒 false（AppImage/.app 都在用户可写位置，本轮不动）。
fn install_needs_elevation() -> bool {
    #[cfg(target_os = "windows")]
    {
        match std::env::current_exe()
            .ok()
            .and_then(|p| p.parent().map(|d| d.to_path_buf()))
        {
            Some(dir) => !dir_writable(&dir),
            None => false,
        }
    }
    #[cfg(not(target_os = "windows"))]
    {
        false
    }
}

/// 前端在走插件下载前先问：需要提权就改走自取包 + 提权安装流程。
#[tauri::command]
fn update_needs_elevation() -> bool {
    install_needs_elevation()
}

/// NSIS 更新口径参数（与 updater 插件 Passive 模式一致：/P 被动
/// 进度、/UPDATE 更新模式、/R 装完重启应用；应用原启动参数（若有）
/// 经 /ARGS 续传给新版）。
#[cfg_attr(not(windows), allow(dead_code))]
fn nsis_update_args(extra_args: &[String]) -> Vec<String> {
    let mut args = vec!["/P".to_string(), "/UPDATE".to_string(), "/R".to_string()];
    if !extra_args.is_empty() {
        args.push("/ARGS".to_string());
        args.extend(extra_args.iter().cloned());
    }
    args
}

/// MSI 更新口径参数（与插件一致：/i 安装、/passive 被动进度、
/// /promptrestart 需要重启系统时提示；AUTOLAUNCHAPP 让安装器装完
/// 拉起应用，LAUNCHAPPARGS 续传原启动参数）。
#[cfg_attr(not(windows), allow(dead_code))]
fn msi_update_args(path: &std::path::Path, extra_args: &[String]) -> Vec<String> {
    let mut args = vec![
        "/i".to_string(),
        format!("\"{}\"", path.to_string_lossy()),
        "/passive".to_string(),
        "/promptrestart".to_string(),
        "AUTOLAUNCHAPP=True".to_string(),
    ];
    if !extra_args.is_empty() {
        args.push(format!("LAUNCHAPPARGS=\"{}\"", extra_args.join(" ")));
    }
    args
}

/// 提权启动失败的归类：用户在 UAC 弹窗点「否」时错误码为 1223
/// （ERROR_CANCELLED，其 HRESULT 形态 0x800704C7），要与真失败
/// 分开给提示；其余一律按启动失败处理（原文附在提示后备查）。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
#[cfg_attr(not(windows), allow(dead_code))]
enum LaunchFailure {
    Cancelled,
    Failed,
}

#[cfg_attr(not(windows), allow(dead_code))]
fn classify_launch_failure(code: u32) -> LaunchFailure {
    match code {
        1223 | 0x8007_04C7 => LaunchFailure::Cancelled,
        _ => LaunchFailure::Failed,
    }
}

#[cfg_attr(not(windows), allow(dead_code))]
fn launch_failure_message(failure: LaunchFailure, detail: &str) -> String {
    match failure {
        LaunchFailure::Cancelled => {
            "你取消了管理员授权，更新没有安装。再次点「安装并重启」，并在系统弹窗里点「是」即可继续"
                .to_string()
        }
        LaunchFailure::Failed => format!("启动安装程序失败：{detail}"),
    }
}

/// msiexec 路径（与 updater 插件同款解析：%SYSTEMROOT%\System32）。
#[cfg(target_os = "windows")]
fn msiexec_path() -> std::path::PathBuf {
    match std::env::var_os("SYSTEMROOT") {
        Some(root) => std::path::PathBuf::from(root)
            .join("System32")
            .join("msiexec.exe"),
        None => std::path::PathBuf::from("msiexec.exe"),
    }
}

/// 经 ShellExecuteExW 启动安装器：verb 为 runas（弹 UAC 提权）或
/// open（普通启动）。用 Ex 版是为了在失败时拿到确切错误码、把
/// 「用户取消授权」与真失败分开（见 classify_launch_failure）。
#[cfg(target_os = "windows")]
fn shell_execute_launch(verb: &str, file: &std::path::Path, params: &str) -> Result<(), String> {
    use std::os::windows::ffi::OsStrExt as _;
    use windows::core::PCWSTR;
    use windows::Win32::Foundation::CloseHandle;
    use windows::Win32::UI::Shell::{ShellExecuteExW, SEE_MASK_NOCLOSEPROCESS, SHELLEXECUTEINFOW};
    use windows::Win32::UI::WindowsAndMessaging::SW_SHOW;
    let verb_w: Vec<u16> = verb.encode_utf16().chain([0]).collect();
    let file_w: Vec<u16> = file.as_os_str().encode_wide().chain([0]).collect();
    let params_w: Vec<u16> = params.encode_utf16().chain([0]).collect();
    let mut info: SHELLEXECUTEINFOW = unsafe { std::mem::zeroed() };
    info.cbSize = std::mem::size_of::<SHELLEXECUTEINFOW>() as u32;
    info.fMask = SEE_MASK_NOCLOSEPROCESS;
    info.lpVerb = PCWSTR(verb_w.as_ptr());
    info.lpFile = PCWSTR(file_w.as_ptr());
    info.lpParameters = PCWSTR(params_w.as_ptr());
    info.nShow = SW_SHOW.0;
    match unsafe { ShellExecuteExW(&mut info) } {
        Ok(()) => {
            if !info.hProcess.0.is_null() {
                let _ = unsafe { CloseHandle(info.hProcess) };
            }
            Ok(())
        }
        Err(e) => Err(launch_failure_message(
            classify_launch_failure(e.code().0 as u32),
            &e.to_string(),
        )),
    }
}

/// 安装器启动规格（QA 291）：「哪种包 × 是否提权 → 用什么程序、
/// 带什么参数、走哪个动词」先算成纯数据，launch_update_installer
/// 只照规格执行。QA 284 的 (Nsis, 非提权) 分支曾裸 spawn 漏带
/// /P /UPDATE /R——安装包被当全新安装拉起、要求先卸载旧版再手动
/// 点装（用户实报），而提权与联网插件两路都带参无恙；规格化并以
/// 单测钉死四象限的参数集，防再漏接。
#[derive(Debug, Clone, PartialEq, Eq)]
#[cfg_attr(not(windows), allow(dead_code))]
enum LaunchSpec {
    /// 直接 spawn 目标程序并带参数（NSIS 非提权）。
    Spawn {
        program: std::path::PathBuf,
        args: Vec<String>,
    },
    /// 经 ShellExecuteExW 以动词启动（提权 runas / MSI 的 open）。
    Shell {
        verb: &'static str,
        file: std::path::PathBuf,
        params: String,
    },
}

#[cfg_attr(not(windows), allow(dead_code))]
fn launch_spec(
    path: &std::path::Path,
    kind: InstallerKind,
    elevated: bool,
    extra_args: &[String],
    msiexec: &std::path::Path,
) -> LaunchSpec {
    match (kind, elevated) {
        (InstallerKind::Nsis, false) => LaunchSpec::Spawn {
            program: path.to_path_buf(),
            args: nsis_update_args(extra_args),
        },
        (InstallerKind::Nsis, true) => LaunchSpec::Shell {
            verb: "runas",
            file: path.to_path_buf(),
            params: nsis_update_args(extra_args).join(" "),
        },
        (InstallerKind::Msi, _) => LaunchSpec::Shell {
            verb: if elevated { "runas" } else { "open" },
            file: msiexec.to_path_buf(),
            params: msi_update_args(path, extra_args).join(" "),
        },
    }
}

/// 启动更新安装器的统一入口：规格见 launch_spec——提权经 runas
/// （NSIS 直接提权安装包、MSI 提权 msiexec）；不提权时 NSIS 普通
/// spawn（带更新口径参数）、MSI 走 open 动词（与插件等价）。非
/// Windows 不支持（中继安装本就仅 Windows）。
#[cfg_attr(not(windows), allow(dead_code))]
fn launch_update_installer(path: &std::path::Path, elevated: bool) -> Result<(), String> {
    let kind = installer_kind(path).ok_or_else(|| "更新包类型不受支持，已拒绝".to_string())?;
    #[cfg(target_os = "windows")]
    {
        let extra: Vec<String> = std::env::args().skip(1).collect();
        match launch_spec(path, kind, elevated, &extra, &msiexec_path()) {
            LaunchSpec::Spawn { program, args } => std::process::Command::new(&program)
                .args(&args)
                .spawn()
                .map(|_| ())
                .map_err(|e| format!("启动安装包失败：{e}")),
            LaunchSpec::Shell { verb, file, params } => shell_execute_launch(verb, &file, &params),
        }
    }
    #[cfg(not(target_os = "windows"))]
    {
        let _ = (path, elevated, kind);
        Err("本平台暂不支持中继更新的安装".into())
    }
}

/// 直连更新端点：以应用配置（tauri.conf.json 的 plugins.updater
/// .endpoints）为单一来源，读不到时回退到与中继取包相同的官方地址。
fn updater_endpoint(app: &AppHandle) -> String {
    let cfg = serde_json::to_value(app.config()).unwrap_or_default();
    cfg.pointer("/plugins/updater/endpoints/0")
        .and_then(|v| v.as_str())
        .map(|s| s.to_string())
        .unwrap_or_else(|| {
            "https://github.com/123zpc/BlueLink-Refactor/releases/latest/download/latest.json"
                .to_string()
        })
}

/// 直连自取包的平台键：Windows 按本二进制的打包类型选同类安装包
/// （MSI 装的用 MSI 更新、NSIS 装的用 NSIS 更新，与 updater 插件
/// 按 bundle_type 查找 latest.json 的口径一致）；未知类型回退到
/// 无后缀键（现行 latest.json 里即 MSI 包，类型由扩展名另行判定）。
#[cfg_attr(not(windows), allow(dead_code))]
fn direct_platform_key_for(bundle: Option<&str>) -> &'static str {
    match bundle {
        Some("msi") => "windows-x86_64-msi",
        Some("nsis") => "windows-x86_64-nsis",
        _ => "windows-x86_64",
    }
}

fn direct_platform_key() -> String {
    #[cfg(target_os = "windows")]
    {
        use tauri::utils::config::BundleType;
        let name = match tauri::utils::platform::bundle_type() {
            Some(BundleType::Msi) => Some("msi"),
            Some(BundleType::Nsis) => Some("nsis"),
            _ => None,
        };
        direct_platform_key_for(name).to_string()
    }
    #[cfg(not(target_os = "windows"))]
    {
        relay_update_platform().to_string()
    }
}

/// 从 latest.json 按平台键解析直连更新信息（与中继取包同口径校验：
/// 版本/地址/签名齐全、下载地址只认官方仓库域名，终局还有验签）。
/// 返回（版本号、下载地址、签名）。
fn parse_direct_update(
    v: &serde_json::Value,
    platform: &str,
) -> Result<(String, String, String), String> {
    let version = v
        .get("version")
        .and_then(|x| x.as_str())
        .unwrap_or_default()
        .to_string();
    if version.is_empty() {
        return Err("更新信息缺少版本号".into());
    }
    let entry = v
        .get("platforms")
        .and_then(|p| p.get(platform))
        .ok_or_else(|| format!("更新信息里没有本平台（{platform}）的安装包"))?;
    let url = entry
        .get("url")
        .and_then(|x| x.as_str())
        .unwrap_or_default()
        .to_string();
    let signature = entry
        .get("signature")
        .and_then(|x| x.as_str())
        .unwrap_or_default()
        .to_string();
    if url.is_empty() || signature.is_empty() {
        return Err("更新信息不完整（缺下载地址或签名）".into());
    }
    if !url.starts_with("https://github.com/") {
        return Err("更新信息里的下载地址不是官方地址，已拒绝".into());
    }
    Ok((version, url, signature))
}

/// 直连自取更新包的受理结果：本地路径 + 本次取包所据的版本与签名
/// （同一次 latest.json 快照，前端据此核对所示版本、并以这份签名
/// 验包，与中继取包同一纪律）。
#[derive(serde::Serialize)]
struct DirectUpdateOutcome {
    path: String,
    version: String,
    signature: String,
}

/// 直连自取更新包（QA 284）：安装目录不可写时 updater 插件的安装
/// 环节无法提权，改由应用自己把安装包下到更新暂存目录，后续验签
/// （verify_update_package）与安装（install_update_package，不可写
/// 时提权启动）与中继路径完全共用。下载进度经 direct_update_progress
/// 事件回前端（received/total 字节）；大小上限 200 MB 与中继同口径，
/// 落盘先写临时名再改名，防半写文件被当完整包。
#[tauri::command]
async fn direct_update_fetch(
    app: AppHandle,
    state: State<'_, AppState>,
) -> Result<DirectUpdateOutcome, String> {
    const MAX_PKG_BYTES: u64 = 200 * 1024 * 1024;
    let client = bluelink_services::Node::update_http_client();
    let resp = client
        .get(updater_endpoint(&app))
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
    let (version, url, signature) = parse_direct_update(&v, &direct_platform_key())?;
    let fname = url
        .rsplit('/')
        .next()
        .filter(|s| !s.is_empty())
        .unwrap_or("update-package.bin")
        .to_string();
    let dir = state.node.updates_dir();
    std::fs::create_dir_all(&dir).map_err(|e| format!("更新暂存目录不可用：{e}"))?;
    let tmp = dir.join(format!(".direct-{}.part", std::process::id()));
    let target = dir.join(&fname);
    let mut resp = client
        .get(&url)
        .send()
        .await
        .map_err(|e| format!("下载更新包失败：{e}"))?;
    if !resp.status().is_success() {
        return Err(format!("下载更新包失败：服务器返回 {}", resp.status()));
    }
    let total = resp.content_length().unwrap_or(0);
    if total > MAX_PKG_BYTES {
        return Err("更新包大小异常（超过 200 MB），已拒绝下载".into());
    }
    let mut got: u64 = 0;
    {
        use std::io::Write as _;
        let mut file = std::fs::File::create(&tmp).map_err(|e| format!("更新包保存失败：{e}"))?;
        while let Some(chunk) = resp
            .chunk()
            .await
            .map_err(|e| format!("下载更新包中断：{e}"))?
        {
            got += chunk.len() as u64;
            if got > MAX_PKG_BYTES {
                drop(file);
                let _ = std::fs::remove_file(&tmp);
                return Err("更新包大小异常（超过 200 MB），已拒绝下载".into());
            }
            file.write_all(&chunk)
                .map_err(|e| format!("更新包保存失败：{e}"))?;
            let _ = app.emit(
                "direct_update_progress",
                serde_json::json!({ "received": got, "total": total }),
            );
        }
    }
    std::fs::rename(&tmp, &target).map_err(|e| format!("更新包保存失败：{e}"))?;
    Ok(DirectUpdateOutcome {
        path: target.to_string_lossy().into_owned(),
        version,
        signature,
    })
}

/// 直连自动更新安装前预清理（v1.4.3）：在 `tauri-plugin-updater` 拉起安装器并
/// 调用 `std::process::exit(0)` 前先销毁所有查看器子窗，缩短 WebView2 卸载时间，
/// 降低 Windows 安装器覆盖 `bluelink-app.exe` 时撞上文件锁的概率。
#[tauri::command]
async fn prepare_for_update_exit(app: AppHandle) {
    close_viewer_windows(&app);
    tokio::time::sleep(std::time::Duration::from_millis(80)).await;
}

/// 中继更新包安装（仅 Windows）：先过路径守门、再对当前文件字节
/// 重验一次签（防验签后文件被替换），然后拉起安装包并退出本进程
/// 让安装器覆盖（与手动双击覆盖安装同一条路）。其余平台暂不支持。
/// QA 284：安装目录不可写时改提权启动（runas），用户点一次 UAC
/// 即可；启动失败（含取消授权）直接报错、不退出进程。
#[tauri::command]
fn install_update_package(
    app: AppHandle,
    state: State<'_, AppState>,
    path: String,
    signature: String,
    expected_version: String,
) -> Result<(), String> {
    #[cfg(target_os = "windows")]
    {
        let p = checked_update_package_path(&state, &path)?;
        if p.extension().and_then(|s| s.to_str()) != Some("exe") {
            return Err("更新包不是 .exe 安装包，已拒绝".into());
        }
        let pubkey = updater_pubkey(&app)?;
        do_verify_update_package(&pubkey, &p.to_string_lossy(), &signature, &expected_version)?;
        close_viewer_windows(&app);
        // QA 284：安装目录不可写（Program Files 等）时提权启动，
        // 否则维持普通启动；启动失败直接报错、不走到下面的退出。
        launch_update_installer(&p, install_needs_elevation())?;
        // v1.4.3：标记退出并立即释放进程（与 tauri-plugin-updater 口径一致），
        // 避免原先 sleep(600ms) + app.exit(0) 慢退导致 NSIS 覆盖 bluelink-app.exe 时撞锁。
        APP_QUITTING.store(true, std::sync::atomic::Ordering::SeqCst);
        if let Some(main) = app.get_webview_window("main") {
            let _ = main.hide();
        }
        std::thread::spawn(|| {
            std::thread::sleep(std::time::Duration::from_millis(80));
            std::process::exit(0);
        });
        Ok(())
    }
    #[cfg(not(target_os = "windows"))]
    {
        let _ = (app, state, path, signature, expected_version);
        Err("本平台暂不支持中继更新的安装".into())
    }
}

/// v1.4.9：缓存主窗口原生 HWND（启动时登记一次），供前台判定与恢复兜底零阻塞读取，
/// 避免每次判定都通过 `window_getter!` 阻塞主 UI 线程通道。
#[cfg(windows)]
static MAIN_WINDOW_HWND: std::sync::atomic::AtomicUsize = std::sync::atomic::AtomicUsize::new(0);

#[cfg(windows)]
fn main_window_hwnd(win: &tauri::WebviewWindow) -> Option<windows::Win32::Foundation::HWND> {
    use std::sync::atomic::Ordering;
    let mut raw = MAIN_WINDOW_HWND.load(Ordering::Acquire);
    if raw == 0 {
        raw = win.hwnd().ok()?.0 as usize;
        if raw != 0 {
            MAIN_WINDOW_HWND.store(raw, Ordering::Release);
        }
    }
    (raw != 0).then_some(windows::Win32::Foundation::HWND(
        raw as *mut core::ffi::c_void,
    ))
}

/// v1.4.9：判定主窗口当前是否仍处于系统前台活跃态。
/// 关闭 `tauri` 的 `unstable` 回到标准 `WindowContent` 单 WebView 模式后，焦点在 WebView2
/// 子窗时 `tao::Window::is_focused()` 返回 `false`；Windows 下以缓存 HWND + Win32
/// `IsWindowVisible` / `IsIconic` / `GetForegroundWindow` / `GetAncestor(GA_ROOT)` 为权威判据。
#[cfg(windows)]
fn is_window_foreground(
    win: &tauri::WebviewWindow,
    _focused_flag: &std::sync::atomic::AtomicBool,
) -> bool {
    use windows::Win32::UI::WindowsAndMessaging::{
        GetAncestor, GetForegroundWindow, IsIconic, IsWindowVisible, GA_ROOT,
    };
    let Some(target) = main_window_hwnd(win) else {
        return true;
    };
    unsafe {
        if !IsWindowVisible(target).as_bool() || IsIconic(target).as_bool() {
            return false;
        }
        let fg = GetForegroundWindow();
        !fg.0.is_null() && (fg == target || GetAncestor(fg, GA_ROOT) == target)
    }
}

#[cfg(not(windows))]
fn is_window_foreground(
    win: &tauri::WebviewWindow,
    focused_flag: &std::sync::atomic::AtomicBool,
) -> bool {
    !win.is_minimized().unwrap_or(false)
        && win.is_visible().unwrap_or(false)
        && focused_flag.load(std::sync::atomic::Ordering::SeqCst)
}

/// 判定主窗口当前是否处于「可见且聚焦（正在被用户查看）」，供系统通知与任务栏闪烁抑制使用。
#[cfg(windows)]
fn is_main_window_visible_and_focused(win: &tauri::WebviewWindow) -> bool {
    use windows::Win32::UI::WindowsAndMessaging::{
        GetAncestor, GetForegroundWindow, IsIconic, IsWindowVisible, GA_ROOT,
    };
    let Some(target) = main_window_hwnd(win) else {
        return win.is_visible().unwrap_or(false) && win.is_focused().unwrap_or(false);
    };
    unsafe {
        if !IsWindowVisible(target).as_bool() || IsIconic(target).as_bool() {
            return false;
        }
        let fg = GetForegroundWindow();
        !fg.0.is_null() && (fg == target || GetAncestor(fg, GA_ROOT) == target)
    }
}

#[cfg(not(windows))]
fn is_main_window_visible_and_focused(win: &tauri::WebviewWindow) -> bool {
    win.is_visible().unwrap_or(false) && win.is_focused().unwrap_or(false)
}

/// v1.4.9：将操作系统键盘焦点温和同步入 WebView 渲染控件（零 `SetFocus` 父窗反弹、零 `WM_KILLFOCUS` 闪烁）。
/// 关闭 `tauri` 的 `unstable` 后，主窗口回到标准 `WindowContent` 模式，由 `wry::parent_subclass_proc`
/// 在顶层 `WM_SETFOCUS` 原生同步调用 `MoveFocus(PROGRAMMATIC)`；此处仅作托盘恢复或偶发漏焦时的
/// 单次无破坏幂等补推（WebView2 已有焦点时为空操作，绝不触发失焦闪烁）。
fn kick_webview_focus(win: &tauri::WebviewWindow) {
    #[cfg(windows)]
    {
        use windows::Win32::UI::WindowsAndMessaging::{
            GetAncestor, GetForegroundWindow, IsIconic, IsWindowVisible, GA_ROOT,
        };
        let Some(top) = main_window_hwnd(win) else {
            return;
        };
        let raw_addr = top.0 as usize;
        let win_c = win.clone();
        let _ = win.run_on_main_thread(move || {
            let hwnd = windows::Win32::Foundation::HWND(raw_addr as *mut core::ffi::c_void);
            let active = unsafe {
                if !IsWindowVisible(hwnd).as_bool() || IsIconic(hwnd).as_bool() {
                    false
                } else {
                    let fg = GetForegroundWindow();
                    !fg.0.is_null() && (fg == hwnd || GetAncestor(fg, GA_ROOT) == hwnd)
                }
            };
            if !active {
                return;
            }
            let wv: &tauri::Webview<tauri::Wry> = win_c.as_ref();
            let _ = wv.set_focus();
        });
    }
    #[cfg(not(windows))]
    {
        if win.is_minimized().unwrap_or(false) || !win.is_visible().unwrap_or(false) {
            return;
        }
        let _ = win.set_focus();
        let wv: &tauri::Webview<tauri::Wry> = win.as_ref();
        let _ = wv.set_focus();
    }
}

/// v1.4.7 / v1.4.9：前端在极少数焦点真丢失场景补救后触发一次温和的原生 WebView 焦点同步。
#[tauri::command]
async fn focus_main_webview(app: AppHandle) {
    if let Some(win) = app.get_webview_window("main") {
        kick_webview_focus(&win);
    }
}

/// 原生窗口标题栏主题跟随应用主题（v2.5.2）：Windows 用原生标题栏，
/// 应用切深色时标题栏默认仍是白色，需经此命令同步（Tauri 2.12+ 已稳定，无需 unstable 特性）。
/// "dark" → 深色、"light" → 浅色、"system" 或其他值 → None（跟随系统）。失败静默。
#[tauri::command]
fn set_window_theme(window: tauri::Window, theme: String) {
    let t = match theme.as_str() {
        "dark" => Some(tauri::Theme::Dark),
        "light" => Some(tauri::Theme::Light),
        _ => None,
    };
    let _ = window.set_theme(t);
}

/// 把主窗口带回前台的标准动作（v1.0.7 抽共用）：show（托盘隐藏
/// 恢复）+ unminimize（最小化还原）+ 窗口聚焦 + WebView 控件聚焦。
/// 旧托盘两处漏了 unminimize——窗口是最小化状态时点托盘只 show+
/// set_focus，最小化纹丝不动，用户实报「点托盘没反应」。
/// WebView 级聚焦走 WebView2 控制器的焦点移动：只给顶层窗口
/// set_focus，键盘焦点未必回到页面控件——「最小化恢复后蓝边在、
/// 打不了字」两轮只打窗口层都没根治，缺的就是这一层。
pub(crate) fn show_main_window(app: &AppHandle) {
    use tauri::Manager as _;
    // QA 288：经托盘/通知唤回即视为已处理，停掉任务栏与托盘闪烁
    // （获焦事件也会清，这里是窗口本已聚焦时无获焦事件的兜底）。
    clear_attention(app);
    if let Some(w) = app.get_webview_window("main") {
        let _ = w.show();
        let _ = w.unminimize();
        let _ = w.set_focus();
        let wv: &tauri::Webview<tauri::Wry> = w.as_ref();
        let _ = wv.set_focus();
    }
}

/// 优雅退出（QA 263）：托盘「退出」与无托盘时关窗口都走这里——先走
/// Node::disconnect 把 Goodbye 告别帧发给对端再退出进程。旧版直接
/// app.exit(0)，对端只见链路戛然而止、按意外中断进入自动重连，可
/// 退出的一方明明是手动关的软件（用户实报）。disconnect 内部对
/// Goodbye 发送已有 300ms best-effort 超时；这里再套 2 秒总超时，
/// 断开流程万一卡住也不许拖住退出本身。
fn graceful_quit(app: &AppHandle) {
    // 防重入：连点关闭/托盘退出重复触发时只跑一遍退出流程（评审整改）
    if APP_QUITTING.swap(true, std::sync::atomic::Ordering::SeqCst) {
        return;
    }
    // v1.4.2：立即销毁所有查看器弹出窗口并藏起主窗口，界面即时响应，绝不留孤儿窗口或堵住退出。
    close_viewer_windows(app);
    if let Some(main) = app.get_webview_window("main") {
        let _ = main.hide();
    }
    let handle = app.clone();
    let node = app.state::<AppState>().node.clone();
    bluelink_services::log_line("app", "用户退出应用：先通知对端断开，再退出进程");
    tauri::async_runtime::spawn(async move {
        let _ = tokio::time::timeout(std::time::Duration::from_secs(2), node.disconnect()).await;
        // 再次清理可能在 disconnect 间隙残余的窗口后触发退出
        close_viewer_windows(&handle);
        if let Some(main) = handle.get_webview_window("main") {
            let _ = main.destroy();
        }
        // 兜底看门狗：若 WebView2/系统消息泵异常卡住导致 handle.exit(0) 未在 3 秒内结束进程，
        // 强制退出，保证应用绝不陷入“无法关闭”的僵尸态。
        std::thread::spawn(|| {
            std::thread::sleep(std::time::Duration::from_secs(3));
            std::process::exit(0);
        });
        handle.exit(0);
    });
}

/// 通知被点击后的统一处理（v2.5.2）：把主窗口带回前台（托盘隐藏先恢复
/// 显示、最小化先还原），并通知前端打开对应会话。Windows 由 WinRT 激活
/// 回调调用（win_notify 模块）；其他平台暂无点击来源（官方通知插件在
/// 桌面端没有点击回调）。
#[cfg_attr(not(windows), allow(dead_code))]
pub(crate) fn on_notification_activated(app: &AppHandle, conversation_id: &str) {
    show_main_window(app);
    let _ = app.emit(
        "notification_activated",
        serde_json::json!({ "conversation_id": conversation_id }),
    );
}

/// 通知正文摘要（v1.0.1）：与前端统一摘要 msgSummary（ui/app.js）同口径、
/// 同文案——按消息类型生成人话，内部载荷绝不上屏。此前这里只特判了
/// 文件类型，图片组直接摘 body 前 60 字，把清单 JSON 推给了系统通知
/// （用户真机实报）；文本节选同样对齐 msgSummary：空白折叠 + 60 字截断。
fn notify_body(m: &Message) -> String {
    use bluelink_domain::MessageKind;
    match m.kind {
        MessageKind::ImageGroup => {
            let n = bluelink_domain::parse_group_manifest(&m.body).len();
            if n > 0 {
                format!("图片组 · 共 {n} 张")
            } else {
                "图片组".to_string()
            }
        }
        MessageKind::File => {
            let lower = m.body.to_ascii_lowercase();
            if [".png", ".jpg", ".jpeg", ".gif", ".webp", ".bmp"]
                .iter()
                .any(|e| lower.ends_with(e))
            {
                format!("图片 · {}", m.body)
            } else {
                format!("文件 · {}", m.body)
            }
        }
        _ => {
            let t = m.body.split_whitespace().collect::<Vec<_>>().join(" ");
            if t.chars().count() > 60 {
                format!("{}…", t.chars().take(60).collect::<String>())
            } else {
                t
            }
        }
    }
}

/// 系统通知（v2.5.1）：收到对方新聊天消息时，仅当开关开且窗口不在前台
/// （隐藏到托盘/最小化/失焦）才弹。窗口可见且有焦点 = 用户正看着应用，不弹。
/// 只针对聊天新消息；连接/AI 等其他事件不弹。
/// 发送通道（v2.5.2）：Windows 走原生 WinRT toast 并带点击激活回调（点通知
/// 回窗并打开会话，见 win_notify）；其他平台仍走 tauri-plugin-notification
/// （桌面端无点击回调，那些平台点通知回窗未实现，如实记录，见 QA）。
fn maybe_notify_new_message(app: &AppHandle, node: &Arc<Node>, m: &Message) {
    use bluelink_domain::{MessageKind, Sender};
    if m.sender != Sender::Peer || m.kind == MessageKind::System {
        return;
    }
    let on = node
        .storage
        .get_setting("sys_notify")
        .map(|v| v.as_deref() != Some("0"))
        .unwrap_or(true);
    if !on {
        return;
    }
    if let Some(w) = app.get_webview_window("main") {
        if is_main_window_visible_and_focused(&w) {
            return; // 正看着应用，不自扰
        }
    }
    let title = node
        .storage
        .list_conversations()
        .ok()
        .and_then(|cs| {
            cs.into_iter()
                .find(|c| c.id == m.conversation_id)
                .map(|c| c.title)
        })
        .filter(|t| !t.trim().is_empty())
        .unwrap_or_else(|| "对方".to_string());
    let body = notify_body(m);
    #[cfg(windows)]
    win_notify::send(&title, &body, &m.conversation_id);
    #[cfg(not(windows))]
    {
        use tauri_plugin_notification::NotificationExt as _;
        let _ = app.notification().builder().title(title).body(body).show();
    }
}

/// QA 288 判定（纯函数，单测钉死）：对端真人消息（非系统）且窗口
/// 不在「可见且聚焦」时才请求注意。与系统通知的把关口径一致：
/// 可见且聚焦 = 用户正看着应用（正看该会话必属此态），不打扰；
/// 隐藏到托盘、最小化（失焦）、被其他窗口压住（失焦）都不在场。
fn should_request_attention(
    is_peer: bool,
    is_system_kind: bool,
    visible: bool,
    focused: bool,
) -> bool {
    is_peer && !is_system_kind && !(visible && focused)
}

/// QA 288：收到对端新消息时闪任务栏按钮 + 托盘图标（聊天软件的
/// 标准提醒；与系统通知并行，不受 sys_notify 开关管辖——那是
/// 通知弹窗的开关）。连发多条只维持同一次请求：标记已置位时
/// 不再重复调用，避免闪烁被反复重置。
fn maybe_request_attention(app: &AppHandle, m: &Message) {
    use bluelink_domain::{MessageKind, Sender};
    let (visible, focused) = app
        .get_webview_window("main")
        .map(|w| {
            if is_main_window_visible_and_focused(&w) {
                (true, true)
            } else {
                (w.is_visible().unwrap_or(false), false)
            }
        })
        .unwrap_or((false, false));
    if !should_request_attention(
        m.sender == Sender::Peer,
        m.kind == MessageKind::System,
        visible,
        focused,
    ) {
        return;
    }
    if ATTENTION_ACTIVE.swap(true, std::sync::atomic::Ordering::SeqCst) {
        return; // 已在请求中，不叠加
    }
    // 请求与清除都派发到主线程串行执行、且执行时复查标记——避免
    // 「刚置真、获焦清除先落地、Critical 随后才到」的竞态把已回
    // 前台的窗口又闪起来（Flash 评审 F2）。
    let app2 = app.clone();
    let _ = app.run_on_main_thread(move || {
        if ATTENTION_ACTIVE.load(std::sync::atomic::Ordering::SeqCst) {
            if let Some(w) = app2.get_webview_window("main") {
                let _ = w.request_user_attention(Some(tauri::UserAttentionType::Critical));
            }
        }
    });
}

/// QA 288：用户回到前台（窗口获焦、托盘/通知唤回）时停闪。任务栏
/// 闪烁经 request_user_attention(None) 清除；托盘图标由闪烁线程
/// 在下一拍感知标记清除后恢复原图。
pub(crate) fn clear_attention(app: &AppHandle) {
    if !ATTENTION_ACTIVE.swap(false, std::sync::atomic::Ordering::SeqCst) {
        return;
    }
    // 与请求同一主线程队列串行（见 maybe_request_attention 注）：
    // 执行时标记仍为假才发清除；期间又有新消息置真则跳过。
    let app2 = app.clone();
    let _ = app.run_on_main_thread(move || {
        if !ATTENTION_ACTIVE.load(std::sync::atomic::Ordering::SeqCst) {
            if let Some(w) = app2.get_webview_window("main") {
                let _ = w.request_user_attention(None);
            }
        }
    });
}

/// QA 288：把托盘图标切到全透明（blank=true）或恢复原图。实际
/// 切换经 run_on_main_thread 回主线程执行——托盘句柄有线程亲和，
/// 在主线程动最稳妥。set_icon 只换图标句柄、不增删托盘项，闪烁
/// 期间槽位保留、邻位图标纹丝不动（QA 299 验收口径）。
///
/// 历史：空白帧曾渲染成黑竖条（QA 297），根源是 tray-icon 0.25.1
/// 的 RGBA→HICON 转换把 AND 掩码写成逐像素一字节、而 CreateIcon
/// 要 1bpp 打包位图。QA 297 曾改走 set_visible 隐藏图标绕开转换，
/// 但空白期槽位不保留、邻位图标每拍补位退位、顺序一直跳动到
/// 无法点击（2026-12-11 真机实报），该方案已否决。QA 299 改修
/// 掩码本体：tray-icon 以 vendored 副本打补丁（见
/// third-party/tray-icon/README.bluelink.md），全透明帧经 set_icon
/// 真正空白，恢复原图↔全透明图切换。
fn set_tray_icon_blank(app: &AppHandle, blank: bool) {
    let (Some(id), Some((rgba, w, h))) = (ATTENTION_TRAY_ID.get(), ATTENTION_TRAY_ICON.get())
    else {
        return;
    };
    let id = id.clone();
    let bytes: Vec<u8> = if blank {
        vec![0u8; rgba.len()]
    } else {
        rgba.clone()
    };
    let (w, h) = (*w, *h);
    let app2 = app.clone();
    let _ = app.run_on_main_thread(move || {
        if let Some(tray) = app2.tray_by_id(&id) {
            let img = tauri::image::Image::new_owned(bytes, w, h);
            let _ = tray.set_icon(Some(img));
        }
    });
}

/// QA 288 托盘图标闪烁线程（QQ 式）：待注意期间每 550ms 在原图
/// 与全透明图间交替；标记清除后下一拍恢复原图并停摆。托盘没建
/// 成（id 未登记）时不启动。
fn start_tray_blink(app: AppHandle) {
    // 只起一条线程（Flash 评审 F4）；id 或原图快照缺失则无从闪烁、
    // 不起空转线程（F3）。线程随应用终生、低频唤醒，是有意取舍。
    static BLINK_STARTED: std::sync::atomic::AtomicBool = std::sync::atomic::AtomicBool::new(false);
    if BLINK_STARTED.swap(true, std::sync::atomic::Ordering::SeqCst) {
        return;
    }
    if ATTENTION_TRAY_ID.get().is_none() || ATTENTION_TRAY_ICON.get().is_none() {
        return;
    }
    let _ = std::thread::Builder::new()
        .name("tray-blink".to_string())
        .spawn(move || {
            let mut showing_blank = false;
            loop {
                std::thread::sleep(std::time::Duration::from_millis(550));
                if ATTENTION_ACTIVE.load(std::sync::atomic::Ordering::SeqCst) {
                    showing_blank = !showing_blank;
                    set_tray_icon_blank(&app, showing_blank);
                } else if showing_blank {
                    showing_blank = false;
                    set_tray_icon_blank(&app, false);
                }
            }
        });
}

/// 把节点事件转发给前端（事件名与详细设计第三章一致）。
fn forward_events(app: AppHandle, node: Arc<Node>) {
    let mut rx = node.subscribe();
    tauri::async_runtime::spawn(async move {
        loop {
            match rx.recv().await {
                Ok(Event::ConnectionChanged {
                    connected,
                    peer_name,
                    peer_device_id,
                    conversation_id,
                }) => {
                    let _ = app.emit(
                        "connection_state",
                        serde_json::json!({"connected": connected, "peer_name": peer_name, "peer_device_id": peer_device_id, "conversation_id": conversation_id}),
                    );
                }
                Ok(Event::MessageNew(m)) => {
                    maybe_notify_new_message(&app, &node, &m);
                    maybe_request_attention(&app, &m);
                    let _ = app.emit("message_new", m);
                }
                Ok(Event::MessageUpdated(m)) => {
                    let _ = app.emit("message_updated", m);
                }
                Ok(Event::MessageStatus { id, status }) => {
                    let _ = app.emit(
                        "message_status",
                        serde_json::json!({"id": id, "status": status}),
                    );
                }
                Ok(Event::TransferProgress {
                    transfer_id,
                    msg_id,
                    received,
                    total,
                }) => {
                    let _ = app.emit("transfer_progress", serde_json::json!({"transfer_id": transfer_id, "msg_id": msg_id, "received": received, "total": total}));
                }
                Ok(Event::TransferState {
                    transfer_id,
                    state,
                    msg_id,
                }) => {
                    let _ = app.emit(
                        "transfer_state",
                        serde_json::json!({"transfer_id": transfer_id, "state": state, "msg_id": msg_id}),
                    );
                }
                Ok(Event::UpdatePackageReady {
                    transfer_id,
                    path,
                    name,
                    size,
                }) => {
                    let _ = app.emit(
                        "update_package_ready",
                        serde_json::json!({"transfer_id": transfer_id, "path": path, "name": name, "size": size}),
                    );
                }
                Ok(Event::AiChunk {
                    conversation_id,
                    delta,
                }) => {
                    let _ = app.emit(
                        "ai_chunk",
                        serde_json::json!({"conversation_id": conversation_id, "delta": delta}),
                    );
                }
                Ok(Event::AiDone {
                    conversation_id,
                    message,
                }) => {
                    let _ = app.emit(
                        "ai_done",
                        serde_json::json!({"conversation_id": conversation_id, "message": message}),
                    );
                }
                Ok(Event::AiError {
                    conversation_id,
                    error,
                }) => {
                    let _ = app.emit(
                        "ai_error",
                        serde_json::json!({"conversation_id": conversation_id, "error": error}),
                    );
                }
                Ok(Event::AiThinkingNote) => {
                    let _ = app.emit("ai_thinking_note", serde_json::json!({}));
                }
                Ok(Event::PeerTyping(t)) => {
                    let _ = app.emit("peer_typing", t);
                }
                Ok(Event::ClipboardState {
                    local,
                    peer,
                    connected,
                }) => {
                    let _ = app.emit(
                        "clipboard_state",
                        serde_json::json!({"local": local, "peer": peer, "connected": connected}),
                    );
                }
                Ok(Event::ClipboardSynced { kind }) => {
                    let _ = app.emit("clipboard_synced", serde_json::json!({"kind": kind}));
                }
                Ok(Event::ReconnectState {
                    peer_name,
                    attempt,
                    state,
                }) => {
                    let _ = app.emit(
                        "reconnect_state",
                        serde_json::json!({"peer_name": peer_name, "attempt": attempt, "state": state}),
                    );
                }
                Err(tokio::sync::broadcast::error::RecvError::Lagged(_)) => continue,
                Err(_) => break,
            }
        }
    });
}

/// ㉗ 按主显示器工作区把窗口居中并钳制在工作区内（见 setup 调用点）。
/// 窗口物理尺寸不读 outer_size——setup 时机上窗口可能还没完成首帧
/// 尺寸协商（Linux 实测读到 0×0，居中会算成左上角落屏幕正中）；用
/// 配置里的逻辑尺寸 × 显示器缩放比换算，与实际尺寸恒等（窗口尺寸
/// 固定、最小尺寸同值）。
fn center_window_clamped(win: &tauri::WebviewWindow, logical_w: f64, logical_h: f64) {
    let Ok(Some(monitor)) = win.primary_monitor() else {
        return;
    };
    let wa = monitor.work_area();
    let scale = monitor.scale_factor();
    let pw = (logical_w * scale) as i32;
    let ph = (logical_h * scale) as i32;
    let x = wa.position.x + ((wa.size.width as i32 - pw) / 2).max(0);
    let y = wa.position.y + ((wa.size.height as i32 - ph) / 2).max(0);
    let _ = win.set_position(tauri::PhysicalPosition::new(x, y));
}

/// ㉘ 前端主界面就绪（init 走完）后调用：窗口在 setup 里已随外壳显示，
/// 这里只做聚焦确认（幂等）。托盘恢复走托盘自己的 show，不经这里、
/// 更不会重新居中。
#[tauri::command]
fn ui_ready(app: AppHandle) -> Result<(), String> {
    // QA 303：先置就绪标志，8 秒兜底见此标志即不再亮窗。
    UI_READY.store(true, std::sync::atomic::Ordering::SeqCst);
    if let Some(win) = app.get_webview_window("main") {
        // QA 303 同类守卫：用户已在前端就绪前主动关到托盘时，就绪
        // 回调不许把窗口复活（与 8 秒兜底同一病根）；只在窗口本就
        // 可见、或从未被用户藏过时才 show + 聚焦确认。
        let user_hidden = WINDOW_WAS_HIDDEN.load(std::sync::atomic::Ordering::SeqCst);
        if !user_hidden {
            if !win.is_visible().unwrap_or(false) {
                win.show().map_err(|e| e.to_string())?;
            }
            let _ = win.set_focus();
        }
    }
    Ok(())
}

fn main() {
    // 传输层诊断日志（连接分步日志等）接上运行日志通道
    bluelink_transport::set_log_sink(bluelink_services::log_line);
    bluelink_transport::set_step_sink(bluelink_services::log::log_verbose);
    tauri::Builder::default()
        // 单实例必须最先注册：第二次启动直接退出，只把已有窗口唤到前台，
        // 避免双开进程抢占经典蓝牙服务端端口（WSA 10048 的主要来源之一）。
        .plugin(tauri_plugin_single_instance::init(|app, _args, _cwd| {
            show_main_window(app);
        }))
        .plugin(tauri_plugin_dialog::init())
        .plugin(tauri_plugin_notification::init())
        .plugin(tauri_plugin_updater::Builder::new().build())
        // 全局快捷键（剪贴板手动同步）：注册/注销由 refresh_clipboard_hotkey
        // 按设置管理（仅同步开 + 手动方式时注册）；按下时走与设置页按钮
        // 同一条服务层路径，结果经事件回前端给人话提示。
        .plugin(
            tauri_plugin_global_shortcut::Builder::new()
                .with_handler(|app, _shortcut, event| {
                    if event.state() == tauri_plugin_global_shortcut::ShortcutState::Pressed {
                        let app = app.clone();
                        tauri::async_runtime::spawn(async move {
                            if let Some(state) = app.try_state::<AppState>() {
                                let view =
                                    manual_sync_view(state.node.sync_clipboard_now().await);
                                let _ = app.emit("clipboard_manual_result", view);
                            }
                        });
                    }
                })
                .build(),
        )
        .setup(|app| {
            // ㉗ 启动居中（只在进程启动这一次）：按主屏工作区实测现算，
            // 禁止写死坐标；工作区比窗口小时钳回左上角，保标题栏可见、
            // 绝不落负坐标。托盘恢复不走这里（保持原位）。
            // ㉘ 居中后立刻显示：窗口底色已在配置里设成应用底色，页面一
            // 解析先画启动外壳（品牌+加载指示），主界面就绪后由前端撤下
            // 外壳——全程没有纯白屏，外壳也不设最短停留。
            if let Some(win) = app.get_webview_window("main") {
                let (lw, lh) = app
                    .config()
                    .app
                    .windows
                    .first()
                    .map(|w| (w.width, w.height))
                    .unwrap_or((900.0, 600.0));
                center_window_clamped(&win, lw, lh);
                let _ = win.show();
                #[cfg(windows)]
                if let Ok(h) = win.hwnd() {
                    MAIN_WINDOW_HWND.store(h.0 as usize, std::sync::atomic::Ordering::Release);
                }
                // v1.0.3 / v1.4.9：最小化/托盘恢复兜底——关闭 tauri unstable 回到标准
                // WindowContent 后，wry 的 parent_subclass_proc 已在顶层 WM_SETFOCUS
                // 原生同步 MoveFocus 且最小化不再把 WebView2 压成 0×0；此处仅在 DWM
                // 缩放动画落定后（240ms）做一次无破坏幂等补推并通知前端无闪烁复核。
                {
                    use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
                    use tauri::Emitter as _;
                    let win2 = win.clone();
                    let was_minimized = std::sync::Arc::new(AtomicBool::new(false));
                    let is_focused_now = std::sync::Arc::new(AtomicBool::new(true));
                    let restore_gen = std::sync::Arc::new(AtomicU64::new(0));
                    let focused_flag = is_focused_now.clone();
                    let gen_counter = restore_gen.clone();
                    let schedule_restore = move || {
                        let my_gen = gen_counter.fetch_add(1, Ordering::SeqCst) + 1;
                        let win3 = win2.clone();
                        let focused_c = focused_flag.clone();
                        let gen_c = gen_counter.clone();
                        tauri::async_runtime::spawn(async move {
                            tokio::time::sleep(std::time::Duration::from_millis(240)).await;
                            if gen_c.load(Ordering::SeqCst) != my_gen
                                || !is_window_foreground(&win3, &focused_c)
                            {
                                return;
                            }
                            bluelink_services::log_verbose(
                                "app",
                                "窗口恢复：DWM 恢复动画落定，幂等同步 WebView 焦点并通知前端（window-restored）",
                            );
                            kick_webview_focus(&win3);
                            let _ = win3.emit("window-restored", ());
                        });
                    };
                    let win_ev = win.clone();
                    let flag_ev = was_minimized;
                    let focused_ev = is_focused_now;
                    win.on_window_event(move |event| match event {
                        tauri::WindowEvent::Resized(size) => {
                            if size.width == 0
                                || size.height == 0
                                || win_ev.is_minimized().unwrap_or(false)
                            {
                                flag_ev.store(true, Ordering::SeqCst);
                            } else if flag_ev.swap(false, Ordering::SeqCst) {
                                WINDOW_WAS_HIDDEN.store(false, Ordering::SeqCst);
                                schedule_restore();
                            }
                        }
                        tauri::WindowEvent::Focused(false) => {
                            focused_ev.store(false, Ordering::SeqCst);
                            if win_ev.is_minimized().unwrap_or(false) {
                                flag_ev.store(true, Ordering::SeqCst);
                            }
                        }
                        tauri::WindowEvent::Focused(true) => {
                            focused_ev.store(true, Ordering::SeqCst);
                            if flag_ev.swap(false, Ordering::SeqCst)
                                || WINDOW_WAS_HIDDEN.swap(false, Ordering::SeqCst)
                            {
                                schedule_restore();
                            }
                        }
                        _ => {}
                    });
                }
            }
            // Windows 原生通知（WinRT toast + 点击激活回调）尽早初始化：
            // COM 激活类注册要赶在系统可能投递激活请求之前完成。
            #[cfg(windows)]
            win_notify::init(app.handle().clone());
            let data_dir = app.path().app_data_dir()?;
            let name = default_device_name();
            let node = Node::new(&data_dir, &name).map_err(|e| e.to_string())?;
            // 恢复已保存的 AI 配置（全字段）
            {
                let cfg = load_ai_config(&node.storage);
                if cfg.is_ready() {
                    let n = node.clone();
                    tauri::async_runtime::block_on(async move { n.set_ai_config(Some(cfg)).await });
                }
            }
            // 本地 API 服务按设置自启
            let local_handle = if node
                .storage
                .get_setting("local_api_enabled")
                .map(|v| v.as_deref() == Some("1"))
                .unwrap_or(false)
            {
                Some(local_api::spawn(node.clone()))
            } else {
                None
            };
            forward_events(app.handle().clone(), node.clone());
            // 已保存的蓝牙传输选择先读出来：内置 BLE 与 SimpleBLE 同为 BLE
            // 外设角色（都要为同一个 BlueLink 服务注册 GATT 广播），启动时
            // 选了 SimpleBLE 就只起 SimpleBLE 服务端——两个广播器同启抢同一
            // 服务 UUID，真机实证两台机器必现 SimpleBLE 广播启动失败
            // （「bad exception」，同进程的内置 BLE 广播却正常）。经典蓝牙
            // 服务端走 RFCOMM、与 BLE 广播无关，既定并行设计不动。
            let sble_compiled = bluelink_transport::simpleble::simpleble_compiled();
            let saved_bt_transport = node
                .storage
                .get_setting("bt_transport")
                .ok()
                .flatten()
                .unwrap_or_else(|| "classic".to_string());
            let want_sble_server = sble_compiled && saved_bt_transport == "simpleble";
            // QA 270 启动门控：普通模式不启动 BLE 家族，开发者模式才
            // 启动（判定见 ble_family_enabled；无经典蓝牙的平台 BLE
            // 是唯一通道、不在此列）。按启动时已保存的 dev_mode 判定，
            // 运行中切换开关在重启应用后生效（与 SimpleBLE 服务端
            // 切换的既有口径一致）；反之启动时已开启的，运行中关掉
            // 开发者模式也不强行停，避免半路掐断已建立的 BLE 链路。
            let dev_mode_saved = node
                .storage
                .get_setting("dev_mode")
                .map(|v| v.as_deref() == Some("1"))
                .unwrap_or(false);
            let ble_deferred = !ble_family_enabled(
                dev_mode_saved,
                bluelink_transport::classic::classic_supported(),
            );
            // 蓝牙运行时：中心端（扫描/连出）+ 服务端（广播/被连入）。
            // 无适配器或未开启时为 None，应用照常启动，界面如实提示（bt_state）。
            let (central, server, server_error, server_note) = if ble_deferred {
                bluelink_services::log_line(
                    "ble",
                    "普通模式：BLE 中心端与服务端未启动（开启开发者模式并重启应用后生效）",
                );
                (
                    None,
                    None,
                    None,
                    Some(
                        "BLE 未启动（普通模式）：开启开发者模式并重启应用后可用"
                            .to_string(),
                    ),
                )
            } else {
                tauri::async_runtime::block_on(async {
                // ㉘ 中心端与服务端互不依赖，并行初始化（旧版串行 await，
                // 启动墙钟是两者之和；真机上 GATT 注册并不便宜）
                let central_fut = async {
                    bluelink_transport::ble::ble_central()
                        .await
                        .map(Arc::new)
                        .map_err(|e| {
                            bluelink_services::log_line("ble", &format!("蓝牙中心端不可用：{e}"));
                            e
                        })
                        .ok()
                };
                let server_fut = async {
                let mut server_error = None;
                let mut server_note = None;
                let server = if want_sble_server {
                    // 与 SimpleBLE 广播互斥：本进程只起 SimpleBLE 那套服务端
                    bluelink_services::log_line(
                        "ble",
                        "启动时选择了 SimpleBLE：跳过内置 BLE 服务端启动，避免两个 BLE 广播器同启冲突（切换回 BLE 后重启生效）",
                    );
                    server_note = Some(
                        "启动时选择了 SimpleBLE，内置 BLE 广播未启动（与 SimpleBLE 广播互斥）；切换回 BLE 后重启应用生效"
                            .to_string(),
                    );
                    None
                } else {
                    match bluelink_transport::ble::start_ble_server(&name).await {
                    Ok((srv, mut inbound)) => {
                        let node_in = node.clone();
                        tauri::async_runtime::spawn(async move {
                            while let Some(conn) = inbound.recv().await {
                                // 宿主侧握手：校验对方给出的连接码是否为本机连接码
                                if let Err(e) = node_in.attach(conn, true, "").await {
                                    bluelink_services::log_line(
                                        "ble",
                                        &format!("蓝牙入站连接握手失败：{e}"),
                                    );
                                }
                            }
                        });
                        Some(Arc::new(srv))
                    }
                    Err(e) => {
                        bluelink_services::log_line(
                            "ble",
                            &format!("蓝牙服务端（广播）启动失败：{e}"),
                        );
                        server_error = Some(e.to_string());
                        None
                    }
                    }
                };
                (server, server_error, server_note)
                };
                let (central, (server, server_error, server_note)) =
                    tokio::join!(central_fut, server_fut);
                (central, server, server_error, server_note)
                })
            };
            // 经典蓝牙运行时（仅 Windows）：Inquiry 中心端 + RFCOMM 服务端（SDP 注册 SPP）。
            // 与 BLE 服务端并行存在：哪个通道连进来就走哪个，入站一律走服务层宿主握手。
            // 非 Windows 平台 classic_supported() 为 false，三个字段恒为 None，界面不显示经典选项。
            let (classic_central, classic_server, classic_server_error) =
                if bluelink_transport::classic::classic_supported() {
                    let central = bluelink_transport::classic::classic_central()
                        .map(Arc::new)
                        .map_err(|e| {
                            bluelink_services::log_line(
                                "classic",
                                &format!("经典蓝牙中心端不可用：{e}"),
                            );
                            e
                        })
                        .ok();
                    let mut classic_error = None;
                    let server = match bluelink_transport::classic::start_classic_server() {
                        Ok((srv, mut inbound)) => {
                            let node_in = node.clone();
                            tauri::async_runtime::spawn(async move {
                                while let Some(conn) = inbound.recv().await {
                                    // 宿主侧握手：与 BLE 入站同一套校验
                                    if let Err(e) = node_in.attach(conn, true, "").await {
                                        bluelink_services::log_line(
                                            "classic",
                                            &format!("经典蓝牙入站连接握手失败：{e}"),
                                        );
                                    }
                                }
                            });
                            Some(Arc::new(srv))
                        }
                        Err(e) => {
                            bluelink_services::log_line(
                                "classic",
                                &format!("经典蓝牙服务端启动失败：{e}"),
                            );
                            classic_error = Some(e.to_string());
                            None
                        }
                    };
                    (central, server, classic_error)
                } else {
                    (None, None, None)
                };
            // SimpleBLE 运行时（第三个蓝牙实现，开发者模式可选）：
            // - 未编译（feature 未开启）：三个字段恒为 None；若设置里选了 simpleble，
            //   在日志里如实写明并回落（resolve_transport 在扫描/连接时执行回落）。
            // - 已编译：中心端照常创建（扫描/连出随时可用）；服务端只在启动时
            //   设置已选 simpleble 才拉起，避免与 BLE 服务端同时抢同一适配器的
            //   外设角色——切换传输后需重启应用，本机才经 SimpleBLE 被发现。
            if saved_bt_transport == "simpleble" && !sble_compiled {
                bluelink_services::log_line(
                    "simpleble",
                    "设置选择了 SimpleBLE，但此版本未编译 SimpleBLE（构建时未开启 simpleble feature），已回落经典蓝牙",
                );
            }
            // QA 270 门控同样覆盖 SimpleBLE 运行时：普通模式下中心端
            // 也不初始化（与未编译时同为全 None，bt_state 靠 ble_deferred
            // 把文案说成「未启动」而非「初始化失败 / 未检测到适配器」）。
            let (sble_central, sble_server, sble_server_error, sble_central_error) =
                if sble_compiled && !ble_deferred {
                    tauri::async_runtime::block_on(async {
                        let mut central_error = None;
                        let central = match bluelink_transport::simpleble::sble_central().await {
                            Ok(c) => Some(Arc::new(c)),
                            Err(e) => {
                                bluelink_services::log_line(
                                    "simpleble",
                                    &format!("SimpleBLE 中心端不可用：{e}"),
                                );
                                central_error = Some(e.to_string());
                                None
                            }
                        };
                        let mut sble_error = None;
                        let server = if saved_bt_transport == "simpleble" {
                            // 广播启动带重试（3 次、间隔递增）：真机实证过启动即抛
                            // 库异常（bad exception），一次失败就躺平不合理；
                            // 每次尝试的结果都记日志，下次出问题一看便知。
                            let mut attempt = 0u32;
                            loop {
                                attempt += 1;
                                match bluelink_transport::simpleble::start_sble_server(&name)
                                    .await
                                {
                                    Ok((srv, mut inbound)) => {
                                        if attempt > 1 {
                                            bluelink_services::log_line(
                                                "simpleble",
                                                &format!(
                                                    "SimpleBLE 服务端（广播）启动成功（第 {attempt} 次尝试）"
                                                ),
                                            );
                                        }
                                        let node_in = node.clone();
                                        tauri::async_runtime::spawn(async move {
                                            while let Some(conn) = inbound.recv().await {
                                                // 宿主侧握手：与 BLE/经典入站同一套校验
                                                if let Err(e) =
                                                    node_in.attach(conn, true, "").await
                                                {
                                                    bluelink_services::log_line(
                                                        "simpleble",
                                                        &format!(
                                                            "SimpleBLE 入站连接握手失败：{e}"
                                                        ),
                                                    );
                                                }
                                            }
                                        });
                                        break Some(Arc::new(srv));
                                    }
                                    Err(e) => {
                                        bluelink_services::log_line(
                                            "simpleble",
                                            &format!(
                                                "SimpleBLE 服务端（广播）启动失败（第 {attempt} 次）：{e}"
                                            ),
                                        );
                                        if attempt >= 3 {
                                            sble_error = Some(e.to_string());
                                            break None;
                                        }
                                        tokio::time::sleep(std::time::Duration::from_millis(
                                            if attempt == 1 { 800 } else { 2000 },
                                        ))
                                        .await;
                                    }
                                }
                            }
                        } else {
                            None
                        };
                        (central, server, sble_error, central_error)
                    })
                } else {
                    (None, None, None, None)
                };
            // ㉘ 兜底：前端若因异常没调 ui_ready，8 秒后也把窗口亮出来，
            // 绝不让用户对着一个看不见的进程干等。QA 303：只在 ui_ready
            // 从未到达且用户没主动藏窗时才亮（fallback_should_show）——
            // 用户启动后关到托盘的窗，兜底不许擅自复活。
            {
                let handle = app.handle().clone();
                tauri::async_runtime::spawn(async move {
                    tokio::time::sleep(std::time::Duration::from_secs(8)).await;
                    if let Some(win) = handle.get_webview_window("main") {
                        let should_show = fallback_should_show(
                            UI_READY.load(std::sync::atomic::Ordering::SeqCst),
                            WINDOW_WAS_HIDDEN.load(std::sync::atomic::Ordering::SeqCst),
                            win.is_visible().unwrap_or(true),
                        );
                        if should_show {
                            bluelink_services::log_line(
                                "app",
                                "前端 8 秒内未就绪，兜底亮出主窗口",
                            );
                            let _ = win.show();
                        }
                    }
                });
            }
            // 自动重连拨号器注册（v2.6.2）：服务层在意外断线时按
            // 路线回调这里重新拨号（蓝牙走各中心端、局域网走 TCP）。
            {
                let dialer = make_reconnect_dialer(
                    central.clone(),
                    classic_central.clone(),
                    sble_central.clone(),
                    classic_server.clone(),
                    server.clone(),
                );
                let node_reg = node.clone();
                tauri::async_runtime::spawn(async move {
                    node_reg.set_reconnect_dialer(dialer).await;
                });
            }
            // 睡眠唤醒防线（QA 306 立项，QA 311 修正）：
            // ① WM_POWERBROADCAST 主信号（仅 Windows，隐藏消息窗，
            //    主窗口藏托盘也照常收到）：PBT_APMRESUMEAUTOMATIC /
            //    PBT_APMRESUMESUSPEND 到达即处理，覆盖 S3/S4 睡眠唤醒。
            // ①′ 显示电源状态通知（QA 311 新增，同一隐藏窗注册
            //    GUID_CONSOLE_DISPLAY_STATE）：点亮视同唤醒处理，
            //    覆盖仅熄屏/锁屏场景；熄屏只记日志作前兆。
            // ② 墙钟跳变看门狗兜底（5 秒一拍，只采墙钟、跳变扣
            //    5 秒后 ≥60 秒判定冻结）：QA 306 旧口径「墙钟减单调
            //    钟」在 S0 现代待机下失明（单调钟照常走），12-15 双机
            //    冻结 22/50 分钟全天零触发；阈值 60 秒避开时钟微调
            //    误报，用户手动改时钟前跳误触发也只是多重建一次
            //    监听，无害。
            // ③ 10049 自愈最终防线（transport 内 SDP 阶梯）：覆盖
            //    仅熄屏、现代待机 S0、蓝牙开关重置等不发唤醒广播、
            //    墙钟也不跳变的失效路径。
            // ①/①′/② 共用 handle_system_wake：30 秒内去重（广播双
            // 消息 + 看门狗同轮只处理一次），唤醒后先等 2 秒让蓝牙栈
            // 就绪再重建（重建本身带退避重试），最后重启自动重连窗口。
            {
                let node_wake = node.clone();
                let classic_wake = classic_server.clone();
                let ble_wake = server.clone();
                let wake_handler: std::sync::Arc<dyn Fn(&'static str) + Send + Sync> =
                    std::sync::Arc::new(move |source: &'static str| {
                        let node_wake = node_wake.clone();
                        let classic_wake = classic_wake.clone();
                        let ble_wake = ble_wake.clone();
                        tauri::async_runtime::spawn(async move {
                            handle_system_wake(source, node_wake, classic_wake, ble_wake).await;
                        });
                    });
                #[cfg(windows)]
                power_wake::start(wake_handler.clone());
                let handler_wd = wake_handler.clone();
                tauri::async_runtime::spawn(async move {
                    let mut watch = bluelink_transport::classic::WakeWatch::new();
                    loop {
                        let wall = std::time::SystemTime::now()
                            .duration_since(std::time::UNIX_EPOCH)
                            .map(|d| d.as_secs() as i64)
                            .unwrap_or(0);
                        // QA 311：只喂墙钟（S0 现代待机下单调钟照常走，
                        // 旧「墙钟减单调钟」口径全天零触发）
                        if let Some(gap) = watch.observe(wall) {
                            bluelink_services::log_line(
                                "app",
                                &format!(
                                    "essential: 墙钟看门狗检测到冻结解冻（墙钟跳变约 {gap} 秒）"
                                ),
                            );
                            handler_wd("墙钟看门狗");
                        }
                        tokio::time::sleep(std::time::Duration::from_secs(5)).await;
                    }
                });
            }
            // 适配器看门狗（QA 269，纯观察，绝不触发任何动作）：
            // 每 30 秒探活一次蓝牙适配器——三套蓝牙栈共用同一块
            // 物理适配器，这一处探活全覆盖。只在状态迁移时记
            // essential 并附当时上下文（连接/传输/扫描）。适配器
            // 整体消失时，出事机器自己的日志过去几乎空白，这条
            // 线专为下次定案留。间隔取 30 秒：消失是持续状态，
            // 30 秒粒度足够与心跳判死（约 19 秒静默）等会话日志
            // 对上时刻；探活本身只是一次 FindFirstRadio 枚举。
            if bluelink_transport::classic::classic_supported() {
                let node_wd = node.clone();
                let classic_wd = classic_central.clone();
                tauri::async_runtime::spawn(async move {
                    use bluelink_transport::classic::RadioProbe as Probe;
                    let mut watch = bluelink_transport::classic::RadioWatch::new();
                    loop {
                        let cur = bluelink_transport::classic::radio_probe();
                        if let Some((prev, next)) = watch.observe(cur) {
                            let ctx = {
                                let conn = match node_wd.session_context().await {
                                    Some((name, kind)) => {
                                        format!("已连接 {name}（{kind}）")
                                    }
                                    None => "未连接".to_string(),
                                };
                                let flying = if node_wd.any_transfer_in_flight().await {
                                    "有传输在飞"
                                } else {
                                    "无传输"
                                };
                                let scanning = if classic_wd
                                    .as_ref()
                                    .map(|c| c.is_scanning())
                                    .unwrap_or(false)
                                {
                                    "经典扫描中"
                                } else {
                                    "未扫描"
                                };
                                format!("{conn}，{flying}，{scanning}")
                            };
                            let line = match (prev, next) {
                                (None, Probe::Present) => None, // 正常基线不记
                                (None, Probe::Absent) => Some(format!(
                                    "适配器看门狗：启动时蓝牙适配器就不在（枚举无适配器）；当时：{ctx}"
                                )),
                                (None, Probe::Error(code)) => Some(format!(
                                    "适配器看门狗：启动时探活枚举失败（Win32 错误 {code}）；当时：{ctx}"
                                )),
                                (_, Probe::Absent) => Some(format!(
                                    "适配器看门狗：蓝牙适配器消失（枚举无适配器）；当时：{ctx}"
                                )),
                                (_, Probe::Error(code)) => Some(format!(
                                    "适配器看门狗：探活枚举失败（Win32 错误 {code}）；当时：{ctx}"
                                )),
                                (_, Probe::Present) => Some(format!(
                                    "适配器看门狗：蓝牙适配器已恢复；当时：{ctx}"
                                )),
                            };
                            if let Some(line) = line {
                                bluelink_services::log_line("classic", &line);
                            }
                        }
                        tokio::time::sleep(std::time::Duration::from_secs(30)).await;
                    }
                });
            }
            app.manage(AppState {
                node,
                data_dir,
                ai_cancel: Mutex::new(None),
                central,
                server,
                server_error,
                server_note,
                ble_deferred,
                connect_gen: std::sync::atomic::AtomicU64::new(0),
                classic_central,
                classic_server,
                classic_server_error,
                sble_central,
                sble_server,
                sble_server_error,
                sble_central_error,
                scan_task: Mutex::new(None),
                listening: Mutex::new(None),
                local_api: Mutex::new(local_handle),
            });
            // 剪贴板手动同步快捷键按已存设置注册（仅同步开 + 手动方式时；
            // 注册失败只记日志——启动阶段前端还没就绪，设置页会显示未生效）
            {
                let st = app.state::<AppState>();
                refresh_clipboard_hotkey(app.handle(), &st.node);
                // Win+V 观察触发（#4）：先登记触发回调（与全局快捷键
                // 同一条手动同步路径），再按已存设置决定是否启用钩子
                {
                    use tauri::Emitter as _;
                    use tauri::Manager as _;
                    let handle = app.handle().clone();
                    win_v_hotkey::init(Box::new(move || {
                        let app = handle.clone();
                        tauri::async_runtime::spawn(async move {
                            if let Some(state) = app.try_state::<AppState>() {
                                let view =
                                    manual_sync_view(state.node.sync_clipboard_now().await);
                                let _ = app.emit("clipboard_manual_result", view);
                            }
                        });
                    }));
                }
                refresh_win_v_hotkey(app.handle(), &st.node);
            }
            // 系统托盘：聊天软件的标准行为——关窗口只隐藏到托盘，蓝牙与连接不断；
            // 真正退出走托盘菜单「退出」。左键点托盘图标重新打开窗口。
            {
                use tauri::menu::{Menu, MenuItem};
                use tauri::tray::{MouseButton, MouseButtonState, TrayIconBuilder, TrayIconEvent};
                use tauri::Manager as _;
                let show_item =
                    MenuItem::with_id(app, "tray_show", "打开 BlueLink", true, None::<&str>)?;
                let quit_item = MenuItem::with_id(app, "tray_quit", "退出", true, None::<&str>)?;
                let tray_menu = Menu::with_items(app, &[&show_item, &quit_item])?;
                let mut tray_builder = TrayIconBuilder::new()
                    .menu(&tray_menu)
                    .show_menu_on_left_click(false)
                    .tooltip("BlueLink")
                    .on_menu_event(|app, event| match event.id.as_ref() {
                        // v1.0.7：走共用 show_main_window（补 unminimize
                        // + WebView 聚焦）——旧版漏 unminimize，最小化
                        // 状态下点「打开 BlueLink」毫无反应（实报）。
                        "tray_show" => show_main_window(app),
                        "tray_quit" => graceful_quit(app),
                        _ => {}
                    })
                    .on_tray_icon_event(|tray, event| {
                        if let TrayIconEvent::Click {
                            button: MouseButton::Left,
                            button_state: MouseButtonState::Up,
                            ..
                        } = event
                        {
                            let app = tray.app_handle();
                            show_main_window(app);
                        }
                    });
                if let Some(icon) = app.default_window_icon() {
                    // QA 288：登记原图标像素，托盘闪烁线程据此在原图
                    // 与全透明图间切换（托盘 id 在构建成功后另行登记）。
                    let _ = ATTENTION_TRAY_ICON.set((icon.rgba().to_vec(), icon.width(), icon.height()));
                    tray_builder = tray_builder.icon(icon.clone());
                }
                // Linux 上缺 appindicator 运行库时托盘构建会直接 panic（第三方库行为），
                // 先查 ld 缓存确认库存在；缺失则跳过托盘并记日志，绝不让托盘拖垮启动。
                #[cfg(target_os = "linux")]
                let tray_supported = {
                    let in_cache = std::fs::read("/etc/ld.so.cache")
                        .map(|cache| {
                            let text = String::from_utf8_lossy(&cache);
                            text.contains("libayatana-appindicator3.so")
                                || text.contains("libappindicator3.so")
                        })
                        .unwrap_or(false);
                    // AppImage 等场景库在 LD_LIBRARY_PATH 的自带目录里，ld 缓存查不到，一并检查
                    let in_ld_path = std::env::var("LD_LIBRARY_PATH")
                        .map(|paths| {
                            paths.split(':').filter(|d| !d.is_empty()).any(|dir| {
                                ["libayatana-appindicator3.so.1", "libappindicator3.so.1"]
                                    .iter()
                                    .any(|f| std::path::Path::new(dir).join(f).exists())
                            })
                        })
                        .unwrap_or(false);
                    in_cache || in_ld_path
                };
                #[cfg(not(target_os = "linux"))]
                let tray_supported = true;
                let mut tray_ok = false;
                if tray_supported {
                    match std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
                        tray_builder.build(app)
                    })) {
                        Ok(Ok(tray)) => {
                            tray_ok = true;
                            // QA 288：捕获托盘 id（默认随机唯一，只能
                            // 靠构建回执），闪烁线程靠它取回句柄。
                            let _ = ATTENTION_TRAY_ID.set(tray.id().clone());
                        }
                        Ok(Err(e)) => bluelink_services::log_line(
                            "app",
                            &format!("系统托盘创建失败，已跳过：{e}"),
                        ),
                        Err(_) => bluelink_services::log_line(
                            "app",
                            "系统托盘创建异常，已跳过（不影响使用）",
                        ),
                    }
                } else {
                    bluelink_services::log_line(
                        "app",
                        "系统缺少 appindicator 运行库，已跳过系统托盘（关窗口将直接退出）",
                    );
                }
                // 只有托盘真建好了才拦截关闭；没托盘时关窗口就是退出，不能把窗口藏到找不回来
                if !tray_ok {
                    // QA 263：没托盘时关窗口=退出，同样要先发 Goodbye
                    // 再走，拦下关闭、优雅退出接管（与托盘退出同路）。
                    if let Some(window) = app.get_webview_window("main") {
                        let handle = app.handle().clone();
                        window.on_window_event(move |event| {
                            if let tauri::WindowEvent::CloseRequested { api, .. } = event {
                                if APP_QUITTING.load(std::sync::atomic::Ordering::SeqCst) {
                                    return;
                                }
                                api.prevent_close();
                                graceful_quit(&handle);
                            }
                        });
                    }
                }
                if tray_ok {
                    if let Some(window) = app.get_webview_window("main") {
                        let win = window.clone();
                        let handle = app.handle().clone();
                        window.on_window_event(move |event| {
                            if let tauri::WindowEvent::CloseRequested { api, .. } = event {
                                if APP_QUITTING.load(std::sync::atomic::Ordering::SeqCst) {
                                    return;
                                }
                                api.prevent_close();
                                // QA 354 / v1.4.2：主窗口藏到托盘时异步销毁所有查看器弹出窗口，
                                // 避免在 WndProc 回调内同步重入销毁子窗口，且不留孤儿窗口。
                                let app_h = handle.clone();
                                tauri::async_runtime::spawn(async move {
                                    close_viewer_windows(&app_h);
                                });
                                // #5：hide 成功才记「曾隐藏到托盘」（失败还
                                // 置位会让下次普通获焦误发 window-restored，
                                // 第三方评审采纳）；恢复获焦时补发该信号
                                if win.hide().is_ok() {
                                    WINDOW_WAS_HIDDEN.store(
                                        true,
                                        std::sync::atomic::Ordering::SeqCst,
                                    );
                                }
                                bluelink_services::log_line(
                                    "app",
                                    "窗口关闭：已隐藏到系统托盘（应用继续运行）",
                                );
                            }
                        });
                    }
                }
                // QA 288：托盘建成才起图标闪烁线程；另注册获焦停闪
                // （与 window-restored 的获焦处理器并行，互不影响；
                // 任务栏停闪不依赖托盘，故获焦处理器无条件注册）。
                if tray_ok {
                    start_tray_blink(app.handle().clone());
                }
                if let Some(window) = app.get_webview_window("main") {
                    let handle = app.handle().clone();
                    window.on_window_event(move |event| {
                        if let tauri::WindowEvent::Focused(true) = event {
                            clear_attention(&handle);
                        }
                    });
                }
            }
            Ok(())
        })
        .invoke_handler(tauri::generate_handler![
            get_identity,
            bt_state,
            bt_start_scan,
            bt_stop_scan,
            bt_connect,
            get_dev_mode,
            set_dev_mode,
            get_send_slice_pref,
            set_send_slice_pref,
            get_classic_mtu,
            get_bt_transport,
            set_bt_transport,
            start_listening,
            connect_to,
            cancel_connect,
            get_last_peer,
            set_last_peer,
            disconnect,
            send_text,
            send_file_path,
            send_files_batch,
            send_image_group,
            send_document,
            send_typing,
            list_conversations,
            list_messages,
            list_messages_after,
            list_messages_around,
            list_conversation_day_anchors,
            search_messages,
            set_message_tags,
            get_message_tags,
            list_tags,
            set_tag_color,
            list_messages_by_tag,
            toggle_mark,
            list_marked,
            save_draft,
            save_text_file,
            ai_send,
            ai_attachments_map,
            create_ai_conversation,
            rename_ai_conversation,
            delete_ai_conversation,
            clear_ai_conversation_messages,
            ensure_ai_conversation,
            ai_ask_message,
            chat_ask_ai,
            chat_regenerate_ai,
            get_ai_source,
            set_ai_source,
            ai_regenerate,
            ai_stop,
            get_ai_config,
            set_ai_config,
            test_ai_connection,
            open_external_url,
            log_frontend,
            log_frontend_verbose,
            capture_window_snapshot,
            copy_image_clipboard,
            copy_text_clipboard,
            ui_ready,
            list_categories,
            rename_category,
            set_message_category,
            get_message_category,
            list_messages_by_category,
            get_message,
            delete_message,
            cancel_transfer,
            cancel_group,
            resend_message,
            storage_stats,
            set_download_dir,
            open_download_dir,
            open_log_dir,
            set_log_dir,
            get_sys_notify,
            set_sys_notify,
            restart_app,
            relay_update_status,
            relay_update_check,
            relay_update_fetch,
            verify_update_package,
            prepare_for_update_exit,
            install_update_package,
            discard_update_package,
            update_needs_elevation,
            direct_update_fetch,
            focus_main_webview,
            set_window_theme,
            clean_cache,
            clear_chat_history,
            file_info,
            rename_message_file,
            group_files,
            save_group_images,
            read_text_file,
            allow_asset_file,
            open_file,
            open_viewer_window,
            close_viewer_window,
            reveal_file,
            copy_file_as,
            copy_file_to_clipboard,
            clipboard_file_list,
            clipboard_take_image,
            clipboard_has_image,
            file_attach_info,
            stage_pasted_image,
            stage_text_document,
            get_gateway_settings,
            set_proxy_allow,
            set_local_api,
            get_clipboard_sync,
            set_clipboard_sync,
            set_clipboard_sync_mode,
            set_clipboard_sync_count,
            set_clipboard_auto_max_kb,
            set_clipboard_manual_max_kb,
            set_clipboard_force_sync,
            set_clipboard_sync_hotkey,
            sync_clipboard_now,
        ])
        .build(tauri::generate_context!())
        .expect("启动 BlueLink 失败")
        .run(|app, event| {
            #[cfg(target_os = "macos")]
            match event {
                tauri::RunEvent::Reopen {
                    has_visible_windows,
                    ..
                } => {
                    let main_minimized = app
                        .get_webview_window("main")
                        .and_then(|w| w.is_minimized().ok())
                        .unwrap_or(false);
                    if !has_visible_windows || main_minimized {
                        show_main_window(app);
                    }
                }
                tauri::RunEvent::ExitRequested {
                    code: None, api, ..
                } if !APP_QUITTING.load(std::sync::atomic::Ordering::SeqCst) => {
                    api.prevent_exit();
                    graceful_quit(app);
                }
                _ => {}
            }
            #[cfg(not(target_os = "macos"))]
            let _ = (app, event);
        });
}

fn default_device_name() -> String {
    if let Some(name) = ["COMPUTERNAME", "HOSTNAME"]
        .into_iter()
        .filter_map(|k| std::env::var(k).ok())
        .map(|s| s.trim().to_string())
        .find(|s| !s.is_empty())
    {
        return name;
    }
    #[cfg(target_os = "macos")]
    for key in ["ComputerName", "LocalHostName"] {
        if let Ok(out) = std::process::Command::new("scutil")
            .args(["--get", key])
            .output()
        {
            if out.status.success() {
                let s = String::from_utf8_lossy(&out.stdout).trim().to_string();
                if !s.is_empty() {
                    return s;
                }
            }
        }
    }
    "我的电脑".to_string()
}

#[cfg(test)]
mod tests;
