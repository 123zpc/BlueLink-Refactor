    use super::*;
    use std::io::{Read, Write};

    /// 本地桩上游：随机端口收一次请求（记录请求体），按给定正文回一次。
    fn 桩上游(
        响应正文: String, 内容类型: &str
    ) -> (String, Arc<std::sync::Mutex<String>>) {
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
        let resp = r#"{"choices":[{"message":{"role":"assistant","content":"你好"},"finish_reason":"stop"}]}"#;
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
