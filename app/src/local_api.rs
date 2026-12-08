//! 本地 API 服务：在 127.0.0.1:8321 开放 OpenAI 兼容接口，供本机其他软件调用。
//! 请求经 Node 网关出去（本机直连上游，或经已连接设备转发到对方配置的 AI），
//! 上游密钥只存在真正调用上游的一侧，永远不过蓝牙、也不经过本接口回传。
//! 只绑回环地址、不对外监听；设置里可另加本机访问密钥（Authorization: Bearer <密钥>）。

use bluelink_ai::{CancelToken, RichMessage};
use bluelink_services::Node;
use std::sync::Arc;
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::{TcpListener, TcpStream};

/// 本地接口端口（原型定版：http://127.0.0.1:8321/v1）。
pub const PORT: u16 = 8321;

/// 服务是否真正在监听（绑定成功后置位、任务结束清除）。
/// Tauri 的 JoinHandle 没有 is_finished，运行状态靠这个标志如实反映。
static RUNNING: std::sync::atomic::AtomicBool = std::sync::atomic::AtomicBool::new(false);

pub fn is_running() -> bool {
    RUNNING.load(std::sync::atomic::Ordering::Relaxed)
}

/// 上层 abort 任务时调用：被取消的任务来不及自己清标志，这里补上。
pub fn mark_stopped() {
    RUNNING.store(false, std::sync::atomic::Ordering::Relaxed);
}

/// 启动服务（返回任务句柄，上层持有以便按设置开关启停）。
/// 必须走 Tauri 的异步运行时：setup 阶段主线程上没有 Tokio 上下文，
/// 直接 tokio::spawn 会 panic（开启本地 API 后重启应用必崩，已实测）。
pub fn spawn(node: Arc<Node>) -> tauri::async_runtime::JoinHandle<()> {
    tauri::async_runtime::spawn(async move {
        let listener = match TcpListener::bind(("127.0.0.1", PORT)).await {
            Ok(l) => l,
            Err(e) => {
                bluelink_services::log_line(
                    "api",
                    &format!("本地 API 服务启动失败（端口 {PORT} 可能被占用）：{e}"),
                );
                return;
            }
        };
        RUNNING.store(true, std::sync::atomic::Ordering::Relaxed);
        while let Ok((sock, _)) = listener.accept().await {
            let n = node.clone();
            tokio::spawn(async move {
                let _ = handle(n, sock).await;
            });
        }
        RUNNING.store(false, std::sync::atomic::Ordering::Relaxed);
    })
}

fn find(hay: &[u8], needle: &[u8]) -> Option<usize> {
    hay.windows(needle.len()).position(|w| w == needle)
}

fn secs_now() -> u64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_secs())
        .unwrap_or(0)
}

fn status_text(code: u16) -> &'static str {
    match code {
        200 => "200 OK",
        400 => "400 Bad Request",
        401 => "401 Unauthorized",
        404 => "404 Not Found",
        413 => "413 Payload Too Large",
        502 => "502 Bad Gateway",
        _ => "500 Internal Server Error",
    }
}

async fn respond_json(
    sock: &mut TcpStream,
    code: u16,
    v: &serde_json::Value,
) -> std::io::Result<()> {
    let body = v.to_string();
    let head = format!(
        "HTTP/1.1 {}\r\ncontent-type: application/json\r\ncontent-length: {}\r\nconnection: close\r\n\r\n",
        status_text(code),
        body.len()
    );
    sock.write_all(head.as_bytes()).await?;
    sock.write_all(body.as_bytes()).await?;
    sock.flush().await
}

/// OpenAI 风格错误体：调用方软件能直接把 message 展示给用户。
async fn respond_error(sock: &mut TcpStream, code: u16, msg: &str) -> std::io::Result<()> {
    respond_json(
        sock,
        code,
        &serde_json::json!({"error": {"message": msg, "type": "bluelink_error"}}),
    )
    .await
}

/// 写一个 chunked 分块（SSE 的一条 data 事件）。
async fn write_sse(sock: &mut TcpStream, data: &str) -> std::io::Result<()> {
    let payload = format!("data: {data}\n\n");
    sock.write_all(format!("{:x}\r\n", payload.len()).as_bytes())
        .await?;
    sock.write_all(payload.as_bytes()).await?;
    sock.write_all(b"\r\n").await?;
    sock.flush().await
}

async fn handle(node: Arc<Node>, mut sock: TcpStream) -> std::io::Result<()> {
    // 读请求（头上限 64 KB、体上限 4 MB，本地接口足够）
    let mut buf: Vec<u8> = Vec::with_capacity(8192);
    let mut tmp = [0u8; 8192];
    let header_end = loop {
        let n = sock.read(&mut tmp).await?;
        if n == 0 {
            return Ok(());
        }
        buf.extend_from_slice(&tmp[..n]);
        if let Some(pos) = find(&buf, b"\r\n\r\n") {
            break pos + 4;
        }
        if buf.len() > 64 * 1024 {
            return Ok(());
        }
    };
    let head = String::from_utf8_lossy(&buf[..header_end]).to_string();
    let mut lines = head.lines();
    let first = lines.next().unwrap_or("");
    let mut parts = first.split_whitespace();
    let method = parts.next().unwrap_or("").to_string();
    let path = parts.next().unwrap_or("").to_string();
    let mut content_length = 0usize;
    let mut authorization = String::new();
    for line in lines {
        let Some((k, v)) = line.split_once(':') else {
            continue;
        };
        match k.trim().to_ascii_lowercase().as_str() {
            "content-length" => content_length = v.trim().parse().unwrap_or(0),
            "authorization" => authorization = v.trim().to_string(),
            _ => {}
        }
    }
    if content_length > 4 * 1024 * 1024 {
        return respond_error(&mut sock, 413, "请求体过大").await;
    }
    let mut body: Vec<u8> = buf.split_off(header_end);
    while body.len() < content_length {
        let n = sock.read(&mut tmp).await?;
        if n == 0 {
            break;
        }
        body.extend_from_slice(&tmp[..n]);
    }
    body.truncate(content_length);

    // 本机访问密钥：设置了才校验（留空 = 本机任何软件可调）
    let expect_key = node
        .storage
        .get_setting("local_api_key")
        .ok()
        .flatten()
        .unwrap_or_default();
    if !expect_key.is_empty() && authorization != format!("Bearer {expect_key}") {
        return respond_error(&mut sock, 401, "本地接口访问密钥不正确").await;
    }

    match (method.as_str(), path.as_str()) {
        ("GET", "/v1/models") => {
            let model = node.gateway_model().await;
            respond_json(
                &mut sock,
                200,
                &serde_json::json!({
                    "object": "list",
                    "data": [{"id": model, "object": "model", "owned_by": "bluelink"}]
                }),
            )
            .await
        }
        ("POST", "/v1/chat/completions") => chat_completions(node, &mut sock, &body).await,
        _ => respond_error(&mut sock, 404, "接口不存在").await,
    }
}

