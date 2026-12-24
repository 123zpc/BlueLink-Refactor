//! Windows WebView2 整窗像素快照（主题切换揭纱用，v1.3.11）。
//!
//! 原理：通过 `ICoreWebView2::CapturePreview` 直接捕获当前 WebView2 合成器
//! 帧缓冲里的 1:1 物理像素 PNG，供前端作为旧主题遮罩层做 1.2 秒对角扫掠；
//! 底层真实 DOM 在遮罩盖满时立刻翻到新主题，扫掠结束快照面积归零后卸载，
//! 不存在“克隆 DOM → 真实 DOM”交接，数学上保证任意 DPI 与字号下 `dy = 0`。
//!
//! 线程与防死锁契约（根治此前诊断版 `008dfca3` 回调永不返回的问题）：
//! - Tauri 命令侧必须是 `async fn`（跑在 Tokio 工作线程），绝不在主 UI 线程
//!   阻塞等待 `with_webview`。
//! - `with_webview` 闭包跑在主 UI STA 线程上，只负责创建内存 `IStream`、注册
//!   `CapturePreviewCompletedHandler` 并发起 `CapturePreview`，随后**立即返回**，
//!   绝不调用 `webview2_com::wait_with_pump`（嵌套 Win32 消息循环会被 WebView2
//!   禁重入机制挡住，导致完成回调永不派发）。
//! - 由 Tauri 正常的顶层 Win32 消息循环在 UI STA 线程上派发完成回调；回调内
//!   经 `IStream::Stat` 取精确字节长度（避免 `GlobalSize` 多读堆对齐尾字节），
//!   拷贝 PNG 后通过 `tokio::sync::oneshot` 唤醒异步命令；外层加 2 秒超时兜底。

#[cfg(windows)]
use std::time::Duration;

#[cfg(windows)]
const CAPTURE_TIMEOUT: Duration = Duration::from_secs(2);

/// 仅在创建它的 UI STA 线程上使用与释放的 `IStream` 包装。
///
/// 微软官方文档明确约定 WebView2 运行于 UI STA 线程且所有完成回调都在同一 UI
/// 线程派发（<https://learn.microsoft.com/en-us/microsoft-edge/webview2/concepts/threading-model>，
/// 见 "Thread safety" 节）；`webview2-com` 回调签名要求 `Send`，故用此包装满足
/// 类型约束，并额外记录创建线程 `origin_tid` 在回调读取前做运行时防线校验。
#[cfg(windows)]
struct StaStream {
    stream: windows62::Win32::System::Com::IStream,
    origin_tid: std::thread::ThreadId,
}

#[cfg(windows)]
// SAFETY: 见 `StaStream` 文档注释，构造、读取与析构均在 WebView2 UI STA 线程。
unsafe impl Send for StaStream {}

/// 异步捕获一次当前 WebView2 视口真实像素 PNG。
#[cfg(windows)]
pub async fn capture(window: &tauri::WebviewWindow) -> Result<Vec<u8>, String> {
    use std::sync::{Arc, Mutex};
    use tokio::sync::oneshot;
    use webview2_com::CapturePreviewCompletedHandler;
    use webview2_com::Microsoft::Web::WebView2::Win32::{
        ICoreWebView2, COREWEBVIEW2_CAPTURE_PREVIEW_IMAGE_FORMAT_PNG,
    };
    use windows62::Win32::Foundation::HGLOBAL;
    use windows62::Win32::System::Com::StructuredStorage::CreateStreamOnHGlobal;

    let t0 = std::time::Instant::now();
    let (tx, rx) = oneshot::channel::<Result<(Vec<u8>, u32, u32), String>>();
    let slot = Arc::new(Mutex::new(Some(tx)));
    let slot_dispatch = Arc::clone(&slot);

    window
        .with_webview(move |platform| {
            let core: ICoreWebView2 = match unsafe { platform.controller().CoreWebView2() } {
                Ok(c) => c,
                Err(e) => {
                    resolve_slot(&slot_dispatch, Err(format!("snapshot CoreWebView2: {e}")));
                    return;
                }
            };
            // SAFETY: 传空 HGLOBAL 由系统新建内存流，fDeleteOnRelease=true 随流析构释放。
            let stream = match unsafe { CreateStreamOnHGlobal(HGLOBAL::default(), true) } {
                Ok(s) => s,
                Err(e) => {
                    resolve_slot(
                        &slot_dispatch,
                        Err(format!("snapshot CreateStreamOnHGlobal: {e}")),
                    );
                    return;
                }
            };

            let stream_cb = StaStream {
                stream: std::clone::Clone::clone(&stream),
                origin_tid: std::thread::current().id(),
            };
            let slot_cb = Arc::clone(&slot_dispatch);
            let handler = CapturePreviewCompletedHandler::create(Box::new(move |hr| {
                let res = if std::thread::current().id() != stream_cb.origin_tid {
                    Err("snapshot callback invoked off UI STA thread".to_string())
                } else if hr.is_ok() {
                    read_stream_bytes(&stream_cb.stream).and_then(|bytes| {
                        let (w, h) = png_dimensions(&bytes)?;
                        Ok((bytes, w, h))
                    })
                } else {
                    Err(format!("snapshot CapturePreview HRESULT {hr:?}"))
                };
                resolve_slot(&slot_cb, res);
                Ok(())
            }));

            // SAFETY: core、stream 与 handler 均在同一 UI STA 线程上创建与传递；
            // CapturePreview 在调用期间 AddRef stream 与 handler，函数立即返回不阻塞。
            if let Err(e) = unsafe {
                core.CapturePreview(
                    COREWEBVIEW2_CAPTURE_PREVIEW_IMAGE_FORMAT_PNG,
                    &stream,
                    &handler,
                )
            } {
                resolve_slot(&slot_dispatch, Err(format!("snapshot CapturePreview: {e}")));
            }
        })
        .map_err(|e| format!("snapshot with_webview failed: {e}"))?;

    let (bytes, width, height) = tokio::time::timeout(CAPTURE_TIMEOUT, rx)
        .await
        .map_err(|_| "snapshot CapturePreview timeout".to_string())?
        .map_err(|_| "snapshot CapturePreview channel closed".to_string())??;

    let elapsed_ms = t0.elapsed().as_millis();
    bluelink_services::log_verbose(
        "ui",
        &format!(
            "[veil-snap] native ok ms={elapsed_ms} bytes={} px={width}x{height}",
            bytes.len()
        ),
    );
    Ok(bytes)
}

