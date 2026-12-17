    use super::*;
    use std::io::{Read, Write};

    #[derive(Default)]
    struct 慢桩状态 {
        首片已发: bool,
        客户端已断开: bool,
    }

    /// 慢桩上游：回第一片 SSE 后停住，等客户端关闭连接（EOF）。
    fn 慢桩上游() -> (String, Arc<std::sync::Mutex<慢桩状态>>) {
        let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let port = listener.local_addr().unwrap().port();
        let state = Arc::new(std::sync::Mutex::new(慢桩状态::default()));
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
            // 只认 Ok(0) 为真 EOF（FF09-2）：读错误（超时/RST）
            // 不许冒充断开置位，否则窗口调整后会误判。
            match sock.read(&mut byte) {
                Ok(0) => {
                    st.lock().unwrap().客户端已断开 = true;
                }
                Ok(_) => {
                    // 客户端又发了字节（不该发生）：继续等一次 EOF
                    if matches!(sock.read(&mut byte), Ok(0)) {
                        st.lock().unwrap().客户端已断开 = true;
                    }
                }
                Err(_) => {}
            }
        });
        (format!("http://127.0.0.1:{port}"), state)
    }

    /// 快桩上游：完整 SSE 一次回完（正常完成回归用）。
    fn 快桩上游(正文: String) -> String {
        let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let port = listener.local_addr().unwrap().port();
        std::thread::spawn(move || {
            let Ok((mut sock, _)) = listener.accept() else {
                return;
            };
            let mut tmp = [0u8; 8192];
            let _ = sock.read(&mut tmp);
            let resp = format!(
                "HTTP/1.1 200 OK\r\ncontent-type: text/event-stream\r\ncontent-length: {}\r\nconnection: close\r\n\r\n{正文}",
                正文.len()
            );
            let _ = sock.write_all(resp.as_bytes());
            let _ = sock.flush();
        });
        format!("http://127.0.0.1:{port}")
    }

    /// 测试临时目录守卫（FF09-1）：目录名嵌进程号，靠建前清理
    /// 只能清同进程残留、跨运行（旧 pid）的目录永远无人清、越
    /// 积越多。守卫 Drop 时删目录；调用方照旧以 _hb/_base 之名
    /// 持有到测试结束即可。
    struct 临时目录(PathBuf);

    impl Drop for 临时目录 {
        fn drop(&mut self) {
            let _ = std::fs::remove_dir_all(&self.0);
        }
    }

    fn 临时节点(区分: &str) -> (Arc<Node>, 临时目录) {
        let base =
            std::env::temp_dir().join(format!("bl-qa277-test-{}-{}", 区分, std::process::id()));
        let _ = std::fs::remove_dir_all(&base);
        let node = Node::new(&base, "测试机").expect("建节点");
        (node, 临时目录(base))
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

    /// 帧泵句柄组（FF09-3）：泵持 Arc<Node>/Arc<PeerSession> 自
    /// 循环，句柄丢了就只能等运行时销毁才散场。守卫 Drop 时
    /// abort 两条泵，生命周期归测试自己管。
    struct 泵组(Vec<tokio::task::JoinHandle<()>>);

    impl Drop for 泵组 {
        fn drop(&mut self) {
            for h in &self.0 {
                h.abort();
            }
        }
    }

    /// 接线资源守卫：泵组与两个节点的临时目录打包持有到测试
    /// 结束。目录守卫绝不能在接线函数返回时就 Drop——节点还
    /// 在用，数据目录被当场删掉会让落盘统计等读回为空。
    struct 接线守卫 {
        _泵组: 泵组,
        _目录: Vec<临时目录>,
    }

    /// 帧泵：把本端 conn 收到的帧喂给本节点分发（代行 recv_loop 的活）。
    fn 启动泵(node: Arc<Node>, session: Arc<PeerSession>) -> tokio::task::JoinHandle<()> {
        tokio::spawn(async move {
            while let Ok(f) = session.conn.recv().await {
                let _ = node.handle_frame(&session, f).await;
            }
        })
    }

    /// 双节点接线：请求方（无本机 AI 配置）↔ 宿主（带桩上游 + 转发许可）。
    async fn 接线双节点(
        宿主上游: String,
        区分: &str,
    ) -> (
        Arc<Node>,
        Arc<Node>,
        Arc<PeerSession>,
        Arc<PeerSession>,
        接线守卫,
    ) {
        let (host, host_dir) = 临时节点(&format!("{区分}-host"));
        host.set_ai_config(Some(bluelink_ai::AiConfig {
            base_url: 宿主上游,
            api_key: "k".into(),
            model: "m".into(),
            stream: true,
            ..Default::default()
        }))
        .await;
        host.storage.set_setting("ai_proxy_allow", "1").unwrap();
        let (req, req_dir) = 临时节点(&format!("{区分}-req"));
        let (conn_r, conn_h) = bluelink_transport::loopback_pair();
        let session_r = 测试会话(conn_r, "host-dev", "宿主机", "conv-r");
        let session_h = 测试会话(conn_h, "req-dev", "请求机", "conv-h");
        *req.peer.lock().await = Some(session_r.clone());
        *host.peer.lock().await = Some(session_h.clone());
        let 泵1 = 启动泵(req.clone(), session_r.clone());
        let 泵2 = 启动泵(host.clone(), session_h.clone());
        let 守卫 = 接线守卫 {
            _泵组: 泵组(vec![泵1, 泵2]),
            _目录: vec![host_dir, req_dir],
        };
        (req, host, session_r, session_h, 守卫)
    }

    async fn 等条件<F: Fn() -> bool>(f: F, 描述: &str) {
        let deadline = std::time::Instant::now() + std::time::Duration::from_secs(5);
        while !f() {
            assert!(std::time::Instant::now() < deadline, "5 秒内未等到：{描述}");
            tokio::time::sleep(std::time::Duration::from_millis(50)).await;
        }
    }

    /// 核心链：请求方收到首片后触发取消——网关调用以 Cancelled 立即
    /// 收尾、宿主侧上游连接被真关闭（桩读到 EOF）、两本注册表清干净。
    #[tokio::test]
    async fn 转发取消让宿主停生成() {
        let (addr, stub) = 慢桩上游();
        let (req, host, _sr, _sh, _守卫) = 接线双节点(addr, "取消").await;
        let token = CancelToken::new();
        let deltas = Arc::new(std::sync::Mutex::new(Vec::<String>::new()));
        let d2 = deltas.clone();
        let req2 = req.clone();
        let token2 = token.clone();
        let task = tokio::spawn(async move {
            let msgs = vec![RichMessage::text("user", "讲个长故事")];
            let mut cb = move |d: &str| {
                d2.lock().unwrap().push(d.to_string());
            };
            req2.gateway_chat(&msgs, &AiCallOptions::default(), &mut cb, Some(token2))
                .await
        });
        等条件(
            || !deltas.lock().unwrap().is_empty(),
            "请求方应先收到第一片增量",
        )
        .await;
        token.cancel();
        let out = tokio::time::timeout(std::time::Duration::from_secs(5), task)
            .await
            .expect("取消后 5 秒内网关调用必须收尾")
            .expect("任务不应 panic");
        let err = match out {
            Ok(_) => panic!("取消后应以错误收尾"),
            Err(e) => e,
        };
        assert!(
            matches!(err, ServiceError::Ai(bluelink_ai::AiError::Cancelled)),
            "应为 Cancelled，实际：{err}"
        );
        // 宿主真停：桩在 5 秒内读到连接 EOF（上游生成被中止）
        等条件(|| stub.lock().unwrap().客户端已断开, "宿主应关闭上游连接").await;
        // 两本账清干净：请求方等待者、宿主取消注册表都不得残留
        等条件(
            || {
                req.proxy_waiters
                    .try_lock()
                    .map(|m| m.is_empty())
                    .unwrap_or(false)
            },
            "请求方等待者应摘除",
        )
        .await;
        等条件(
            || {
                host.proxy_host_cancels
                    .try_lock()
                    .map(|m| m.is_empty())
                    .unwrap_or(false)
            },
            "宿主取消注册表应摘除",
        )
        .await;
    }

    /// 断开结算：对端永不回应时，结算一到等待立即以「连接已断开」
    /// 收尾——旧版此处无限期挂死。
    #[tokio::test]
    async fn 断开结算释放转发等待者() {
        let (req, _base) = 临时节点("结算");
        req.storage
            .create_conversation(&Conversation {
                id: "conv-r".to_string(),
                kind: ConversationKind::Peer,
                peer_device_id: Some("host-dev".to_string()),
                title: "宿主机".to_string(),
                draft: String::new(),
                last_read_id: None,
                created_at: 0,
            })
            .unwrap();
        let (conn_r, _conn_h) = bluelink_transport::loopback_pair();
        let session_r = 测试会话(conn_r, "host-dev", "宿主机", "conv-r");
        *req.peer.lock().await = Some(session_r.clone());
        let req2 = req.clone();
        let task = tokio::spawn(async move {
            let msgs = vec![RichMessage::text("user", "在吗")];
            let mut sink = |_: &str| {};
            req2.gateway_chat(&msgs, &AiCallOptions::default(), &mut sink, None)
                .await
        });
        等条件(
            || {
                req.proxy_waiters
                    .try_lock()
                    .map(|m| m.len() == 1)
                    .unwrap_or(false)
            },
            "等待者应已登记",
        )
        .await;
        req.settle_transfers_on_disconnect(&session_r).await;
        let out = tokio::time::timeout(std::time::Duration::from_secs(5), task)
            .await
            .expect("结算后 5 秒内等待必须收尾（不许挂死）")
            .expect("任务不应 panic");
        let err = match out {
            Ok(_) => panic!("断开应以错误收尾"),
            Err(e) => e,
        };
        assert!(
            err.to_string().contains("连接已断开"),
            "错误应指明连接已断开，实际：{err}"
        );
        assert!(req.proxy_waiters.lock().await.is_empty());
    }

    /// 等待总超时兜底：宿主活着但永不回 Done 时，等待按给定时限
    /// 收尾并摘除等待者（生产口径 600 秒，测试用 300 毫秒直调助手）。
    #[tokio::test]
    async fn 转发等待总超时兜底() {
        let (req, _base) = 临时节点("超时");
        let (conn_r, _conn_h) = bluelink_transport::loopback_pair();
        let session = 测试会话(conn_r, "host-dev", "宿主机", "conv-r");
        let (tx, mut rx) = tokio::sync::mpsc::channel::<ProxyRecv>(64);
        req.proxy_waiters
            .lock()
            .await
            .insert("rid-timeout".to_string(), tx);
        let started = std::time::Instant::now();
        let out = req
            .wait_proxy_reply(
                &session,
                "rid-timeout",
                &mut rx,
                None,
                None,
                None,
                std::time::Duration::from_millis(300),
            )
            .await;
        let elapsed = started.elapsed();
        let err = out.expect_err("超时应以错误收尾");
        assert!(
            err.to_string().contains("超时"),
            "错误应指明超时，实际：{err}"
        );
        assert!(elapsed >= std::time::Duration::from_millis(300));
        assert!(elapsed < std::time::Duration::from_secs(5));
        assert!(req.proxy_waiters.lock().await.is_empty());
    }

    /// 回归：正常转发一轮完整走完——正文、结束原因、宿主统计口径
    /// 与 QA 277 之前一致。
    #[tokio::test]
    async fn 转发正常完成回归() {
        let sse = concat!(
            "data: {\"choices\":[{\"delta\":{\"content\":\"你好\"},\"finish_reason\":null}]}\n\n",
            "data: {\"choices\":[{\"delta\":{\"content\":\"世界\"},\"finish_reason\":null}]}\n\n",
            "data: {\"choices\":[{\"delta\":{},\"finish_reason\":\"stop\"}]}\n\n",
            "data: [DONE]\n\n"
        );
        let addr = 快桩上游(sse.to_string());
        let (req, host, _sr, _sh, _守卫) = 接线双节点(addr, "回归").await;
        let msgs = vec![RichMessage::text("user", "在吗")];
        let mut sink = |_: &str| {};
        let out = req
            .gateway_chat(&msgs, &AiCallOptions::default(), &mut sink, None)
            .await
            .expect("正常转发应成功");
        assert_eq!(out.text, "你好世界");
        assert_eq!(out.finish_reason.as_deref(), Some("stop"));
        assert_eq!(out.tool_calls, None);
        assert_eq!(host.proxy_today_stats().0, 1, "宿主统计应计 1 次");
        assert!(req.proxy_waiters.lock().await.is_empty());
        assert!(host.proxy_host_cancels.lock().await.is_empty());
    }