/// 取一条消息的文本内容：兼容 OpenAI 的两种形态——纯字符串，或分段数组
/// （[{type:"text",text:"…"},…]，TRAE 等编程工具发的是后者）。
/// 数组时拼接全部 text 段，非文本段（图片等）跳过；v2.6.1 前只认纯字符串，
/// 数组内容被解析成空字符串、空消息发到上游被 422 拒（真机实证）。
/// QA 280 起本地 API 不再按字符数编用量（此前的唯一生产调用点），
/// 本函数仅余单测守护解析口径，网关侧消息规范化在 ai 层。
#[allow(dead_code)]
fn message_content_text(content: Option<&serde_json::Value>) -> String {
    match content {
        Some(serde_json::Value::String(s)) => s.clone(),
        Some(serde_json::Value::Array(parts)) => {
            let mut out = String::new();
            for p in parts {
                match p {
                    serde_json::Value::String(s) => out.push_str(s),
                    v if v.get("type").and_then(|t| t.as_str()) == Some("text") => {
                        if let Some(t) = v.get("text").and_then(|t| t.as_str()) {
                            out.push_str(t);
                        }
                    }
                    _ => {}
                }
            }
            out
        }
        _ => String::new(),
    }
}

/// 从请求体提取可透传的生成参数（temperature / max_tokens / top_p）：
/// 只收数值合法的，其余忽略——调用方软件给什么尽量带给上游（经对端
/// 转发时随 AiProxy 请求一起带过去），不给就按执行侧配置走。
/// QA 276 起一并透传工具声明：tools 只收非空数组、tool_choice 收任意
/// 非 null 值，均原样下传（本机直连时进上游请求体）；不给则为 None，
/// 纯聊天请求与旧版完全一致。
fn gateway_options(v: &serde_json::Value) -> bluelink_services::AiCallOptions {
    let tools = v
        .get("tools")
        .cloned()
        .filter(|t| t.as_array().map(|a| !a.is_empty()).unwrap_or(false));
    // tool_choice 与 tools 绑定（评审 QA 276 二轮 #1）：没有工具声明时
    // 单独的 tool_choice 会让上游收到「无 tools 却有 tool_choice」的
    // 畸形请求体，必须一并丢弃
    let tool_choice = if tools.is_some() {
        v.get("tool_choice").cloned().filter(|t| !t.is_null())
    } else {
        None
    };
    bluelink_services::AiCallOptions {
        thinking: None,
        temperature: v
            .get("temperature")
            .and_then(|t| t.as_f64())
            .map(|t| t as f32)
            .filter(|t| (0.0..=2.0).contains(t)),
        max_tokens: v
            .get("max_tokens")
            .and_then(|t| t.as_u64())
            .and_then(|t| u32::try_from(t).ok())
            .filter(|t| *t > 0),
        top_p: v
            .get("top_p")
            .and_then(|t| t.as_f64())
            .map(|t| t as f32)
            .filter(|t| (0.0..=1.0).contains(t)),
        tools,
        tool_choice,
    }
}

/// 出口的结束原因（QA 276）：优先用上游原值；上游没给时按有无工具
/// 调用兜底——有调用为 "tool_calls"，纯聊天为 "stop"（旧版写死口径）。
fn final_finish_reason(upstream: Option<&str>, tool_calls: Option<&serde_json::Value>) -> String {
    if let Some(f) = upstream {
        return f.to_string();
    }
    if tool_calls.is_some() {
        "tool_calls".to_string()
    } else {
        "stop".to_string()
    }
}

/// 组装非流式响应体（纯函数，供单测断言）：有工具调用时按 OpenAI 规范
/// 在 message 里回写结构化 tool_calls；纯聊天时输出与旧版逐字段一致。
/// usage 只回上游真实值（QA 280）：上游没给时整个字段省略——旧版
/// 拿字符数现编（几个字算几个 token），调用方用量显示全错，不许再编。
fn completion_body(
    model: &str,
    created: u64,
    outcome: &bluelink_services::AiOutcome,
) -> serde_json::Value {
    let mut message = serde_json::json!({"role": "assistant", "content": outcome.text});
    if let Some(tc) = &outcome.tool_calls {
        message["tool_calls"] = tc.clone();
    }
    let mut body = serde_json::json!({
        "id": "chatcmpl-bluelink",
        "object": "chat.completion",
        "created": created,
        "model": model,
        "choices": [{
            "index": 0,
            "message": message,
            "finish_reason": final_finish_reason(outcome.finish_reason.as_deref(), outcome.tool_calls.as_ref())
        }]
    });
    if let Some(u) = &outcome.usage {
        body["usage"] = u.to_json();
    }
    body
}

/// 把拼好的 tool_calls 数组转成流式 delta 形态（纯函数）：OpenAI 流式
/// 规范要求每个分片带 index——整段带回的数组逐条补上序号即可，
/// arguments 已是完整字符串，调用方按一片收齐处理。
fn tool_calls_stream_delta(calls: &serde_json::Value) -> serde_json::Value {
    let Some(arr) = calls.as_array() else {
        return calls.clone();
    };
    let out: Vec<serde_json::Value> = arr
        .iter()
        .enumerate()
        .map(|(i, c)| {
            let mut c = c.clone();
            if let Some(obj) = c.as_object_mut() {
                obj.insert("index".to_string(), serde_json::json!(i));
            }
            c
        })
        .collect();
    serde_json::Value::Array(out)
}

/// 流式通道消息（QA 276）：正文增量之外，完成时把结构化工具调用与
/// 真实结束原因整段带回（出口再按流式规范发出）；失败单独一类，
/// 以便响应头未发时还能改回 502 错误体。
enum StreamItem {
    Delta(String),
    Done {
        tool_calls: Option<serde_json::Value>,
        finish_reason: Option<String>,
        /// 上游真实用量（QA 280）：出口按客户端 include_usage 决定
        /// 是否补发用量分片；没拿到真值时恒 None、不补发。
        usage: Option<bluelink_ai::AiUsage>,
    },
    Failed(String),
}