/// 非 Windows 平台：无 WebView2 CapturePreview，返回明确错误供前端降级到克隆遮罩。
#[cfg(not(windows))]
pub async fn capture(_window: &tauri::WebviewWindow) -> Result<Vec<u8>, String> {
    Err("snapshot capture is only supported on Windows".to_string())
}

#[cfg(any(windows, test))]
fn resolve_slot<T>(
    slot: &std::sync::Arc<std::sync::Mutex<Option<tokio::sync::oneshot::Sender<T>>>>,
    value: T,
) {
    let tx = slot.lock().unwrap_or_else(|e| e.into_inner()).take();
    if let Some(tx) = tx {
        let _ = tx.send(value);
    }
}

#[cfg(windows)]
fn read_stream_bytes(stream: &windows62::Win32::System::Com::IStream) -> Result<Vec<u8>, String> {
    use windows62::Win32::System::Com::StructuredStorage::GetHGlobalFromStream;
    use windows62::Win32::System::Com::{STATFLAG_NONAME, STATSTG};
    use windows62::Win32::System::Memory::{GlobalLock, GlobalSize, GlobalUnlock};

    let mut stat = STATSTG::default();
    // SAFETY: stream 刚由 CapturePreview 写完；STATFLAG_NONAME 不分配名称字符串。
    unsafe { stream.Stat(&mut stat, STATFLAG_NONAME) }
        .map_err(|e| format!("snapshot IStream::Stat: {e}"))?;
    let exact_len = usize::try_from(stat.cbSize)
        .map_err(|_| format!("snapshot stream too large: {}", stat.cbSize))?;
    if exact_len == 0 {
        return Err("snapshot stream is empty".to_string());
    }

    // SAFETY: stream 由 CreateStreamOnHGlobal 创建，可安全取其底层 HGLOBAL。
    let hglobal = unsafe { GetHGlobalFromStream(stream) }
        .map_err(|e| format!("snapshot GetHGlobalFromStream: {e}"))?;
    let alloc_size = unsafe { GlobalSize(hglobal) };
    let len = exact_len.min(alloc_size);
    if len == 0 {
        return Err("snapshot hglobal is empty".to_string());
    }

    // SAFETY: GlobalLock 返回非空指针时至少 alloc_size >= len 字节可读；立即拷贝后解锁。
    let ptr = unsafe { GlobalLock(hglobal) };
    if ptr.is_null() {
        return Err("snapshot GlobalLock failed".to_string());
    }
    let bytes = unsafe { std::slice::from_raw_parts(ptr.cast::<u8>(), len) }.to_vec();
    unsafe {
        let _ = GlobalUnlock(hglobal);
    }
    Ok(bytes)
}

/// 校验 PNG 头与 IHDR 非零宽高，避免把空流或截断数据传给前端。
#[cfg(any(windows, test))]
fn png_dimensions(bytes: &[u8]) -> Result<(u32, u32), String> {
    const SIG: &[u8; 8] = b"\x89PNG\r\n\x1a\n";
    if bytes.len() < 24 || bytes[0..8] != *SIG {
        return Err("snapshot is not a valid PNG".to_string());
    }
    let width = u32::from_be_bytes([bytes[16], bytes[17], bytes[18], bytes[19]]);
    let height = u32::from_be_bytes([bytes[20], bytes[21], bytes[22], bytes[23]]);
    if width == 0 || height == 0 {
        return Err("snapshot PNG has zero dimension".to_string());
    }
    Ok((width, height))
}

#[cfg(test)]
mod tests {
    use super::{png_dimensions, resolve_slot};
    use std::sync::{Arc, Mutex};

    #[test]
    fn png_dimensions_validates_header_and_size() {
        let mut buf = Vec::from(*b"\x89PNG\r\n\x1a\n");
        buf.extend_from_slice(&13u32.to_be_bytes());
        buf.extend_from_slice(b"IHDR");
        buf.extend_from_slice(&1920u32.to_be_bytes());
        buf.extend_from_slice(&1200u32.to_be_bytes());
        assert_eq!(png_dimensions(&buf), Ok((1920, 1200)));

        // 非 PNG / 截断 / 零宽高一律拒绝
        assert!(png_dimensions(b"not a png").is_err());
        assert!(png_dimensions(&buf[..16]).is_err());
        let mut zero = buf.clone();
        zero[16..20].copy_from_slice(&0u32.to_be_bytes());
        assert!(png_dimensions(&zero).is_err());
    }

    #[test]
    fn resolve_slot_is_idempotent() {
        let (tx, rx) = tokio::sync::oneshot::channel::<i32>();
        let slot = Arc::new(Mutex::new(Some(tx)));
        resolve_slot(&slot, 42);
        resolve_slot(&slot, 99);
        assert_eq!(rx.blocking_recv(), Ok(42));
    }
}
