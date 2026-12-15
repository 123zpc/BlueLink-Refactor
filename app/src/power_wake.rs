//! 睡眠唤醒主信号（QA 306 第一层防线，仅 Windows）：隐藏消息窗
//! 接收 WM_POWERBROADCAST。主窗口隐藏到托盘时 Tauri 窗口的
//! wndproc 不保证收到电源广播，故用独立线程 + message-only 窗口
//! （HWND_MESSAGE 父级）专收此消息，与主窗口显隐无关。
//!
//! PBT_APMRESUMEAUTOMATIC（0x0012）：系统从睡眠/休眠恢复时必发
//! （含定时唤醒）；PBT_APMRESUMESUSPEND（0x0007）：用户操作唤醒
//! 时在 AUTOMATIC 之后追加。两者都上报，去重在应用层
//! handle_system_wake（30 秒窗）统一做。
//! QA 311 新增显示电源状态通知：同一隐藏窗注册
//! GUID_CONSOLE_DISPLAY_STATE，点亮（1）视同唤醒处理，覆盖仅熄屏
//! /锁屏场景；熄屏（0）只记日志作现代待机前兆；变暗（2）忽略。
//! 边界：维护解冻时显示器仍关闭，显示通知不会触发——解冻靠墙钟
//! 看门狗兜底，显示通知不能替代它。
//! 未覆盖：现代待机 S0（Connected Standby）不发 APM 广播、蓝牙
//! 开关重置——由墙钟看门狗与 transport 内 10049 自愈兜底。

use std::sync::OnceLock;
use windows::core::w;
use windows::Win32::Foundation::{HANDLE, HWND, LPARAM, LRESULT, WPARAM};
use windows::Win32::System::LibraryLoader::GetModuleHandleW;
use windows::Win32::System::Power::{RegisterPowerSettingNotification, POWERBROADCAST_SETTING};
use windows::Win32::System::SystemServices::GUID_CONSOLE_DISPLAY_STATE;
use windows::Win32::UI::WindowsAndMessaging::{
    CreateWindowExW, DefWindowProcW, DispatchMessageW, GetMessageW, RegisterClassW,
    TranslateMessage, DEVICE_NOTIFY_WINDOW_HANDLE, HWND_MESSAGE, MSG, WINDOW_EX_STYLE,
    WINDOW_STYLE, WM_POWERBROADCAST, WNDCLASSW,
};

/// WM_POWERBROADCAST 的 wParam：自动恢复（必发）。
const PBT_APMRESUMEAUTOMATIC: usize = 0x0012;
/// WM_POWERBROADCAST 的 wParam：用户唤醒恢复（追加）。
const PBT_APMRESUMESUSPEND: usize = 0x0007;
/// WM_POWERBROADCAST 的 wParam：电源设置变化（显示状态等）。
const PBT_POWERSETTINGCHANGE: usize = 0x8013;
/// 显示状态值：0 熄屏、1 点亮、2 变暗。
const DISPLAY_OFF: u32 = 0;
const DISPLAY_ON: u32 = 1;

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
        // QA 311：同一隐藏窗注册显示电源状态通知（点亮视同唤醒）。
        // 注册失败只记日志、不致命——APM 广播与墙钟看门狗仍在。
        if RegisterPowerSettingNotification(
            HANDLE(hwnd.0),
            &GUID_CONSOLE_DISPLAY_STATE,
            DEVICE_NOTIFY_WINDOW_HANDLE,
        )
        .is_err()
        {
            bluelink_services::log_line(
                "app",
                "essential: 显示电源状态通知注册失败（点亮唤醒无信号），靠 APM 广播与墙钟看门狗兜底",
            );
        }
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
    // QA 311：显示电源状态变化。lParam 指向 POWERBROADCAST_SETTING，
    // 只认 GUID_CONSOLE_DISPLAY_STATE，Data 为 u32：0 熄屏、1 点亮、2 变暗。
    if msg == WM_POWERBROADCAST && wparam.0 == PBT_POWERSETTINGCHANGE && lparam.0 != 0 {
        let setting = &*(lparam.0 as *const POWERBROADCAST_SETTING);
        if setting.PowerSetting == GUID_CONSOLE_DISPLAY_STATE && setting.DataLength == 4 {
            let state = std::ptr::read_unaligned(setting.Data.as_ptr() as *const u32);
            if state == DISPLAY_ON {
                if let Some(handler) = WAKE_HANDLER.get() {
                    handler("显示器点亮");
                }
                return LRESULT(1);
            }
            if state == DISPLAY_OFF {
                bluelink_services::log_line(
                    "app",
                    "essential: 显示器关闭（熄屏，现代待机/锁屏前兆）",
                );
                return LRESULT(1);
            }
            // 变暗（2）：忽略
            return LRESULT(1);
        }
    }
    DefWindowProcW(hwnd, msg, wparam, lparam)
}