async fn chat_completions(
    node: Arc<Node>,
    sock: &mut TcpStream,
    body: &[u8],
) -> std::io::Result<()> {
    let v: serde_json::Value = match serde_json::from_slice(body) {
        Ok(v) => v,
        Err(_) => return respond_error(sock, 400, "请求不是有效 JSON").await,
    };
    let stream = v.get("stream").and_then(|s| s.as_bool()).unwrap_or(false);
    // 富消息解析（v2.6.2，#13）：content 原样、tool_calls/tool_call_id
    // 完整保留——旧版在这里就压平成纯文本，对端组装时工具调用历史
    // 必然残缺、被上游拒收（TRAE 长历史必 422 的第一现场）。
    let mut msgs: Vec<RichMessage> = Vec::new();
    if let Some(arr) = v.get("messages").and_then(|m| m.as_array()) {
        for m in arr {
            msgs.push(RichMessage {
                role: m
                    .get("role")
                    .and_then(|r| r.as_str())
                    .unwrap_or("user")
                    .to_string(),
                content: m.get("content").cloned(),
                tool_calls: m.get("tool_calls").cloned(),
                tool_call_id: m
                    .get("tool_call_id")
                    .and_then(|t| t.as_str())
                    .map(|t| t.to_string()),
                reasoning_content: m
                    .get("reasoning_content")
                    .and_then(|t| t.as_str())
                    .map(|t| t.to_string()),
            });
        }
    }
    if msgs.is_empty() {
        return respond_error(sock, 400, "messages 为空").await;
    }
    let opts = gateway_options(&v);
    bluelink_services::log_line(
        "api",
        &format!(
            "本地 API 请求：chat/completions（{} 条消息，流式={}）",
            msgs.len(),
            stream
        ),
    );
    let model = node.gateway_model().await;
    let created = secs_now();

    if !stream {
        let mut sink = |_: &str| {};
        // 断开哨兵（QA 277）：等待上游期间与「客户端是否还在」赛跑。
        // harness 点停止就是断开连接——没有哨兵时网关要等上游整段
        // 生成完才发现人已走了，生成白烧。断开后先触发取消让上游/
        // 宿主立刻停，再给在飞调用一个短窗口优雅收尾（转发路径靠
        // 它发取消帧、摘等待者），超时则随 future 丢弃强行结束。
        let cancel = CancelToken::new();
        let call = node.gateway_chat(&msgs, &opts, &mut sink, Some(cancel.clone()));
        tokio::pin!(call);
        tokio::select! {
            r = &mut call => {
                return match r {
                    Ok(outcome) => {
                        respond_json(sock, 200, &completion_body(&model, created, &outcome))
                            .await
                    }
                    Err(e) => respond_error(sock, 502, &e.to_string()).await,
                };
            }
            _ = wait_disconnect(sock) => {
                cancel.cancel();
                let _ = tokio::time::timeout(std::time::Duration::from_secs(2), &mut call).await;
                return Ok(());
            }
        }
    }

    // 流式：网关增量经无界通道转出（try_send 不丢片），逐条写成 SSE 分块；
    // 完成时工具调用与真实结束原因经 Done 一并带回（QA 276）。
    // 生产任务句柄必须保留（QA 277）：写循环因断连退出后要能立刻
    // 中止它——旧版 spawn 完就撒手，客户端走了它还把上游读完。
    let (tx, mut rx) = tokio::sync::mpsc::unbounded_channel::<StreamItem>();
    let n2 = node.clone();
    let msgs2 = msgs.clone();
    let cancel = CancelToken::new();
    let cancel2 = cancel.clone();
    let mut producer = tokio::spawn(async move {
        let tx2 = tx.clone();
        let mut cb = move |d: &str| {
            let _ = tx2.send(StreamItem::Delta(d.to_string()));
        };
        match n2.gateway_chat(&msgs2, &opts, &mut cb, Some(cancel2)).await {
            Ok(outcome) => {
                let _ = tx.send(StreamItem::Done {
                    tool_calls: outcome.tool_calls,
                    finish_reason: outcome.finish_reason,
                    usage: outcome.usage,
                });
            }
            Err(e) => {
                let _ = tx.send(StreamItem::Failed(e.to_string()));
            }
        }
    });
    // 客户端是否要求流式用量（QA 280）：OpenAI 规范是请求带
    // stream_options.include_usage 才在收尾补发用量分片；没要求
    // 就不发（网关内部仍向上游拿真值，只是不往外发）。
    let want_usage = v
        .pointer("/stream_options/include_usage")
        .and_then(|u| u.as_bool())
        .unwrap_or(false);
    let result = write_stream_response(sock, &mut rx, &model, created, want_usage).await;
    // 无论正常收尾还是写失败：协作取消 + 优雅期收尾（见
    // 收尾生产任务）——绝不许它在客户端离开后把上游生成读完。
    收尾生产任务(&mut producer, &mut rx, &cancel).await;
    result
}

/// 流式生产任务收尾（QA 277 + P01-4）：先协作取消（直连关上游
/// 连接、转发发取消帧），再在 2 秒优雅期内边等边排空通道——
/// 生产任务在令牌生效前还会惯性产出，无界通道没人收就会把这
/// 段增量全堆在内存里；生产任务结束后把通道残余一并排空，
/// 优雅期内仍不退则 abort 兜底。
async fn 收尾生产任务(
    producer: &mut tokio::task::JoinHandle<()>,
    rx: &mut tokio::sync::mpsc::UnboundedReceiver<StreamItem>,
    cancel: &CancelToken,
) {
    cancel.cancel();
    let 收尾 = async {
        loop {
            tokio::select! {
                _ = &mut *producer => break,
                item = rx.recv() => {
                    if item.is_none() {
                        // 发送端全关 = 生产任务已产完，直接等它结束
                        let _ = (&mut *producer).await;
                        break;
                    }
                }
            }
        }
    };
    if tokio::time::timeout(std::time::Duration::from_secs(2), 收尾)
        .await
        .is_err()
    {
        producer.abort();
    }
    // 发送端随生产任务结束全部关闭，try_recv 排到空为止、
    // 不会再有新数据。
    while rx.try_recv().is_ok() {}
}

/// 断开哨兵：盯着客户端套接字，对端关闭（读到 EOF）或出错即
/// 返回。用真读不用 peek（FF01-2）：peek 不消费数据，接收缓冲
/// 里只要躺着未读字节就永远挡住其后的 EOF——对端在请求后多发
/// 过任何字节再正常关闭，peek 哨兵会盯着那几个字节永久失明。
/// 请求体在此之前已读完、响应是 connection: close，后续字节
/// 无主，读掉排空无害；排空后 EOF 自然可见。
/// 已知口径（P01-3/FF01-3，留档）：对端半关闭（SHUT_WR、还留
/// 着读）同样呈现为 EOF、会被判为断开——读侧无法区分半关闭与
/// 全关闭，而全关闭正是哨兵必须抓的情形（上游静默期没有写、
/// 写失败兜底也无从触发），主流 HTTP 客户端亦不在请求后半
/// 关闭，维持 EOF 即断开的判定。
async fn wait_disconnect(sock: &TcpStream) {
    let mut buf = [0u8; 8192];
    loop {
        // 等可读（对端发数据或关闭都会醒来），再 try_read 排空
        if sock.readable().await.is_err() {
            return;
        }
        match sock.try_read(&mut buf) {
            Ok(0) => return,
            Ok(_) => {
                // 每轮排空后必须让步（P01-1）：对端持续灌数据时
                // readable/try_read 永远即时就绪，不让步的话本
                // future 在单次 poll 里无限自转，饿死同一 select
                // 里的网关调用——生成停不下来、取消也轮不到。
                tokio::task::yield_now().await;
            }
            Err(ref e) if e.kind() == std::io::ErrorKind::WouldBlock => {
                tokio::time::sleep(std::time::Duration::from_millis(50)).await;
            }
            Err(_) => return,
        }
    }
}

