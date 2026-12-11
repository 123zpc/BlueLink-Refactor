//! 睡眠唤醒主信号（QA 306 第一层防线，仅 Windows）：隐藏消息窗
//! 接收 WM_POWERBROADCAST。主窗口隐藏到托盘时 Tauri 窗口的
//! wndproc 不保证收到电源广播，故用独立线程 + message-only 窗口
//! （HWND_MESSAGE 父级）专收此消息，与主窗口显隐无关。
//!
//! PBT_APMRESUMEAUTOMATIC（0x0012）：系统从睡眠/休眠恢复时必发
//! （含定时唤醒）；PBT_APMRESUMESUSPEND（0x0007）：用户操作唤醒
//! 时在 AUTOMATIC 之后追加。两者都上报，去重在应用层
//! handle_system_wake（30 秒窗）统一做。
//! 未覆盖：现代待机 S0（Connected Standby）不发此广播、仅熄屏
//! 不睡眠、蓝牙开关重置——由墙钟看门狗与 10049 自愈兜底。

use std::sync::OnceLock;
use windows::core::w;
use windows::Win32::Foundation::{HWND, LPARAM, LRESULT, WPARAM};
use windows::Win32::System::LibraryLoader::GetModuleHandleW;
use windows::Win32::UI::WindowsAndMessaging::{
    CreateWindowExW, DefWindowProcW, DispatchMessageW, GetMessageW, RegisterClassW,
    TranslateMessage, HWND_MESSAGE, MSG, WINDOW_EX_STYLE, WINDOW_STYLE, WM_POWERBROADCAST,
    WNDCLASSW,
};

/// WM_POWERBROADCAST 的 wParam：自动恢复（必发）。
const PBT_APMRESUMEAUTOMATIC: usize = 0x0012;
/// WM_POWERBROADCAST 的 wParam：用户唤醒恢复（追加）。
const PBT_APMRESUMESUSPEND: usize = 0x0007;

static WAKE_HANDLER: OnceLock<std::sync::Arc<dyn Fn(&'static str) + Send + Sync>> = OnceLock::new();

/// 启动电源广播监听线程（进程内只启一次）。handler 在消息线程上
/// 被调用，须自行转投异步运行时（应用层已如此做）。
pub fn start(handler: std::sync::Arc<dyn Fn(&'static str) + Send + Sync>) {
    if WAKE_HANDLER.set(handler).is_err() {
        return; // 已启动，不重复建窗
    }
    std::thread::spawn(move || unsafe {
        let hinstance = match GetModuleHandleW(None) {
            Ok(h) => h,
            Err(e) => {
                bluelink_services::log_line(
                    "app",
                    &format!(
                        "essential: 电源广播监听启动失败（取模块句柄：{e}），靠墙钟看门狗兜底"
                    ),
                );
                return;
            }
        };
        let class_name = w!("BlueLinkPowerWake");
        let wc = WNDCLASSW {
            lpfnWndProc: Some(wndproc),
            hInstance: hinstance.into(),
            lpszClassName: class_name,
            ..Default::default()
        };
        if RegisterClassW(&wc) == 0 {
            bluelink_services::log_line(
                "app",
                "essential: 电源广播监听启动失败（注册窗口类），靠墙钟看门狗兜底",
            );
            return;
        }
        let hwnd = match CreateWindowExW(
            WINDOW_EX_STYLE(0),
            class_name,
            w!("BlueLinkPowerWake"),
            WINDOW_STYLE(0),
            0,
            0,
            0,
            0,
            Some(HWND_MESSAGE),
            None,
            Some(hinstance.into()),
            None,
        ) {
            Ok(h) => h,
            Err(e) => {
                bluelink_services::log_line(
                    "app",
                    &format!("essential: 电源广播监听启动失败（建消息窗：{e}），靠墙钟看门狗兜底"),
                );
                return;
            }
        };
        let _ = hwnd;
        bluelink_services::log_line("app", "essential: 电源广播监听已启动（WM_POWERBROADCAST）");
        let mut msg = MSG::default();
        while GetMessageW(&mut msg, None, 0, 0).as_bool() {
            let _ = TranslateMessage(&msg);
            DispatchMessageW(&msg);
        }
    });
}

unsafe extern "system" fn wndproc(hwnd: HWND, msg: u32, wparam: WPARAM, lparam: LPARAM) -> LRESULT {
    if msg == WM_POWERBROADCAST && matches!(wparam.0, PBT_APMRESUMEAUTOMATIC | PBT_APMRESUMESUSPEND)
    {
        if let Some(handler) = WAKE_HANDLER.get() {
            handler("电源广播");
        }
        return LRESULT(1); // TRUE：已处理
    }
    DefWindowProcW(hwnd, msg, wparam, lparam)
}
