//! 像素快照诊断（snapshot）：WebView2 CapturePreview 捕获整窗真实像素。
//!
//! 仅 Windows 有实现；其余平台 `capture` 返回错误，前端回落克隆纱。
//! 捕获的是已经合成好的真实像素（旧主题层），不是 DOM 重绘——html2canvas
//! 之类重绘方案不等价，故不用。
//! 选型依据（核对过本机 registry 源码）：
//! - `tauri::WebviewWindow::with_webview` 把闭包派发到主线程执行，闭包拿到
//!   `tauri::webview::PlatformWebview`；其 `controller()`（tauri 2.12.6
//!   src/webview/mod.rs:184，#[cfg(windows)]）直接给出
//!   `ICoreWebView2Controller`，再经 `CoreWebView2()` 拿到 `ICoreWebView2`。
//!   不需要再直引 wry。
//! - `ICoreWebView2::CapturePreview(PNG, IStream, handler)`（WebView2 API，
//!   webview2-com-sys bindings.rs:1376）；完成回调走
//!   `webview2_com::CapturePreviewCompletedHandler::wait_for_async_operation`，
//!   它在调用线程上泵消息（GetMessage/DispatchMessage）等回调——在主线程上
//!   调用即 UI 消息循环本身，回调必达；CapturePreview 文档保证回调总会触发
//!   （成功或失败 HRESULT），故此处不设超时。
//! - 像素流进 HGLOBAL 背的内存 IStream（`CreateStreamOnHGlobal`），捕获完成
//!   后经 `GetHGlobalFromStream` + `GlobalLock` 读回；fDeleteOnRelease=true，
//!   IStream 析构即释放 HGLOBAL。
//! - 版本分裂注意：CapturePreview 要的 IStream 是 webview2-com-sys 所用的
//!   windows 0.62 的类型，与应用的 windows 0.61 不是同一类型（Param 不匹配）；
//!   故 COM 类型一律用改名直引的 `windows62`（0.62），且完成回调不构造
//!   windows::core::Error（0.61 与 0.62 的 Error 也不是同一类型），只把
//!   HRESULT 经 channel 送回、外层检查。
//! - 尺寸直接从 PNG IHDR 读（不解码、不引 image crate）；base64 经已有的
//!   base64 0.22 编码后返回前端，img 按“位图像素尺寸 ÷ DPR”铺满，保证 1:1。

use serde::Serialize;

/// 快照捕获结果（前端按此铺图；字段名与 JS 侧 `snap.*` 对应）。
#[derive(Serialize)]
pub struct SnapshotResult {
    /// PNG 全量 base64（不带 data: 前缀）。
    pub png_b64: String,
    /// 位图像素宽（设备像素）。
    pub width: u32,
    /// 位图像素高（设备像素）。
    pub height: u32,
    /// 原生侧总耗时 ms（with_webview 派发 + CapturePreview 等待 + 读流）。
    pub capture_ms: u64,
}

/// 捕获一次整窗快照。主线程上完成 CapturePreview 等待（带消息泵），调用
/// 线程（Tauri 命令线程）在 channel 上等结果。
#[cfg(windows)]
pub fn capture(window: &tauri::WebviewWindow) -> Result<SnapshotResult, String> {
    let (tx, rx) = std::sync::mpsc::channel::<Result<SnapshotResult, String>>();
    let t0 = std::time::Instant::now();
    window
        .with_webview(move |platform| {
            let result = capture_on_ui_thread(&platform);
            let _ = tx.send(result);
        })
        .map_err(|e| format!("snapshot with_webview failed: {e}"))?;
    let mut result = rx
        .recv()
        .map_err(|e| format!("snapshot channel closed: {e}"))??;
    result.capture_ms = t0.elapsed().as_millis() as u64;
    bluelink_services::log_line(
        "ui",
        &format!(
            "[qa366-log] snapshot capture native ok ms={} png={}B px={}x{}",
            result.capture_ms,
            result.png_b64.len(),
            result.width,
            result.height
        ),
    );
    Ok(result)
}

/// 非 Windows：无 CapturePreview，前端回落克隆纱。
#[cfg(not(windows))]
pub fn capture(_window: &tauri::WebviewWindow) -> Result<SnapshotResult, String> {
    Err("snapshot capture is a Windows-only diagnostic".to_string())
}

