use super::*;
use std::io::{Read, Write};

/// 本地桩上游：随机端口收一次请求（记录请求体），按给定正文回一次。
fn 桩上游(响应正文: String, 内容类型: &str) -> (String, Arc<std::sync::Mutex<String>>) {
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
    let resp =
        r#"{"choices":[{"message":{"role":"assistant","content":"你好"},"finish_reason":"stop"}]}"#;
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

/// 零延迟自适应合帧：同类型相邻增量合并、遇异类严格保序、空片不抢 meta。
#[tokio::test]
async fn 转发合帧保序且跳过空片() {
    let (tx, mut rx) = tokio::sync::mpsc::unbounded_channel::<HostFwd>();
    tx.send(HostFwd::Reasoning(String::new())).unwrap();
    tx.send(HostFwd::Meta {
        id: Some("resp-1".into()),
        model: Some("m1".into()),
        system_fingerprint: None,
    })
    .unwrap();
    tx.send(HostFwd::Reasoning("思".into())).unwrap();
    tx.send(HostFwd::Text(String::new())).unwrap();
    tx.send(HostFwd::Reasoning("考".into())).unwrap();
    tx.send(HostFwd::Text("你".into())).unwrap();
    tx.send(HostFwd::Reasoning(String::new())).unwrap();
    tx.send(HostFwd::Text("好".into())).unwrap();
    tx.send(HostFwd::Reasoning("!".into())).unwrap();
    drop(tx);

    let mut pending_meta = None;
    let mut carry = None;
    let c1 = recv_coalesced_host_fwd(&mut rx, &mut carry, &mut pending_meta, || true)
        .await
        .expect("首块应为思考");
    assert_eq!(c1.reasoning.as_deref(), Some("思考"));
    assert_eq!(c1.delta, "");
    assert_eq!(
        c1.meta,
        Some((Some("resp-1".into()), Some("m1".into()), None))
    );

    let c2 = recv_coalesced_host_fwd(&mut rx, &mut carry, &mut pending_meta, || true)
        .await
        .expect("次块应为正文");
    assert_eq!(c2.delta, "你好");
    assert_eq!(c2.reasoning, None);
    assert_eq!(c2.meta, None);

    let c3 = recv_coalesced_host_fwd(&mut rx, &mut carry, &mut pending_meta, || true)
        .await
        .expect("末块应为思考");
    assert_eq!(c3.reasoning.as_deref(), Some("!"));
    assert!(
        recv_coalesced_host_fwd(&mut rx, &mut carry, &mut pending_meta, || true)
            .await
            .is_none()
    );

    // 空闲态（无空中滞留）：跳过空片、保持逐片直发且不合并同类型增量
    let (tx2, mut rx2) = tokio::sync::mpsc::unbounded_channel::<HostFwd>();
    tx2.send(HostFwd::Reasoning(String::new())).unwrap();
    tx2.send(HostFwd::Reasoning("先想".into())).unwrap();
    tx2.send(HostFwd::Reasoning("再想".into())).unwrap();
    drop(tx2);

    let mut pending_meta2 = None;
    let mut carry2 = None;
    let r1 = recv_coalesced_host_fwd(&mut rx2, &mut carry2, &mut pending_meta2, || false)
        .await
        .expect("空闲态首块应为先想");
    assert_eq!(r1.reasoning.as_deref(), Some("先想"));
    let r2 = recv_coalesced_host_fwd(&mut rx2, &mut carry2, &mut pending_meta2, || false)
        .await
        .expect("空闲态次块应为再想");
    assert_eq!(r2.reasoning.as_deref(), Some("再想"));
    assert!(
        recv_coalesced_host_fwd(&mut rx2, &mut carry2, &mut pending_meta2, || false)
            .await
            .is_none()
    );

    // 拥塞态硬上限：3000 + 2000 字节不合并越界，拆为 3000 与 2000 两帧发出；
    // 单片自身 5000 字节（首片即超限）则原样完整放出且不卡死。
    let (tx3, mut rx3) = tokio::sync::mpsc::unbounded_channel::<HostFwd>();
    tx3.send(HostFwd::Text("a".repeat(3000))).unwrap();
    tx3.send(HostFwd::Text("b".repeat(2000))).unwrap();
    tx3.send(HostFwd::Text("c".repeat(5000))).unwrap();
    drop(tx3);

    let mut pending_meta3 = None;
    let mut carry3 = None;
    let h1 = recv_coalesced_host_fwd(&mut rx3, &mut carry3, &mut pending_meta3, || true)
        .await
        .expect("首帧应为 3000 字节");
    assert_eq!(h1.delta.len(), 3000);
    assert!(h1.delta.bytes().all(|b| b == b'a'));
    let h2 = recv_coalesced_host_fwd(&mut rx3, &mut carry3, &mut pending_meta3, || true)
        .await
        .expect("次帧应为 carry 留下的 2000 字节");
    assert_eq!(h2.delta.len(), 2000);
    assert!(h2.delta.bytes().all(|b| b == b'b'));
    let h3 = recv_coalesced_host_fwd(&mut rx3, &mut carry3, &mut pending_meta3, || true)
        .await
        .expect("末帧应原样放出 5000 字节单片");
    assert_eq!(h3.delta.len(), 5000);
    assert!(h3.delta.bytes().all(|b| b == b'c'));
    assert!(
        recv_coalesced_host_fwd(&mut rx3, &mut carry3, &mut pending_meta3, || true)
            .await
            .is_none()
    );
}

/// 宿主端总接纳上限保护：在跑 + 排队满 64 路时收到 AiProxyRequest 回标准 503 + Retry-After。
#[tokio::test]
async fn 转发并发满时礼貌拒绝() {
    let base = std::env::temp_dir().join(format!("bl-proxy-cap-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&base);
    let node = Node::new(&base, "宿主").expect("建节点");
    // 占满全部总接纳许可（执行 + 排队）
    let mut permits = Vec::new();
    for _ in 0..PROXY_HOST_MAX_INFLIGHT {
        permits.push(
            node.proxy_host_inflight_sem
                .clone()
                .try_acquire_owned()
                .unwrap(),
        );
    }
    let (host_conn, peer_conn) = bluelink_transport::loopback_pair();
    let session = Arc::new(PeerSession {
        conn: Arc::new(host_conn),
        peer: Device {
            device_id: "peer-1".into(),
            name: "对端".into(),
            code: "123456".into(),
            last_seen: 0,
        },
        conversation_id: "conv-1".into(),
        last_inbound_ms: std::sync::atomic::AtomicU64::new(0),
        peer_goodbye: std::sync::atomic::AtomicBool::new(false),
        peer_app_version: String::new(),
        peer_relay_update: false,
        peer_relay_update_v2: false,
    });
    let req = Frame::Control(Control::AiProxyRequest {
        request_id: "req-cap".into(),
        messages: vec![serde_json::json!({"role": "user", "content": "hi"})],
        model: None,
        thinking: None,
        temperature: None,
        max_tokens: None,
        top_p: None,
        tools: None,
        tool_choice: None,
        params: None,
    });
    node.handle_frame(&session, req).await.unwrap();
    let reply = peer_conn.recv().await.expect("应收到拒绝帧");
    match reply {
        Frame::Control(Control::AiProxyDone {
            request_id,
            error,
            error_status,
            error_body,
            error_retry_after,
            ..
        }) => {
            assert_eq!(request_id, "req-cap");
            assert!(error.as_deref().unwrap_or("").contains("繁忙"));
            assert_eq!(error_status, Some(503));
            assert_eq!(error_retry_after.as_deref(), Some("2"));
            let v: serde_json::Value =
                serde_json::from_str(error_body.as_deref().unwrap_or("")).expect("应为合法 JSON");
            assert_eq!(v["error"]["code"], "service_unavailable");
        }
        other => panic!("期望 AiProxyDone，实际收到 {other:?}"),
    }
    drop(permits);
    let _ = std::fs::remove_dir_all(&base);
}

/// 执行池满但排队未满：支持 AiProxyCancel 秒级退队；释放执行许可后自动顶上完成转发。
#[tokio::test]
async fn 转发执行满时排队放行与排队可取消() {
    let sse = concat!(
        "data: {\"choices\":[{\"delta\":{\"content\":\"排队成功\"},\"finish_reason\":null}]}\n\n",
        "data: {\"choices\":[{\"delta\":{},\"finish_reason\":\"stop\"}]}\n\n",
        "data: [DONE]\n\n"
    );
    let (addr, _captured) = 桩上游(sse.to_string(), "text/event-stream");
    let node = 桩节点(addr, true, "proxy-queue").await;
    node.storage.set_setting("ai_proxy_allow", "1").unwrap();

    // 占满全部执行许可，保持总接纳许可空闲以触发排队
    let mut run_permits = Vec::new();
    for _ in 0..PROXY_HOST_MAX_CONCURRENT {
        run_permits.push(node.proxy_host_sem.clone().try_acquire_owned().unwrap());
    }
    let (host_conn, peer_conn) = bluelink_transport::loopback_pair();
    let session = Arc::new(PeerSession {
        conn: Arc::new(host_conn),
        peer: Device {
            device_id: "peer-q".into(),
            name: "对端".into(),
            code: "123456".into(),
            last_seen: 0,
        },
        conversation_id: "conv-q".into(),
        last_inbound_ms: std::sync::atomic::AtomicU64::new(0),
        peer_goodbye: std::sync::atomic::AtomicBool::new(false),
        peer_app_version: String::new(),
        peer_relay_update: false,
        peer_relay_update_v2: false,
    });

    // 请求 A：进入排队后发取消，应立刻收到取消 Done 并释放 inflight 许可
    let req_a = Frame::Control(Control::AiProxyRequest {
        request_id: "req-a".into(),
        messages: vec![serde_json::json!({"role": "user", "content": "a"})],
        model: None,
        thinking: None,
        temperature: None,
        max_tokens: None,
        top_p: None,
        tools: None,
        tool_choice: None,
        params: None,
    });
    node.handle_frame(&session, req_a).await.unwrap();
    assert_eq!(
        node.proxy_host_inflight_sem.available_permits(),
        PROXY_HOST_MAX_INFLIGHT - 1
    );
    assert!(
        tokio::time::timeout(std::time::Duration::from_millis(80), peer_conn.recv())
            .await
            .is_err(),
        "请求 A 应处于排队等待中，不应提前回包"
    );
    node.handle_frame(
        &session,
        Frame::Control(Control::AiProxyCancel {
            request_id: "req-a".into(),
        }),
    )
    .await
    .unwrap();
    match tokio::time::timeout(std::time::Duration::from_secs(2), peer_conn.recv())
        .await
        .expect("取消后应迅速收到回复")
        .expect("连接应存活")
    {
        Frame::Control(Control::AiProxyDone {
            request_id, error, ..
        }) => {
            assert_eq!(request_id, "req-a");
            assert!(error.as_deref().unwrap_or("").contains("取消"));
        }
        other => panic!("期望取消 AiProxyDone，实际收到 {other:?}"),
    }
    let mut returned = false;
    for _ in 0..40 {
        if node.proxy_host_inflight_sem.available_permits() == PROXY_HOST_MAX_INFLIGHT {
            returned = true;
            break;
        }
        tokio::time::sleep(std::time::Duration::from_millis(25)).await;
    }
    assert!(returned, "取消后应释放 inflight 许可");

    // 请求 B：先入队等待，释放 1 个执行许可后应自动顶上并正常流式返回
    let req_b = Frame::Control(Control::AiProxyRequest {
        request_id: "req-b".into(),
        messages: vec![serde_json::json!({"role": "user", "content": "b"})],
        model: None,
        thinking: None,
        temperature: None,
        max_tokens: None,
        top_p: None,
        tools: None,
        tool_choice: None,
        params: None,
    });
    node.handle_frame(&session, req_b).await.unwrap();
    assert_eq!(
        node.proxy_host_inflight_sem.available_permits(),
        PROXY_HOST_MAX_INFLIGHT - 1
    );
    assert!(
        tokio::time::timeout(std::time::Duration::from_millis(80), peer_conn.recv())
            .await
            .is_err(),
        "请求 B 在释放执行许可前应继续排队"
    );
    run_permits.pop();
    let mut got_text = String::new();
    let mut got_ok_done = false;
    for _ in 0..8 {
        let frame = tokio::time::timeout(std::time::Duration::from_secs(3), peer_conn.recv())
            .await
            .expect("释放许可后请求 B 应继续返回")
            .expect("连接应存活");
        match frame {
            Frame::Control(Control::AiProxyChunk {
                request_id, delta, ..
            }) if request_id == "req-b" => {
                got_text.push_str(&delta);
            }
            Frame::Control(Control::AiProxyDone {
                request_id, error, ..
            }) if request_id == "req-b" => {
                assert!(error.is_none(), "请求 B 应成功完成，实际错误：{error:?}");
                got_ok_done = true;
                break;
            }
            _ => {}
        }
    }
    assert!(got_ok_done, "请求 B 应收到成功 AiProxyDone");
    assert_eq!(got_text, "排队成功");
    drop(run_permits);
}

/// 共享 AI HTTP 客户端原地刷新前后，均应能正常完成上游请求。
#[tokio::test]
async fn 共享ai客户端支持原地刷新且不影响后续请求() {
    let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
    let port = listener.local_addr().unwrap().port();
    let sse = concat!(
        "data: {\"choices\":[{\"delta\":{\"content\":\"刷新正常\"},\"finish_reason\":null}]}\n\n",
        "data: {\"choices\":[{\"delta\":{},\"finish_reason\":\"stop\"}]}\n\n",
        "data: [DONE]\n\n"
    );
    let sse_owned = sse.to_string();
    let server = std::thread::spawn(move || {
        for _ in 0..2 {
            let Ok((mut sock, _)) = listener.accept() else {
                break;
            };
            let mut buf = [0u8; 4096];
            let _ = sock.read(&mut buf);
            let resp = format!(
                "HTTP/1.1 200 OK\r\ncontent-type: text/event-stream\r\ncontent-length: {}\r\nconnection: close\r\n\r\n{sse_owned}",
                sse_owned.len()
            );
            let _ = sock.write_all(resp.as_bytes());
            let _ = sock.flush();
        }
    });

    let base = std::env::temp_dir().join(format!("bl-ai-http-refresh-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&base);
    let node = Node::new(&base, "刷新测试机").expect("建节点");
    node.set_ai_config(Some(bluelink_ai::AiConfig {
        base_url: format!("http://127.0.0.1:{port}"),
        api_key: "k".into(),
        model: "m".into(),
        stream: true,
        ..Default::default()
    }))
    .await;

    let msgs = vec![RichMessage::text("user", "ping")];
    let opts = AiCallOptions::default();
    let mut sink1 = |_: &str| {};
    let out1 = node
        .gateway_chat(&msgs, &opts, &mut sink1, None)
        .await
        .expect("刷新前请求应成功");
    assert_eq!(out1.text, "刷新正常");

    node.refresh_ai_http_client();

    let mut sink2 = |_: &str| {};
    let out2 = node
        .gateway_chat(&msgs, &opts, &mut sink2, None)
        .await
        .expect("刷新后请求应成功");
    assert_eq!(out2.text, "刷新正常");

    let _ = server.join();
    let _ = std::fs::remove_dir_all(&base);
}
