//! 本地 API 服务：在 127.0.0.1:8321 开放 OpenAI 兼容接口，供本机其他软件调用。
//! 请求经 Node 网关出去（本机直连上游，或经已连接设备转发到对方配置的 AI），
//! 上游密钥只存在真正调用上游的一侧，永远不过蓝牙、也不经过本接口回传。
//! 只绑回环地址、不对外监听；设置里可另加本机访问密钥（Authorization: Bearer <密钥>）。

use bluelink_ai::RichMessage;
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
fn completion_body(
    model: &str,
    created: u64,
    outcome: &bluelink_services::AiOutcome,
    prompt_chars: usize,
) -> serde_json::Value {
    let completion_chars = outcome.text.chars().count();
    let mut message = serde_json::json!({"role": "assistant", "content": outcome.text});
    if let Some(tc) = &outcome.tool_calls {
        message["tool_calls"] = tc.clone();
    }
    serde_json::json!({
        "id": "chatcmpl-bluelink",
        "object": "chat.completion",
        "created": created,
        "model": model,
        "choices": [{
            "index": 0,
            "message": message,
            "finish_reason": final_finish_reason(outcome.finish_reason.as_deref(), outcome.tool_calls.as_ref())
        }],
        "usage": {
            "prompt_tokens": prompt_chars,
            "completion_tokens": completion_chars,
            "total_tokens": prompt_chars + completion_chars
        }
    })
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
        let prompt_chars: usize = msgs
            .iter()
            .map(|m| message_content_text(m.content.as_ref()).chars().count())
            .sum();
        let mut sink = |_: &str| {};
        return match node.gateway_chat(&msgs, &opts, &mut sink).await {
            Ok(outcome) => {
                respond_json(
                    sock,
                    200,
                    &completion_body(&model, created, &outcome, prompt_chars),
                )
                .await
            }
            Err(e) => respond_error(sock, 502, &e.to_string()).await,
        };
    }

    // 流式：网关增量经无界通道转出（try_send 不丢片），逐条写成 SSE 分块；
    // 完成时工具调用与真实结束原因经 Done 一并带回（QA 276）。
    let (tx, mut rx) = tokio::sync::mpsc::unbounded_channel::<StreamItem>();
    let n2 = node.clone();
    let msgs2 = msgs.clone();
    tokio::spawn(async move {
        let tx2 = tx.clone();
        let mut cb = move |d: &str| {
            let _ = tx2.send(StreamItem::Delta(d.to_string()));
        };
        match n2.gateway_chat(&msgs2, &opts, &mut cb).await {
            Ok(outcome) => {
                let _ = tx.send(StreamItem::Done {
                    tool_calls: outcome.tool_calls,
                    finish_reason: outcome.finish_reason,
                });
            }
            Err(e) => {
                let _ = tx.send(StreamItem::Failed(e.to_string()));
            }
        }
    });
    // 先探第一条：若立刻失败且还没发响应头，改回明确的 502 错误 JSON
    let mut item = rx.recv().await;
    if let Some(StreamItem::Failed(e)) = &item {
        let msg = e.clone();
        return respond_error(sock, 502, &msg).await;
    }
    sock.write_all(
        b"HTTP/1.1 200 OK\r\ncontent-type: text/event-stream\r\ncache-control: no-cache\r\ntransfer-encoding: chunked\r\nconnection: close\r\n\r\n",
    )
    .await?;
    let mut done: Option<(Option<serde_json::Value>, Option<String>)> = None;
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
            }) => {
                done = Some((tool_calls, finish_reason));
                break;
            }
            // 中途失败：直接收尾断开，好过让客户端假死等超时
            Some(StreamItem::Failed(_)) => break,
            None => break,
        }
        item = rx.recv().await;
    }
    // 工具调用整段随收尾发出（带 index 的 delta 分片），再发真实结束原因
    let (tool_calls, upstream_finish) = done.unwrap_or((None, None));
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
        }
    }

    #[test]
    fn 非流式出口回写结构化工具调用() {
        let calls = serde_json::json!([{
            "id": "call_1", "type": "function",
            "function": {"name": "echo", "arguments": "{\"text\":\"hi\"}"}
        }]);
        let out = 样本结果("", Some(calls.clone()), Some("tool_calls"));
        let body = completion_body("m", 1, &out, 4);
        let choice = &body["choices"][0];
        assert_eq!(choice["message"]["tool_calls"], calls);
        assert_eq!(choice["message"]["content"], "");
        assert_eq!(choice["finish_reason"], "tool_calls");
        // 上游没给结束原因时，有工具调用也兜底为 tool_calls（不许写 stop）
        let out = 样本结果("", Some(calls), None);
        let body = completion_body("m", 1, &out, 4);
        assert_eq!(body["choices"][0]["finish_reason"], "tool_calls");
    }

    #[test]
    fn 非流式纯聊天出口与旧版一致() {
        let out = 样本结果("你好", None, None);
        let body = completion_body("m", 1, &out, 2);
        let choice = &body["choices"][0];
        assert_eq!(choice["message"]["content"], "你好");
        assert!(choice["message"].get("tool_calls").is_none());
        assert_eq!(choice["finish_reason"], "stop");
        assert_eq!(body["usage"]["total_tokens"], 4);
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
}