#[cfg(windows)]
fn capture_on_ui_thread(
    platform: &tauri::webview::PlatformWebview,
) -> Result<SnapshotResult, String> {
    use webview2_com::CapturePreviewCompletedHandler;
    use webview2_com::Microsoft::Web::WebView2::Win32::{
        ICoreWebView2, COREWEBVIEW2_CAPTURE_PREVIEW_IMAGE_FORMAT_PNG,
    };
    // 注意：以下 COM 类型一律用 windows62（0.62）——CapturePreview 要的
    // IStream 是 webview2-com-sys 所用的 0.62 类型，应用的 windows 0.61
    // 不是同一类型，Param 不匹配。
    use windows62::Win32::Foundation::HGLOBAL;
    use windows62::Win32::System::Com::StructuredStorage::CreateStreamOnHGlobal;

    let controller = platform.controller();
    // SAFETY: controller 由 with_webview 在主线程上给出，CoreWebView2 是
    // 其同步 getter；同一线程调用，无跨线程封送。
    let core: ICoreWebView2 =
        unsafe { controller.CoreWebView2() }.map_err(|e| format!("snapshot CoreWebView2: {e}"))?;
    // SAFETY: 传 null HGLOBAL 即新建一段内存；fDeleteOnRelease=true，流析构即释放。
    let stream = unsafe { CreateStreamOnHGlobal(HGLOBAL::default(), true) }
        .map_err(|e| format!("snapshot CreateStreamOnHGlobal: {e}"))?;
    let t_preview = std::time::Instant::now();
    // 不用 wait_for_async_operation：它要求传进 Box<dyn FnOnce> 的闭包是
    // 'static，借 core/stream 的闭包放不进去。改手动走两步——先建回调、调
    // CapturePreview（同一作用域借 core/stream，无 Box），再 wait_with_pump
    // 在本线程（主线程）泵消息等回调。完成回调只把 HRESULT 经 channel 送回、
    // 一律返回 Ok——回调闭包的 windows::core::Error 是 webview2-com 用的
    // windows-core 0.62 的类型，与应用的 windows 0.61 的 Error 不是同一类型，
    // 在此构造会错版；HRESULT 在外层检查。
    let (hr_tx, hr_rx) = std::sync::mpsc::channel();
    let handler = CapturePreviewCompletedHandler::create(Box::new(move |hr| {
        let _ = hr_tx.send(hr);
        Ok(())
    }));
    // SAFETY: core 与 stream 均在主线程上创建并使用；handler 按引用传
    // （Param 只对 &T 实现，不对 owned T 实现），CapturePreview 在调用内
    // AddRef，回调触发前一直有效。
    unsafe {
        core.CapturePreview(
            COREWEBVIEW2_CAPTURE_PREVIEW_IMAGE_FORMAT_PNG,
            &stream,
            &handler,
        )
    }
    .map_err(|e| format!("snapshot CapturePreview: {e}"))?;
    let hr = webview2_com::wait_with_pump(hr_rx).map_err(|e| format!("snapshot wait: {e}"))?;
    if !hr.is_ok() {
        return Err(format!(
            "snapshot CapturePreview completed with HRESULT {hr:?}"
        ));
    }
    let preview_ms = t_preview.elapsed().as_millis() as u64;
    let bytes = read_stream_bytes(&stream)?;
    let (width, height) = png_dimensions(&bytes)?;
    bluelink_services::log_line(
        "ui",
        &format!("[qa366-log] snapshot preview wait ms={preview_ms}"),
    );
    Ok(SnapshotResult {
        png_b64: base64::Engine::encode(&base64::engine::general_purpose::STANDARD, &bytes),
        width,
        height,
        capture_ms: preview_ms,
    })
}

#[cfg(windows)]
fn read_stream_bytes(stream: &windows62::Win32::System::Com::IStream) -> Result<Vec<u8>, String> {
    use windows62::Win32::System::Com::StructuredStorage::GetHGlobalFromStream;
    use windows62::Win32::System::Memory::{GlobalLock, GlobalSize, GlobalUnlock};
    // SAFETY: 流刚由 CapturePreview 写完；GetHGlobalFromStream 取其背的 HGLOBAL。
    let hglobal =
        unsafe { GetHGlobalFromStream(stream) }.map_err(|e| format!("snapshot GetHGlobal: {e}"))?;
    let size = unsafe { GlobalSize(hglobal) };
    if size == 0 {
        return Err("snapshot stream is empty".to_string());
    }
    // SAFETY: GlobalLock 成功时指针在 size 内有效；立即拷贝后解锁。
    let ptr = unsafe { GlobalLock(hglobal) };
    if ptr.is_null() {
        return Err("snapshot GlobalLock failed".to_string());
    }
    let bytes = unsafe { std::slice::from_raw_parts(ptr as *const u8, size) }.to_vec();
    // GlobalUnlock 在 windows 0.62 返回 Result（0.61 是 BOOL）；解锁失败不影响
    // 已拷贝的字节，忽略。
    unsafe {
        let _ = GlobalUnlock(hglobal);
    }
    Ok(bytes)
}

#[cfg(windows)]
fn png_dimensions(bytes: &[u8]) -> Result<(u32, u32), String> {
    const SIG: &[u8; 8] = b"\x89PNG\r\n\x1a\n";
    if bytes.len() < 24 || bytes[0..8] != *SIG {
        return Err("snapshot is not a PNG".to_string());
    }
    // IHDR：宽在字节 16..20、高在 20..24，大端 u32（PNG 规范固定位置）。
    let width = u32::from_be_bytes(bytes[16..20].try_into().unwrap());
    let height = u32::from_be_bytes(bytes[20..24].try_into().unwrap());
    if width == 0 || height == 0 {
        return Err("snapshot PNG has zero size".to_string());
    }
    Ok((width, height))
}