/// 同步探测单次排空上限（P01-1）：这是同步函数、无从让步，
/// 对端持续灌数据时无界排空会直接占死调用线程。超过上限即
/// 返回「未确认断开」——灌数据的对端本身还活着，未确认是
/// 诚实口径；残余字节留待下一轮探测继续排（断开后的 FIN
/// 终会被排到），真断开另有写失败兜底。
const 探测排空上限: usize = 64 * 1024;

/// 非阻塞探一次客户端是否已断开（FF01-2）：真读排空已到字节——
/// 读到 EOF 或出错即断开；排空后暂无数据（WouldBlock）说明对端
/// 还在。同样不用 peek（不消费、未读字节会永久挡住 EOF）。
/// 半关闭（SHUT_WR）的口径同 wait_disconnect 的留档说明。
fn 客户端已断开(sock: &TcpStream) -> bool {
    let mut buf = [0u8; 8192];
    let mut drained = 0usize;
    loop {
        match sock.try_read(&mut buf) {
            Ok(0) => return true,
            Ok(n) => {
                drained += n;
                if drained >= 探测排空上限 {
                    return false;
                }
            }
            Err(ref e) if e.kind() == std::io::ErrorKind::WouldBlock => return false,
            Err(_) => return true,
        }
    }
}

/// 收一条流式消息的结果：Item 是通道原样结果（None = 生产任务
/// 已结束、通道关闭）；Disconnected 是客户端已经断开。
enum RecvOutcome {
    Item(Option<StreamItem>),
    Disconnected,
}

/// 断开探测的节律（QA 277 + P01-2）。
const 探测间隔: std::time::Duration = std::time::Duration::from_millis(200);

/// 带断开盯哨地收一条（QA 277）：按节律探客户端是否还在（真读
/// 排空探 EOF/出错，见 客户端已断开）。只靠写失败发现断开会
/// 迟到——上游推理期可以长时间没有正文增量，写循环干等期间
/// 客户端走了也无从察觉，harness 点的停止就传不到生产任务
/// 手里。探测必须按时间节律穿插（P01-2）：只在 recv 超时分支
/// 里探的话，上游高频吐增量时 recv 每次即时返回、探测永远轮
/// 不到，断开只剩写失败兜底（滞后一到两次写）。上次探测时刻
/// 由调用方持有、跨多次收消息共享。
async fn recv_or_disconnect(
    sock: &TcpStream,
    rx: &mut tokio::sync::mpsc::UnboundedReceiver<StreamItem>,
    上次探测: &mut std::time::Instant,
) -> RecvOutcome {
    loop {
        if 上次探测.elapsed() >= 探测间隔 {
            *上次探测 = std::time::Instant::now();
            if 客户端已断开(sock) {
                return RecvOutcome::Disconnected;
            }
        }
        // 等到下一个探测时点为止：增量先到就先返回，时点先到
        // 就回环探测——两条路都不会漏掉节律。
        let 等待 = 探测间隔.saturating_sub(上次探测.elapsed());
        if let Ok(item) = tokio::time::timeout(等待, rx.recv()).await {
            return RecvOutcome::Item(item);
        }
    }
}

