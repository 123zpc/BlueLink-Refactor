    use super::*;
    use std::io::{Read, Write};

    /// 一次性桩上游：读全请求后按给定正文回一次（同 qa276 桩口径）。
    fn 桩上游(响应正文: String, 内容类型: &str) -> String {
        let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let port = listener.local_addr().unwrap().port();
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
            let resp = format!(
                "HTTP/1.1 200 OK\r\ncontent-type: {ctype}\r\ncontent-length: {}\r\nconnection: close\r\n\r\n{响应正文}",
                响应正文.len()
            );
            let _ = sock.write_all(resp.as_bytes());
            let _ = sock.flush();
        });
        format!("http://127.0.0.1:{port}")
    }

    /// 带状态码的桩上游（QA 282 错误透传环回用）：回给定状态行与
    /// 正文，可附额外响应头（如 retry-after）。
    fn 桩上游状态(状态行: &str, 响应正文: String, 额外头: &str) -> String {
        let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let port = listener.local_addr().unwrap().port();
        let status = 状态行.to_string();
        let extra = 额外头.to_string();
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
            let resp = format!(
                "HTTP/1.1 {status}\r\ncontent-type: application/json\r\ncontent-length: {}\r\n{extra}connection: close\r\n\r\n{响应正文}",
                响应正文.len()
            );
            let _ = sock.write_all(resp.as_bytes());
            let _ = sock.flush();
        });
        format!("http://127.0.0.1:{port}")
    }

    async fn 桩节点(地址: String, 流式: bool, 区分: &str) -> (Arc<Node>, PathBuf) {
        let base =
            std::env::temp_dir().join(format!("bl-qa280-test-{}-{}", 区分, std::process::id()));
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
        (node, base)
    }

    /// QA 282 起 AiUsage 带底稿字段、不再是 const 可构造的纯数值
    /// 结构：已知用量统一经 parse 从上游形态 JSON 构造。
    fn 已知用量() -> bluelink_ai::AiUsage {
        bluelink_ai::AiUsage::parse(&serde_json::json!({
            "prompt_tokens": 432, "completion_tokens": 21, "total_tokens": 453
        }))
        .expect("已知用量应可解析")
    }

    /// 非流式直连：响应体 usage 逐项带回。
    #[tokio::test]
    async fn 网关非流式带回真实用量() {
        let resp = r#"{"choices":[{"message":{"role":"assistant","content":"你好"},"finish_reason":"stop"}],"usage":{"prompt_tokens":432,"completion_tokens":21,"total_tokens":453}}"#;
        let addr = 桩上游(resp.to_string(), "application/json");
        let (node, _base) = 桩节点(addr, false, "once").await;
        let msgs = vec![RichMessage::text("user", "在吗")];
        let mut sink = |_: &str| {};
        let out = node
            .gateway_chat(&msgs, &AiCallOptions::default(), &mut sink, None)
            .await
            .expect("网关调用应成功");
        assert_eq!(out.text, "你好");
        assert_eq!(out.usage, Some(已知用量()));
    }

    /// 流式直连：末尾 usage 分片逐项带回。
    #[tokio::test]
    async fn 网关流式带回真实用量() {
        let sse = concat!(
            "data: {\"choices\":[{\"delta\":{\"content\":\"你好\"},\"finish_reason\":null}]}\n\n",
            "data: {\"choices\":[{\"delta\":{},\"finish_reason\":\"stop\"}]}\n\n",
            "data: {\"choices\":[],\"usage\":{\"prompt_tokens\":432,\"completion_tokens\":21,\"total_tokens\":453}}\n\n",
            "data: [DONE]\n\n"
        );
        let addr = 桩上游(sse.to_string(), "text/event-stream");
        let (node, _base) = 桩节点(addr, true, "stream").await;
        let msgs = vec![RichMessage::text("user", "在吗")];
        let mut sink = |_: &str| {};
        let out = node
            .gateway_chat(&msgs, &AiCallOptions::default(), &mut sink, None)
            .await
            .expect("网关调用应成功");
        assert_eq!(out.text, "你好");
        assert_eq!(out.usage, Some(已知用量()));
    }

    // ---- 转发环回：接线脚手架同 qa277 口径（泵驱动 handle_frame） ----

    struct 接线守卫 {
        _泵组: Vec<tokio::task::JoinHandle<()>>,
        _目录: Vec<PathBuf>,
    }

    impl Drop for 接线守卫 {
        fn drop(&mut self) {
            for h in &self._泵组 {
                h.abort();
            }
            for d in &self._目录 {
                let _ = std::fs::remove_dir_all(d);
            }
        }
    }

    fn 测试会话(
        conn: bluelink_transport::Conn,
        peer_id: &str,
        peer_name: &str,
        conv: &str,
    ) -> Arc<PeerSession> {
        Arc::new(PeerSession {
            conn: Arc::new(conn),
            peer: Device {
                device_id: peer_id.to_string(),
                name: peer_name.to_string(),
                code: "000000".to_string(),
                last_seen: 0,
            },
            conversation_id: conv.to_string(),
            last_inbound_ms: AtomicU64::new(0),
            peer_goodbye: AtomicBool::new(false),
            peer_app_version: String::new(),
            peer_relay_update: false,
            peer_relay_update_v2: false,
        })
    }

    /// 转发：宿主上游回带 usage 的 SSE，请求方经 AiProxyDone 必须
    /// 逐项拿到同一组真值（帧内 JSON → 结构化解析一环不许丢）。
    #[tokio::test]
    async fn 转发环回带回真实用量() {
        let sse = concat!(
            "data: {\"choices\":[{\"delta\":{\"content\":\"你好\"},\"finish_reason\":null}]}\n\n",
            "data: {\"choices\":[{\"delta\":{},\"finish_reason\":\"stop\"}]}\n\n",
            "data: {\"choices\":[],\"usage\":{\"prompt_tokens\":432,\"completion_tokens\":21,\"total_tokens\":453}}\n\n",
            "data: [DONE]\n\n"
        );
        let addr = 桩上游(sse.to_string(), "text/event-stream");
        let (host, host_dir) = 桩节点(addr, true, "fwd-host").await;
        host.storage.set_setting("ai_proxy_allow", "1").unwrap();
        let (req, req_dir) = 桩节点(String::new(), true, "fwd-req").await;
        // 请求方不配本机 AI（空地址即未就绪），强制走转发
        req.set_ai_config(None).await;
        let (conn_r, conn_h) = bluelink_transport::loopback_pair();
        let session_r = 测试会话(conn_r, "host-dev", "宿主机", "conv-r");
        let session_h = 测试会话(conn_h, "req-dev", "请求机", "conv-h");
        *req.peer.lock().await = Some(session_r.clone());
        *host.peer.lock().await = Some(session_h.clone());
        let 泵1 = {
            let (n, s) = (req.clone(), session_r.clone());
            tokio::spawn(async move {
                while let Ok(f) = s.conn.recv().await {
                    let _ = n.handle_frame(&s, f).await;
                }
            })
        };
        let 泵2 = {
            let (n, s) = (host.clone(), session_h.clone());
            tokio::spawn(async move {
                while let Ok(f) = s.conn.recv().await {
                    let _ = n.handle_frame(&s, f).await;
                }
            })
        };
        let _守卫 = 接线守卫 {
            _泵组: vec![泵1, 泵2],
            _目录: vec![host_dir, req_dir],
        };
        let msgs = vec![RichMessage::text("user", "在吗")];
        let mut sink = |_: &str| {};
        let out = req
            .gateway_chat(&msgs, &AiCallOptions::default(), &mut sink, None)
            .await
            .expect("转发调用应成功");
        assert_eq!(out.text, "你好");
        assert_eq!(out.usage, Some(已知用量()), "转发路径用量必须逐项一致");
    }

    /// QA 281 转发：宿主上游回带 DeepSeek 形态缓存命中的 SSE，
    /// 请求方经 AiProxyDone 必须把命中数逐项带回（帧内 JSON 走
    /// OpenAI 标准形态中转，解析端两家形态都认，一环不许丢）。
    #[tokio::test]
    async fn 转发环回带回缓存命中() {
        let sse = concat!(
            "data: {\"choices\":[{\"delta\":{\"content\":\"你好\"},\"finish_reason\":null}]}\n\n",
            "data: {\"choices\":[{\"delta\":{},\"finish_reason\":\"stop\"}]}\n\n",
            "data: {\"choices\":[],\"usage\":{\"prompt_tokens\":432,\"completion_tokens\":21,\"total_tokens\":453,\"prompt_cache_hit_tokens\":384,\"prompt_cache_miss_tokens\":48}}\n\n",
            "data: [DONE]\n\n"
        );
        let addr = 桩上游(sse.to_string(), "text/event-stream");
        let (host, host_dir) = 桩节点(addr, true, "fwd-host-c").await;
        host.storage.set_setting("ai_proxy_allow", "1").unwrap();
        let (req, req_dir) = 桩节点(String::new(), true, "fwd-req-c").await;
        // 请求方不配本机 AI（空地址即未就绪），强制走转发
        req.set_ai_config(None).await;
        let (conn_r, conn_h) = bluelink_transport::loopback_pair();
        let session_r = 测试会话(conn_r, "host-dev", "宿主机", "conv-r");
        let session_h = 测试会话(conn_h, "req-dev", "请求机", "conv-h");
        *req.peer.lock().await = Some(session_r.clone());
        *host.peer.lock().await = Some(session_h.clone());
        let 泵1 = {
            let (n, s) = (req.clone(), session_r.clone());
            tokio::spawn(async move {
                while let Ok(f) = s.conn.recv().await {
                    let _ = n.handle_frame(&s, f).await;
                }
            })
        };
        let 泵2 = {
            let (n, s) = (host.clone(), session_h.clone());
            tokio::spawn(async move {
                while let Ok(f) = s.conn.recv().await {
                    let _ = n.handle_frame(&s, f).await;
                }
            })
        };
        let _守卫 = 接线守卫 {
            _泵组: vec![泵1, 泵2],
            _目录: vec![host_dir, req_dir],
        };
        let msgs = vec![RichMessage::text("user", "在吗")];
        let mut sink = |_: &str| {};
        let out = req
            .gateway_chat(&msgs, &AiCallOptions::default(), &mut sink, None)
            .await
            .expect("转发调用应成功");
        assert_eq!(out.text, "你好");
        // QA 282 起 AiUsage 带底稿：宿主出口 JSON 成为请求方底稿，
        // 结构直比不再成立——按出口形态逐项对账（标准三项 + 命中数
        // + DeepSeek 原生 hit/miss 字段经两跳仍在）
        let u = out.usage.expect("应带回用量");
        assert_eq!(u.prompt_tokens, 432);
        assert_eq!(u.completion_tokens, 21);
        assert_eq!(u.total_tokens, 453);
        assert_eq!(u.cached_tokens, Some(384), "转发路径缓存命中必须逐项一致");
        let j = u.to_json();
        assert_eq!(j["prompt_tokens_details"]["cached_tokens"], 384);
        assert_eq!(j["prompt_cache_hit_tokens"], 384);
        assert_eq!(j["prompt_cache_miss_tokens"], 48);
    }

    /// QA 282 转发环回：宿主上游回带思考正文与响应元信息的 SSE，
    /// 请求方必须经分片帧把思考增量、响应 id 与实际模型逐项带回
    /// （A2/A7/A9 的蓝牙一跳对账）。
    #[tokio::test]
    async fn 转发环回带回思考与元信息() {
        let sse = concat!(
            "data: {\"id\":\"chatcmpl-lb1\",\"model\":\"deepseek-reasoner\",\"system_fingerprint\":\"fp_lb\",\"choices\":[{\"delta\":{\"reasoning_content\":\"先想\"},\"finish_reason\":null}]}\n\n",
            "data: {\"id\":\"chatcmpl-lb1\",\"model\":\"deepseek-reasoner\",\"system_fingerprint\":\"fp_lb\",\"choices\":[{\"delta\":{\"reasoning_content\":\"再想\",\"content\":\"答\"},\"finish_reason\":null}]}\n\n",
            "data: {\"id\":\"chatcmpl-lb1\",\"model\":\"deepseek-reasoner\",\"system_fingerprint\":\"fp_lb\",\"choices\":[{\"delta\":{},\"finish_reason\":\"stop\"}]}\n\n",
            "data: {\"choices\":[],\"usage\":{\"prompt_tokens\":10,\"completion_tokens\":5,\"total_tokens\":15}}\n\n",
            "data: [DONE]\n\n"
        );
        let addr = 桩上游(sse.to_string(), "text/event-stream");
        let (host, host_dir) = 桩节点(addr, true, "fwd-host-r").await;
        host.storage.set_setting("ai_proxy_allow", "1").unwrap();
        let (req, req_dir) = 桩节点(String::new(), true, "fwd-req-r").await;
        req.set_ai_config(None).await;
        let (conn_r, conn_h) = bluelink_transport::loopback_pair();
        let session_r = 测试会话(conn_r, "host-dev", "宿主机", "conv-r");
        let session_h = 测试会话(conn_h, "req-dev", "请求机", "conv-h");
        *req.peer.lock().await = Some(session_r.clone());
        *host.peer.lock().await = Some(session_h.clone());
        let 泵1 = {
            let (n, s) = (req.clone(), session_r.clone());
            tokio::spawn(async move {
                while let Ok(f) = s.conn.recv().await {
                    let _ = n.handle_frame(&s, f).await;
                }
            })
        };
        let 泵2 = {
            let (n, s) = (host.clone(), session_h.clone());
            tokio::spawn(async move {
                while let Ok(f) = s.conn.recv().await {
                    let _ = n.handle_frame(&s, f).await;
                }
            })
        };
        let _守卫 = 接线守卫 {
            _泵组: vec![泵1, 泵2],
            _目录: vec![host_dir, req_dir],
        };
        let msgs = vec![RichMessage::text("user", "想一想")];
        let mut events: Vec<AiStreamEvent> = Vec::new();
        let mut sink = |ev: AiStreamEvent| events.push(ev);
        let out = req
            .gateway_chat_events(&msgs, &AiCallOptions::default(), &mut sink, None)
            .await
            .expect("转发调用应成功");
        assert_eq!(out.text, "答");
        assert_eq!(out.reasoning, "先想再想");
        assert_eq!(out.id.as_deref(), Some("chatcmpl-lb1"));
        assert_eq!(out.model.as_deref(), Some("deepseek-reasoner"));
        assert_eq!(out.system_fingerprint.as_deref(), Some("fp_lb"));
        // 事件侧：思考增量两片、Meta 至少一片、正文一片
        let reasoning_events = events
            .iter()
            .filter(|e| matches!(e, AiStreamEvent::Reasoning(_)))
            .count();
        assert_eq!(reasoning_events, 2, "思考增量应逐片到达请求方");
        assert!(events
            .iter()
            .any(|e| matches!(e, AiStreamEvent::Meta { id: Some(i), .. } if i == "chatcmpl-lb1")));
    }

    /// QA 282 转发环回：宿主上游回 401 JSON 错误，请求方必须拿到
    /// UpstreamRaw 重建（状态码与错误正文逐项一致），而不是被压
    /// 成一句文案（A3 的蓝牙一跳对账）。
    #[tokio::test]
    async fn 转发环回带回上游错误原样() {
        let body = r#"{"error":{"message":"Authentication Fails","type":"authentication_error","param":null,"code":"invalid_request_error"}}"#;
        let addr = 桩上游状态("401 Unauthorized", body.to_string(), "");
        let (host, host_dir) = 桩节点(addr, true, "fwd-host-e").await;
        host.storage.set_setting("ai_proxy_allow", "1").unwrap();
        let (req, req_dir) = 桩节点(String::new(), true, "fwd-req-e").await;
        req.set_ai_config(None).await;
        let (conn_r, conn_h) = bluelink_transport::loopback_pair();
        let session_r = 测试会话(conn_r, "host-dev", "宿主机", "conv-r");
        let session_h = 测试会话(conn_h, "req-dev", "请求机", "conv-h");
        *req.peer.lock().await = Some(session_r.clone());
        *host.peer.lock().await = Some(session_h.clone());
        let 泵1 = {
            let (n, s) = (req.clone(), session_r.clone());
            tokio::spawn(async move {
                while let Ok(f) = s.conn.recv().await {
                    let _ = n.handle_frame(&s, f).await;
                }
            })
        };
        let 泵2 = {
            let (n, s) = (host.clone(), session_h.clone());
            tokio::spawn(async move {
                while let Ok(f) = s.conn.recv().await {
                    let _ = n.handle_frame(&s, f).await;
                }
            })
        };
        let _守卫 = 接线守卫 {
            _泵组: vec![泵1, 泵2],
            _目录: vec![host_dir, req_dir],
        };
        let msgs = vec![RichMessage::text("user", "在吗")];
        let mut sink = |_: &str| {};
        let err = req
            .gateway_chat(&msgs, &AiCallOptions::default(), &mut sink, None)
            .await
            .expect_err("上游 401 应以错误收尾");
        match err {
            ServiceError::Ai(bluelink_ai::AiError::UpstreamRaw {
                status,
                body: b,
                retry_after,
            }) => {
                assert_eq!(status, 401);
                assert_eq!(b, body, "错误正文必须逐字节一致");
                assert_eq!(retry_after, None);
            }
            other => panic!("应为 UpstreamRaw 重建，实际：{other}"),
        }
    }

    // ---- QA 283 编码/边界专项：蓝牙转发环回多字节 ----

    /// QA 283 切片连接对：两条 Conn 之间加一对中间泵，字节流按
    /// 固定大小切片逐片转发（模拟协议切片按字节切分、切口落在
    /// 多字节字符中间），返回请求方与宿主方 Conn。
    fn qa283切片连接对(切片: usize) -> (bluelink_transport::Conn, bluelink_transport::Conn) {
        use tokio::io::{AsyncReadExt, AsyncWriteExt};
        let (a_io, x1) = tokio::io::duplex(256 * 1024);
        let (b_io, x2) = tokio::io::duplex(256 * 1024);
        tokio::spawn(async move {
            let (mut r1, mut w1) = tokio::io::split(x1);
            let (mut r2, mut w2) = tokio::io::split(x2);
            let p1 = async move {
                let mut buf = vec![0u8; 切片];
                loop {
                    let n = r1.read(&mut buf).await.unwrap_or(0);
                    if n == 0 || w2.write_all(&buf[..n]).await.is_err() {
                        break;
                    }
                    let _ = w2.flush().await;
                }
            };
            let p2 = async move {
                let mut buf = vec![0u8; 切片];
                loop {
                    let n = r2.read(&mut buf).await.unwrap_or(0);
                    if n == 0 || w1.write_all(&buf[..n]).await.is_err() {
                        break;
                    }
                    let _ = w1.flush().await;
                }
            };
            tokio::join!(p1, p2);
        });
        (
            bluelink_transport::Conn::new(a_io, "qa283-a".into()),
            bluelink_transport::Conn::new(b_io, "qa283-b".into()),
        )
    }

    /// QA 283 转发环回共用断言：组装一对已接线的双节点（宿主带
    /// 桩上游 SSE、请求方无本机配置强制走转发），跑一次网关事件
    /// 调用，逐项对账正文/思考/工具参数并验 U+FFFD 为 0。
    async fn qa283跑转发环回(
        sse: String,
        区分: &str,
        切片: Option<usize>,
        期望正文: String,
        期望思考: &str,
        期望参数: &str,
    ) {
        let addr = 桩上游(sse, "text/event-stream");
        let (host, host_dir) = 桩节点(addr, true, &format!("{区分}-host")).await;
        host.storage.set_setting("ai_proxy_allow", "1").unwrap();
        let (req, req_dir) = 桩节点(String::new(), true, &format!("{区分}-req")).await;
        req.set_ai_config(None).await;
        let (conn_r, conn_h) = match 切片 {
            Some(n) => qa283切片连接对(n),
            None => bluelink_transport::loopback_pair(),
        };
        let session_r = 测试会话(conn_r, "host-dev", "宿主机", "conv-r");
        let session_h = 测试会话(conn_h, "req-dev", "请求机", "conv-h");
        *req.peer.lock().await = Some(session_r.clone());
        *host.peer.lock().await = Some(session_h.clone());
        let 泵1 = {
            let (n, s) = (req.clone(), session_r.clone());
            tokio::spawn(async move {
                while let Ok(f) = s.conn.recv().await {
                    let _ = n.handle_frame(&s, f).await;
                }
            })
        };
        let 泵2 = {
            let (n, s) = (host.clone(), session_h.clone());
            tokio::spawn(async move {
                while let Ok(f) = s.conn.recv().await {
                    let _ = n.handle_frame(&s, f).await;
                }
            })
        };
        let _守卫 = 接线守卫 {
            _泵组: vec![泵1, 泵2],
            _目录: vec![host_dir, req_dir],
        };
        let msgs = vec![RichMessage::text("user", "问题汉🙂🚀请查")];
        let mut events: Vec<AiStreamEvent> = Vec::new();
        let mut sink = |ev: AiStreamEvent| events.push(ev);
        let out = req
            .gateway_chat_events(&msgs, &AiCallOptions::default(), &mut sink, None)
            .await
            .expect("QA 283 转发调用应成功");
        assert_eq!(out.text, 期望正文, "转发正文不一致");
        assert_eq!(out.reasoning, 期望思考, "转发思考不一致");
        let calls = out.tool_calls.expect("转发应带回工具调用");
        let got_args = calls[0]["function"]["arguments"]
            .as_str()
            .expect("arguments 应为字符串");
        assert_eq!(got_args, 期望参数, "转发工具参数不一致");
        // 事件侧拼接同样逐字一致
        let ev_text: String = events
            .iter()
            .filter_map(|e| match e {
                AiStreamEvent::Text(t) => Some(t.clone()),
                _ => None,
            })
            .collect();
        let ev_reasoning: String = events
            .iter()
            .filter_map(|e| match e {
                AiStreamEvent::Reasoning(r) => Some(r.clone()),
                _ => None,
            })
            .collect();
        assert_eq!(ev_text, 期望正文, "转发事件正文不一致");
        assert_eq!(ev_reasoning, 期望思考, "转发事件思考不一致");
        for s in [&out.text, &out.reasoning, got_args, &ev_text, &ev_reasoning] {
            assert!(!s.contains('\u{FFFD}'), "转发路径出现替换符 U+FFFD：{s}");
        }
    }

    fn qa283转发sse(正文: &str, 思考: &str, 参数: &str) -> String {
        // 正文/思考各拆两片 SSE 增量、工具参数拆两片分片，逼拼装层跨片工作
        let 正文切 = 正文
            .char_indices()
            .nth(2)
            .map(|(i, _)| i)
            .unwrap_or(正文.len());
        let 思考切 = 思考
            .char_indices()
            .nth(2)
            .map(|(i, _)| i)
            .unwrap_or(思考.len());
        let 参数切 = 参数
            .char_indices()
            .nth(9)
            .map(|(i, _)| i)
            .unwrap_or(参数.len());
        let line = |delta: serde_json::Value, finish: serde_json::Value| serde_json::json!({"choices":[{"delta":delta,"finish_reason":finish}]});
        let mut sse = String::new();
        for v in [
            line(
                serde_json::json!({"reasoning_content":&思考[..思考切]}),
                serde_json::Value::Null,
            ),
            line(
                serde_json::json!({"reasoning_content":&思考[思考切..],"content":&正文[..正文切],"tool_calls":[{"index":0,"id":"call_1","type":"function","function":{"name":"echo","arguments":&参数[..参数切]}}]}),
                serde_json::Value::Null,
            ),
            line(
                serde_json::json!({"content":&正文[正文切..],"tool_calls":[{"index":0,"function":{"arguments":&参数[参数切..]}}]}),
                serde_json::Value::Null,
            ),
            line(serde_json::json!({}), serde_json::json!("tool_calls")),
        ] {
            sse.push_str(&format!("data: {v}\n\n"));
        }
        sse.push_str("data: [DONE]\n\n");
        sse
    }

    /// QA 283 转发环回（直通环回）：多字节正文/思考/工具参数经
    /// AiProxyChunk 与 AiProxyDone 两帧往返，接收侧出口逐字节
    /// 一致、U+FFFD 为 0。
    #[tokio::test]
    async fn qa283_转发环回多字节不乱码() {
        let 参数 = "{\"text\":\"汉🙂\\\"引\\\"\\\\径\\n行\"}";
        qa283跑转发环回(
            qa283转发sse("正文汉🙂🚀mix答", "思考🧠汉长推导", 参数),
            "qa283fwd",
            None,
            "正文汉🙂🚀mix答".to_string(),
            "思考🧠汉长推导",
            参数,
        )
        .await;
    }

    /// QA 283 转发环回（512 字节切片变体）：连接字节流被中间泵
    /// 按 512 字节切片逐片转发（长正文使 AiProxyChunk 帧 >512
    /// 字节、切口落在多字节字符中间），结果仍逐字节一致、
    /// U+FFFD 为 0。
    #[tokio::test]
    async fn qa283_转发环回512切片多字节不乱码() {
        let 参数 = "{\"text\":\"汉🙂\\\"引\\\"\\\\径\\n行\"}";
        let 正文 = "长正文汉🙂🚀段".repeat(60);
        qa283跑转发环回(
            qa283转发sse(&正文, "思考🧠汉长推导", 参数),
            "qa283fwd512",
            Some(512),
            正文,
            "思考🧠汉长推导",
            参数,
        )
        .await;
    }