/// 流式响应写出（从 chat_completions 拆出，QA 277）：探第一条 →
/// 发响应头 → 逐条写 SSE → 收尾发出工具调用分片与真实结束原因。
/// 任一写失败或客户端断开即返回，调用方据此中止生产任务。
async fn write_stream_response(
    sock: &mut TcpStream,
    rx: &mut tokio::sync::mpsc::UnboundedReceiver<StreamItem>,
    model: &str,
    created: u64,
    want_usage: bool,
) -> std::io::Result<()> {
    // 先探第一条：若立刻失败且还没发响应头，改回明确的 502 错误 JSON
    let mut 上次探测 = std::time::Instant::now();
    let mut item = match recv_or_disconnect(sock, rx, &mut 上次探测).await {
        RecvOutcome::Item(i) => i,
        RecvOutcome::Disconnected => return Ok(()),
    };
    if let Some(StreamItem::Failed(e)) = &item {
        let msg = e.clone();
        return respond_error(sock, 502, &msg).await;
    }
    sock.write_all(
        b"HTTP/1.1 200 OK\r\ncontent-type: text/event-stream\r\ncache-control: no-cache\r\ntransfer-encoding: chunked\r\nconnection: close\r\n\r\n",
    )
    .await?;
    let mut done: Option<(
        Option<serde_json::Value>,
        Option<String>,
        Option<bluelink_ai::AiUsage>,
    )> = None;
    loop {
        match item {
            Some(StreamItem::Delta(delta)) => {
                let chunk = serde_json::json!({
                    "id": "chatcmpl-bluelink",
                    "object": "chat.completion.chunk",
                    "created": created,
                    "model": model,
                    "choices": [{"index": 0, "delta": {"content": delta}, "finish_reason": null}]
                });
                write_sse(sock, &chunk.to_string()).await?;
            }
            Some(StreamItem::Done {
                tool_calls,
                finish_reason,
                usage,
            }) => {
                done = Some((tool_calls, finish_reason, usage));
                break;
            }
            // 中途失败：直接收尾断开，好过让客户端假死等超时
            Some(StreamItem::Failed(_)) => break,
            None => break,
        }
        item = match recv_or_disconnect(sock, rx, &mut 上次探测).await {
            RecvOutcome::Item(i) => i,
            // 客户端已断开：不必再写收尾分块（写了也是失败），
            // 直接返回，调用方随即取消并中止生产任务
            RecvOutcome::Disconnected => return Ok(()),
        };
    }
    // 工具调用整段随收尾发出（带 index 的 delta 分片），再发真实结束原因
    let (tool_calls, upstream_finish, usage) = done.unwrap_or((None, None, None));
    if let Some(tc) = &tool_calls {
        let chunk = serde_json::json!({
            "id": "chatcmpl-bluelink",
            "object": "chat.completion.chunk",
            "created": created,
            "model": model,
            "choices": [{"index": 0, "delta": {"tool_calls": tool_calls_stream_delta(tc)}, "finish_reason": null}]
        });
        write_sse(sock, &chunk.to_string()).await?;
    }
    let fin = serde_json::json!({
        "id": "chatcmpl-bluelink",
        "object": "chat.completion.chunk",
        "created": created,
        "model": model,
        "choices": [{"index": 0, "delta": {}, "finish_reason": final_finish_reason(upstream_finish.as_deref(), tool_calls.as_ref())}]
    });
    write_sse(sock, &fin.to_string()).await?;
    // 用量分片（QA 280）：客户端要求了 include_usage 且真值在手时，
    // 按 OpenAI 规范在结束分片之后、[DONE] 之前补一个 choices 为空、
    // 只带 usage 的分片；没要求或没真值都不发（不编数）。
    if want_usage {
        if let Some(u) = &usage {
            let uchunk = serde_json::json!({
                "id": "chatcmpl-bluelink",
                "object": "chat.completion.chunk",
                "created": created,
                "model": model,
                "choices": [],
                "usage": u.to_json()
            });
            write_sse(sock, &uchunk.to_string()).await?;
        }
    }
    write_sse(sock, "[DONE]").await?;
    sock.write_all(b"0\r\n\r\n").await?;
    sock.flush().await
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn 内容解析兼容数组分段() {
        // 纯字符串（旧形态）
        let v = serde_json::json!("你好");
        assert_eq!(message_content_text(Some(&v)), "你好");
        // 数组分段（TRAE 等编程工具的形态）：text 段拼接、非文本段跳过
        let v = serde_json::json!([
            {"type": "text", "text": "帮我看看"},
            {"type": "image_url", "image_url": {"url": "data:..."}},
            {"type": "text", "text": "这段代码"}
        ]);
        assert_eq!(message_content_text(Some(&v)), "帮我看看这段代码");
        // 缺失/ null / 其它类型：空字符串（不 panic）
        assert_eq!(message_content_text(None), "");
        assert_eq!(message_content_text(Some(&serde_json::Value::Null)), "");
    }

    #[test]
    fn 网关参数只收合法数值() {
        let v = serde_json::json!({"temperature": 0.5, "max_tokens": 256, "top_p": 0.9});
        let o = gateway_options(&v);
        assert_eq!(o.temperature, Some(0.5));
        assert_eq!(o.max_tokens, Some(256));
        assert_eq!(o.top_p, Some(0.9));
        // 越界/缺失一律忽略，不把非法值带给上游
        let v = serde_json::json!({"temperature": 9.9, "max_tokens": 0, "top_p": "x"});
        let o = gateway_options(&v);
        assert_eq!(o.temperature, None);
        assert_eq!(o.max_tokens, None);
        assert_eq!(o.top_p, None);
    }

    #[test]
    fn 工具声明透传与过滤() {
        // 非空 tools 数组 + tool_choice 原样透传（QA 276）
        let tools = serde_json::json!([{"type": "function", "function": {"name": "echo"}}]);
        let v = serde_json::json!({"tools": tools, "tool_choice": "auto"});
        let o = gateway_options(&v);
        assert_eq!(o.tools, Some(tools));
        assert_eq!(o.tool_choice, Some(serde_json::json!("auto")));
        // 空数组 / null / 缺失一律不带（纯聊天请求与旧版一致）
        let v = serde_json::json!({"tools": [], "tool_choice": null});
        let o = gateway_options(&v);
        assert_eq!(o.tools, None);
        assert_eq!(o.tool_choice, None);
        // 评审二轮 #1：tools 为空/缺失时 tool_choice 必须一并丢弃
        let v = serde_json::json!({"tools": [], "tool_choice": "auto"});
        let o = gateway_options(&v);
        assert_eq!(o.tools, None);
        assert_eq!(o.tool_choice, None);
        let v = serde_json::json!({"tool_choice": "auto"});
        let o = gateway_options(&v);
        assert_eq!(o.tool_choice, None);
        let o = gateway_options(&serde_json::json!({}));
        assert_eq!(o.tools, None);
        assert_eq!(o.tool_choice, None);
    }

    fn 样本结果(
        text: &str,
        tool_calls: Option<serde_json::Value>,
        finish_reason: Option<&str>,
    ) -> bluelink_services::AiOutcome {
        bluelink_services::AiOutcome {
            text: text.to_string(),
            thinking_applied: None,
            tool_calls,
            finish_reason: finish_reason.map(|s| s.to_string()),
            usage: None,
        }
    }

    #[test]
    fn 非流式出口回写结构化工具调用() {
        let calls = serde_json::json!([{
            "id": "call_1", "type": "function",
            "function": {"name": "echo", "arguments": "{\"text\":\"hi\"}"}
        }]);
        let out = 样本结果("", Some(calls.clone()), Some("tool_calls"));
        let body = completion_body("m", 1, &out);
        let choice = &body["choices"][0];
        assert_eq!(choice["message"]["tool_calls"], calls);
        assert_eq!(choice["message"]["content"], "");
        assert_eq!(choice["finish_reason"], "tool_calls");
        // 上游没给结束原因时，有工具调用也兜底为 tool_calls（不许写 stop）
        let out = 样本结果("", Some(calls), None);
        let body = completion_body("m", 1, &out);
        assert_eq!(body["choices"][0]["finish_reason"], "tool_calls");
    }

    #[test]
    fn 非流式纯聊天出口与旧版一致() {
        let out = 样本结果("你好", None, None);
        let body = completion_body("m", 1, &out);
        let choice = &body["choices"][0];
        assert_eq!(choice["message"]["content"], "你好");
        assert!(choice["message"].get("tool_calls").is_none());
        assert_eq!(choice["finish_reason"], "stop");
        // 没拿到上游真值时 usage 整个省略（QA 280）：旧版在此按
        // 字符数现编 total=4，正是 harness 用量显示全错的根源
        assert!(body.get("usage").is_none());
    }

    /// QA 280：非流式出口的 usage 必须是上游真值逐项原样，不是字符数。
    #[test]
    fn 非流式出口回上游真实用量() {
        let mut out = 样本结果("你好世界", None, Some("stop"));
        out.usage = Some(bluelink_ai::AiUsage {
            prompt_tokens: 123,
            completion_tokens: 45,
            total_tokens: 168,
        });
        let body = completion_body("m", 1, &out);
        assert_eq!(body["usage"]["prompt_tokens"], 123);
        assert_eq!(body["usage"]["completion_tokens"], 45);
        assert_eq!(body["usage"]["total_tokens"], 168);
    }

    #[test]
    fn 流式工具调用delta补序号() {
        let calls = serde_json::json!([
            {"id": "call_1", "type": "function", "function": {"name": "echo", "arguments": "{}"}},
            {"id": "call_2", "type": "function", "function": {"name": "read", "arguments": "{}"}}
        ]);
        let delta = tool_calls_stream_delta(&calls);
        assert_eq!(delta[0]["index"], 0);
        assert_eq!(delta[1]["index"], 1);
        assert_eq!(delta[0]["function"]["name"], "echo");
        // 结束原因兜底口径与非流式一致
        assert_eq!(final_finish_reason(None, Some(&calls)), "tool_calls");
        assert_eq!(final_finish_reason(None, None), "stop");
        assert_eq!(final_finish_reason(Some("length"), Some(&calls)), "length");
    }

    // ---- QA 277：本地 API 客户端断开必须真中止上游生成 ----

    #[derive(Default)]
    struct 慢桩状态 {
        首片已发: bool,
        客户端已断开: bool,
    }

    /// 慢桩上游：回第一片 SSE 后停住，等客户端（AiClient）关闭连接。
    fn 慢桩上游() -> (String, std::sync::Arc<std::sync::Mutex<慢桩状态>>) {
        use std::io::{Read, Write};
        let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let port = listener.local_addr().unwrap().port();
        let state = std::sync::Arc::new(std::sync::Mutex::new(慢桩状态::default()));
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
            // 只认真 EOF（P02-3）：读超时等错误不是断开证据，
            // unwrap_or(0) 会把错误也当成 0 字节误置位。
            if matches!(sock.read(&mut byte), Ok(0)) {
                st.lock().unwrap().客户端已断开 = true;
            }
        });
        (format!("http://127.0.0.1:{port}"), state)
    }

    /// 延迟桩状态：网关把上游连接关掉（取消并丢弃 AiClient
    /// future）时，桩在等响应期间读到 EOF 即置位（FF02-1：非流式
    /// 断开测试也要有与流式同等的「上游真被关闭」证据）。
    #[derive(Default)]
    struct 延迟桩状态 {
        客户端已断开: bool,
    }

    /// 延迟桩：收下请求后迟迟不回（非流式哨兵测试用）。先以
    /// 10 秒读超时等上游连接关闭——等到 EOF 就记一笔收尾；没
    /// 等到才睡满 30 秒回正常 JSON，保持原延迟语义。
    fn 延迟桩上游() -> (String, Arc<std::sync::Mutex<延迟桩状态>>) {
        use std::io::{Read, Write};
        let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let port = listener.local_addr().unwrap().port();
        let state = Arc::new(std::sync::Mutex::new(延迟桩状态::default()));
        let st = state.clone();
        std::thread::spawn(move || {
            let Ok((mut sock, _)) = listener.accept() else {
                return;
            };
            // 先把请求读全（P02-1）：只读一次时 TCP 分段的残留
            // 字节会留在缓冲里，后面的 1 字节 EOF 探测会读到残
            // 留、误判未断开而白睡满 20 秒，测试假失败。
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
            let _ = sock.set_read_timeout(Some(std::time::Duration::from_secs(10)));
            let mut byte = [0u8; 1];
            if matches!(sock.read(&mut byte), Ok(0)) {
                st.lock().unwrap().客户端已断开 = true;
                return;
            }
            std::thread::sleep(std::time::Duration::from_secs(20));
            let body = r#"{"choices":[{"message":{"role":"assistant","content":"迟到"},"finish_reason":"stop"}]}"#;
            let resp = format!(
                "HTTP/1.1 200 OK\r\ncontent-type: application/json\r\ncontent-length: {}\r\nconnection: close\r\n\r\n{body}",
                body.len()
            );
            let _ = sock.write_all(resp.as_bytes());
            let _ = sock.flush();
        });
        (format!("http://127.0.0.1:{port}"), state)
    }

    async fn 桩节点(地址: String, 流式: bool, 区分: &str) -> Arc<Node> {
        let base =
            std::env::temp_dir().join(format!("bl-qa277-api-{}-{}", 区分, std::process::id()));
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

    async fn 套接字对() -> (TcpStream, TcpStream) {
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let client = TcpStream::connect(addr).await.unwrap();
        let (server, _) = listener.accept().await.unwrap();
        (client, server)
    }

    /// 流式：客户端收到第一块后断开——处理必须迅速收尾，且桩上游
    /// 观察到 AiClient 连接被关闭（生成真被中止，不再白烧）。
    /// 旧版此处生产任务与断开脱钩，要等桩 10 秒超时才散场。
    #[tokio::test]
    async fn 流式断开后中止上游生成() {
        let (addr, stub) = 慢桩上游();
        let node = 桩节点(addr, true, "流式断开").await;
        let (mut client, mut server) = 套接字对().await;
        let body: Vec<u8> =
            r#"{"stream":true,"messages":[{"role":"user","content":"讲个长故事"}]}"#
                .as_bytes()
                .to_vec();
        let task = tokio::spawn(async move { chat_completions(node, &mut server, &body).await });
        // 读到第一条 SSE 数据为止
        let mut got: Vec<u8> = Vec::new();
        let mut buf = [0u8; 4096];
        let deadline = std::time::Instant::now() + std::time::Duration::from_secs(5);
        while !got.windows(5).any(|w| w == b"data:") {
            assert!(std::time::Instant::now() < deadline, "5 秒内应收到首块 SSE");
            let n = tokio::time::timeout(std::time::Duration::from_secs(5), client.read(&mut buf))
                .await
                .expect("读应及时")
                .expect("读不应失败");
            assert!(n > 0, "连接不应提前关闭");
            got.extend_from_slice(&buf[..n]);
        }
        drop(client);
        let _ = tokio::time::timeout(std::time::Duration::from_secs(5), task)
            .await
            .expect("断开后 5 秒内处理必须收尾")
            .expect("任务不应 panic");
        // 上游连接必须被真关闭：桩在 5 秒内读到 EOF
        let deadline = std::time::Instant::now() + std::time::Duration::from_secs(5);
        while !stub.lock().unwrap().客户端已断开 {
            assert!(
                std::time::Instant::now() < deadline,
                "断开后上游连接应被关闭（桩未读到 EOF）"
            );
            tokio::time::sleep(std::time::Duration::from_millis(50)).await;
        }
    }

    /// 非流式：上游 30 秒才回，客户端 300ms 后断开——哨兵必须让
    /// 处理在数秒内收尾，不许等上游整段生成完；且上游连接必须
    /// 被真关闭（FF02-1：与流式测试同等证据力，不只看本地快返）。
    #[tokio::test]
    async fn 非流式断开后立即收尾() {
        let (addr, stub) = 延迟桩上游();
        let node = 桩节点(addr, false, "非流式断开").await;
        let (client, mut server) = 套接字对().await;
        let body: Vec<u8> = r#"{"messages":[{"role":"user","content":"在吗"}]}"#
            .as_bytes()
            .to_vec();
        let task = tokio::spawn(async move { chat_completions(node, &mut server, &body).await });
        tokio::time::sleep(std::time::Duration::from_millis(300)).await;
        drop(client);
        let started = std::time::Instant::now();
        let _ = tokio::time::timeout(std::time::Duration::from_secs(6), task)
            .await
            .expect("哨兵应在 6 秒内收尾（不许等上游 30 秒）")
            .expect("任务不应 panic");
        assert!(started.elapsed() < std::time::Duration::from_secs(6));
        // 上游连接必须被真关闭：桩在 5 秒内读到 EOF
        let deadline = std::time::Instant::now() + std::time::Duration::from_secs(5);
        while !stub.lock().unwrap().客户端已断开 {
            assert!(
                std::time::Instant::now() < deadline,
                "断开后上游连接应被关闭（桩未读到 EOF）"
            );
            tokio::time::sleep(std::time::Duration::from_millis(50)).await;
        }
    }

    /// FF01-2 回归：客户端在请求之后又多发了字节（落在服务端
    /// 接收缓冲、无人消费）再关闭连接——FIN 跟在这几个字节后面。
    /// 旧 peek 哨兵不消费数据、会被这几个字节永久挡住 EOF；真读
    /// 排空的哨兵必须照常收尾，上游连接同样被关闭。
    #[tokio::test]
    async fn 非流式带未读字节断开也能收尾() {
        let (addr, stub) = 延迟桩上游();
        let node = 桩节点(addr, false, "非流式未读字节").await;
        let (mut client, mut server) = 套接字对().await;
        let body: Vec<u8> = r#"{"messages":[{"role":"user","content":"在吗"}]}"#
            .as_bytes()
            .to_vec();
        let task = tokio::spawn(async move { chat_completions(node, &mut server, &body).await });
        tokio::time::sleep(std::time::Duration::from_millis(300)).await;
        client.write_all(b"junk").await.expect("塞字节应成功");
        drop(client);
        let _ = tokio::time::timeout(std::time::Duration::from_secs(6), task)
            .await
            .expect("带未读字节断开也应在 6 秒内收尾")
            .expect("任务不应 panic");
        let deadline = std::time::Instant::now() + std::time::Duration::from_secs(5);
        while !stub.lock().unwrap().客户端已断开 {
            assert!(
                std::time::Instant::now() < deadline,
                "断开后上游连接应被关闭（桩未读到 EOF）"
            );
            tokio::time::sleep(std::time::Duration::from_millis(50)).await;
        }
    }

    /// P01-1 回归：客户端在请求后持续灌数据（协议外行为，如失控
    /// 的 harness）。旧哨兵的排空循环在单次 poll 内无界自旋，
    /// 饿死同一 select 里的网关调用——处理永不收尾、上游永不
    /// 中止（本测试在旧版上会超时失败而非挂死：多线程运行时
    /// 保证测试本体还能跑到断言）。修复后哨兵每轮排空都让步，
    /// 客户端真关闭后照常收尾、上游连接被真关闭。
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn 非流式灌数据不饿死网关调用() {
        let (addr, stub) = 延迟桩上游();
        let node = 桩节点(addr, false, "灌数据").await;
        // 套接字对用 std 搭：客户端要留在测试手里持续灌数据
        let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let 本地 = listener.local_addr().unwrap();
        let client_std = std::net::TcpStream::connect(本地).unwrap();
        let (server_std, _) = listener.accept().unwrap();
        server_std.set_nonblocking(true).unwrap();
        let mut server = TcpStream::from_std(server_std).unwrap();
        let body: Vec<u8> = r#"{"messages":[{"role":"user","content":"在吗"}]}"#
            .as_bytes()
            .to_vec();
        let task = tokio::spawn(async move { chat_completions(node, &mut server, &body).await });
        // 灌数据线程：以最快速度往服务端接收缓冲里塞字节
        let stop = std::sync::Arc::new(std::sync::atomic::AtomicBool::new(false));
        let stop2 = stop.clone();
        let mut flood_sock = client_std.try_clone().unwrap();
        let flood = std::thread::spawn(move || {
            use std::io::Write;
            while !stop2.load(std::sync::atomic::Ordering::Relaxed) {
                if flood_sock.write_all(b"junk").is_err() {
                    break;
                }
            }
        });
        tokio::time::sleep(std::time::Duration::from_millis(800)).await;
        stop.store(true, std::sync::atomic::Ordering::Relaxed);
        let _ = flood.join();
        drop(client_std);
        let _ = tokio::time::timeout(std::time::Duration::from_secs(6), task)
            .await
            .expect("灌数据停止并断开后 6 秒内必须收尾（旧版自旋饿死、永不收尾）")
            .expect("任务不应 panic");
        let deadline = std::time::Instant::now() + std::time::Duration::from_secs(5);
        while !stub.lock().unwrap().客户端已断开 {
            assert!(
                std::time::Instant::now() < deadline,
                "断开后上游连接应被关闭（桩未读到 EOF）"
            );
            tokio::time::sleep(std::time::Duration::from_millis(50)).await;
        }
    }

    /// P01-1 回归（同步版）：客户端已断开是同步函数，旧版在对端
    /// 持续灌数据时无界自转、直接占死调用线程。修复后单次排空
    /// 有上限：灌再多也只排一段就返回「未确认断开」。
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn 同步探测灌数据有界() {
        let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let 本地 = listener.local_addr().unwrap();
        let client_std = std::net::TcpStream::connect(本地).unwrap();
        let (server_std, _) = listener.accept().unwrap();
        server_std.set_nonblocking(true).unwrap();
        let server = TcpStream::from_std(server_std).unwrap();
        let stop = std::sync::Arc::new(std::sync::atomic::AtomicBool::new(false));
        let stop2 = stop.clone();
        let mut flood_sock = client_std.try_clone().unwrap();
        let flood = std::thread::spawn(move || {
            use std::io::Write;
            while !stop2.load(std::sync::atomic::Ordering::Relaxed) {
                if flood_sock.write_all(b"junk").is_err() {
                    break;
                }
            }
        });
        let probe = tokio::spawn(async move { 客户端已断开(&server) });
        let r = tokio::time::timeout(std::time::Duration::from_secs(3), probe).await;
        stop.store(true, std::sync::atomic::Ordering::Relaxed);
        let _ = flood.join();
        drop(client_std);
        let probed = r
            .expect("灌数据时同步探测必须在 3 秒内返回（旧版无界自旋）")
            .expect("探测任务不应 panic");
        assert!(!probed, "灌数据中（对端还活着）不应误判断开");
    }

    /// P01-2 回归：上游高频吐增量时 recv 每次即时返回，旧版只在
    /// 200ms 超时分支做的断开探测永远轮不到——客户端已断开也
    /// 只能等写失败才发现。修复后探测按节律穿插：增量再密，
    /// 断开也应在一个节律量级内被判出（本测试不写套接字，
    /// 写失败兜底无从触发，判出只能来自探测本身）。
    #[tokio::test]
    async fn 高频增量下断开探测照常触发() {
        let (tx, mut rx) = tokio::sync::mpsc::unbounded_channel::<StreamItem>();
        let (client, server) = 套接字对().await;
        let producer = tokio::spawn(async move {
            loop {
                if tx.send(StreamItem::Delta("片".into())).is_err() {
                    break;
                }
                tokio::time::sleep(std::time::Duration::from_millis(10)).await;
            }
        });
        drop(client);
        let mut 上次探测 = std::time::Instant::now();
        let started = std::time::Instant::now();
        loop {
            match recv_or_disconnect(&server, &mut rx, &mut 上次探测).await {
                RecvOutcome::Disconnected => break,
                RecvOutcome::Item(_) => {
                    assert!(
                        started.elapsed() < std::time::Duration::from_secs(2),
                        "高频增量下断开应在 2 秒内被探测到，而不是只等写失败"
                    );
                }
            }
        }
        producer.abort();
    }

    /// P01-4 回归：收尾优雅期内生产任务惯性产出的增量必须被
    /// 边等边排空，收尾结束时通道里不许留积压。
    #[tokio::test]
    async fn 流式收尾排空通道() {
        let (tx, mut rx) = tokio::sync::mpsc::unbounded_channel::<StreamItem>();
        let cancel = CancelToken::new();
        let 令牌 = cancel.clone();
        let mut producer = tokio::spawn(async move {
            // 取消后仍惯性产出一批才停（模拟令牌生效延迟）
            let mut sent = 0usize;
            loop {
                if tx.send(StreamItem::Delta("x".into())).is_err() {
                    break;
                }
                sent += 1;
                if 令牌.is_cancelled() && sent > 200 {
                    break;
                }
                if sent > 1_000_000 {
                    break;
                }
                tokio::task::yield_now().await;
            }
        });
        // 先收一条，模拟写循环已经开工
        assert!(rx.recv().await.is_some());
        let started = std::time::Instant::now();
        收尾生产任务(&mut producer, &mut rx, &cancel).await;
        assert!(
            started.elapsed() < std::time::Duration::from_secs(3),
            "收尾应在优雅期内完成"
        );
        assert!(rx.try_recv().is_err(), "收尾后通道必须排空，不留积压");
    }

    /// QA 280 用量桩：读全请求后回带已知 usage 的固定 SSE
    /// （内容分片 + 结束分片 + choices 为空的 usage 分片）。
    fn 用量桩上游() -> String {
        use std::io::{Read, Write};
        let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let port = listener.local_addr().unwrap().port();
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
            let sse = concat!(
                "data: {\"choices\":[{\"delta\":{\"content\":\"你好\"},\"finish_reason\":null}]}\n\n",
                "data: {\"choices\":[{\"delta\":{},\"finish_reason\":\"stop\"}]}\n\n",
                "data: {\"choices\":[],\"usage\":{\"prompt_tokens\":432,\"completion_tokens\":21,\"total_tokens\":453}}\n\n",
                "data: [DONE]\n\n"
            );
            let resp = format!(
                "HTTP/1.1 200 OK\r\ncontent-type: text/event-stream\r\ncontent-length: {}\r\nconnection: close\r\n\r\n{sse}",
                sse.len()
            );
            let _ = sock.write_all(resp.as_bytes());
            let _ = sock.flush();
        });
        format!("http://127.0.0.1:{port}")
    }

    /// 跑一轮流式请求并收全响应原文（连接关闭即收完）。
    async fn 跑流式请求(请求体: &str, 区分: &str) -> String {
        let node = 桩节点(用量桩上游(), true, 区分).await;
        let (mut client, mut server) = 套接字对().await;
        let body: Vec<u8> = 请求体.as_bytes().to_vec();
        let task = tokio::spawn(async move { chat_completions(node, &mut server, &body).await });
        let mut got: Vec<u8> = Vec::new();
        let mut buf = [0u8; 4096];
        loop {
            match tokio::time::timeout(std::time::Duration::from_secs(5), client.read(&mut buf))
                .await
            {
                Ok(Ok(0)) => break,
                Ok(Ok(n)) => got.extend_from_slice(&buf[..n]),
                Ok(Err(_)) => break,
                Err(_) => panic!("5 秒内应收完流式响应"),
            }
        }
        let _ = tokio::time::timeout(std::time::Duration::from_secs(5), task)
            .await
            .expect("处理应收尾")
            .expect("任务不应 panic");
        String::from_utf8_lossy(&got).to_string()
    }

    /// QA 280：客户端带 include_usage 时，收尾必须补发 choices
    /// 为空、带真实 usage 的分片，且排在收尾 finish 分片之后、
    /// [DONE] 之前，数值逐项与上游一致（harness 的用量显示就
    /// 读这一片）。
    #[tokio::test]
    async fn 流式带include_usage补发真实用量分片() {
        let resp = 跑流式请求(
            r#"{"stream":true,"stream_options":{"include_usage":true},"messages":[{"role":"user","content":"在吗"}]}"#,
            "用量开",
        )
        .await;
        let upos = resp.find("\"usage\"").expect("应补发用量分片");
        let dpos = resp.find("[DONE]").expect("应有 [DONE]");
        let fpos = resp
            .find("\"finish_reason\":\"stop\"")
            .expect("应有收尾 finish 分片");
        assert!(fpos < upos, "用量分片必须在收尾 finish 分片之后");
        assert!(upos < dpos, "用量分片必须在 [DONE] 之前");
        assert!(resp.contains("\"choices\":[]"), "用量分片 choices 应为空");
        assert!(resp.contains("\"prompt_tokens\":432"));
        assert!(resp.contains("\"completion_tokens\":21"));
        assert!(resp.contains("\"total_tokens\":453"));
    }

    /// QA 280：客户端没要求 include_usage 时不许补发用量分片
    /// （OpenAI 规范口径；网关内部照常向上游拿真值，只是不外发）。
    #[tokio::test]
    async fn 流式未要求include_usage不发用量分片() {
        let resp = 跑流式请求(
            r#"{"stream":true,"messages":[{"role":"user","content":"在吗"}]}"#,
            "用量关",
        )
        .await;
        assert!(resp.contains("[DONE]"));
        assert!(!resp.contains("\"usage\""), "未要求时不应出现 usage");
    }
}
