    use super::*;
    use std::sync::atomic::AtomicBool;

    #[test]
    fn 冻结时长估计只认六十秒以上墙钟跳变() {
        // QA 311：正常运行两拍间隔 200ms，顺延量为零
        assert_eq!(
            freeze_gap(
                std::time::Duration::from_millis(200),
                std::time::Duration::from_millis(200)
            ),
            std::time::Duration::ZERO
        );
        // 时钟微调/采样抖动（跳变 59 秒）不误判冻结
        assert_eq!(
            freeze_gap(
                std::time::Duration::from_secs(64),
                std::time::Duration::from_secs(5)
            ),
            std::time::Duration::ZERO
        );
        // 冻结 30 分钟：墙钟多走 1805 秒，限时顺延 1800 秒
        assert_eq!(
            freeze_gap(
                std::time::Duration::from_secs(1805),
                std::time::Duration::from_secs(5)
            ),
            std::time::Duration::from_secs(1800)
        );
        // 阈值边界：跳变 59 不报、60 报
        assert_eq!(
            freeze_gap(
                std::time::Duration::from_secs(59),
                std::time::Duration::ZERO
            ),
            std::time::Duration::ZERO
        );
        assert_eq!(
            freeze_gap(
                std::time::Duration::from_secs(60),
                std::time::Duration::ZERO
            ),
            std::time::Duration::from_secs(60)
        );
        // 墙钟往回跳（差为负）不顺延
        assert_eq!(
            freeze_gap(
                std::time::Duration::from_secs(5),
                std::time::Duration::from_secs(65)
            ),
            std::time::Duration::ZERO
        );
    }

    fn temp_node(name: &str) -> Arc<Node> {
        let dir =
            std::env::temp_dir().join(format!("bl-reconnect-test-{}-{}", name, std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        Node::new(&dir, name).expect("建节点")
    }

    /// 自动重连 rig 证据（v2.6.2）：A 经 TCP 连 B 并登记路线与拨号器；
    /// B 侧会话被杀（A 视角为意外中断）后，A 应在退避节奏内自动重连
    /// 成功并在同一会话继续发消息；A 主动断开后则绝不重连。
    #[tokio::test(flavor = "multi_thread", worker_threads = 4)]
    async fn 意外断线自动重连且主动断开不重连() {
        let a = temp_node("重连甲");
        let b = temp_node("重连乙");
        // B 持续监听并接管每条入站连接（模拟对端应用一直在运行）
        let listener = bluelink_transport::listen_tcp("127.0.0.1:0").await.unwrap();
        let port = listener.local_addr().unwrap().port();
        let addr = format!("127.0.0.1:{port}");
        let b_host = b.clone();
        let accept_alive = Arc::new(AtomicBool::new(true));
        let alive2 = accept_alive.clone();
        tokio::spawn(async move {
            while alive2.load(Ordering::Relaxed) {
                match bluelink_transport::accept_tcp(&listener).await {
                    Ok(conn) => {
                        let _ = b_host.attach(conn, true, "").await;
                    }
                    Err(_) => break,
                }
            }
        });
        // A 的拨号器：按 tcp 路线回拨（与应用层拨号器同构的最小版）
        let dialer: ReconnectDialer = Arc::new(|node, target, gen| {
            Box::pin(async move {
                let addr = target
                    .route
                    .strip_prefix("tcp:")
                    .ok_or("路线错误")?
                    .to_string();
                let conn = bluelink_transport::connect_tcp(&addr)
                    .await
                    .map_err(|e| e.to_string())?;
                if !node.reconnect_should_continue(gen) {
                    drop(conn);
                    return Err("已取消".to_string());
                }
                node.attach(conn, false, &target.code)
                    .await
                    .map_err(|e| e.to_string())?;
                Ok(())
            })
        });
        a.set_reconnect_dialer(dialer).await;
        // A 首次连接（登记路线 → attach 消费为重连目标）
        a.set_pending_route(format!("tcp:{addr}")).await;
        let conn = bluelink_transport::connect_tcp(&addr).await.unwrap();
        let code = bluelink_domain::connection_code(&b.device_id);
        a.attach(conn, false, &code).await.unwrap();
        assert!(a.is_connected().await);
        a.send_text("断前消息", None).await.unwrap();
        // B 侧杀掉会话（走 Fault 收尾、不发 Goodbye，模拟进程被杀/
        // 链路被拔）：A 收到 EOF = 意外中断，应触发自动重连。
        // 注：v2.6.6 起不能再用 b.disconnect() 模拟意外——那是用户
        // 主动断开、会先发 Goodbye，A 按 #17 本就不许重连（见下方
        // 双向验证段）。
        let b_session = b.peer.lock().await.clone().expect("B 应有会话");
        b.end_session(&b_session, "测试模拟意外中断", SessionEnd::Fault)
            .await;
        // 退避首拍 2 秒 + 拨号，给足 20 秒观察窗
        let mut reconnected = false;
        for _ in 0..40 {
            tokio::time::sleep(std::time::Duration::from_millis(500)).await;
            if a.is_connected().await && b.is_connected().await {
                reconnected = true;
                break;
            }
        }
        assert!(reconnected, "意外断线后 20 秒内应自动重连成功");
        // 同一会话继续发消息、B 应收到
        a.send_text("重连后消息", None).await.unwrap();
        let mut got = false;
        for _ in 0..20 {
            tokio::time::sleep(std::time::Duration::from_millis(300)).await;
            let msgs = b
                .storage
                .list_messages(&format!("peer-{}", a.device_id), None, 50)
                .unwrap_or_default();
            if msgs.iter().any(|m| m.body == "重连后消息") {
                got = true;
                break;
            }
        }
        assert!(got, "重连后消息应送达对端");
        // A 主动断开：绝不触发重连（等过首拍退避 2 秒再断言）
        a.disconnect().await;
        tokio::time::sleep(std::time::Duration::from_secs(6)).await;
        assert!(!a.is_connected().await, "用户主动断开后不许自动重连");
        // #17 双向验证（v2.6.6，上轮盲区补验）：重新连上后改由 B
        // 用户主动断开——B 的 disconnect 会先发 Goodbye，A 收到后
        // 本次断开必须按「对方主动断开」分类、绝不自动连回。
        a.set_pending_route(format!("tcp:{addr}")).await;
        let conn = bluelink_transport::connect_tcp(&addr).await.unwrap();
        a.attach(conn, false, &code).await.unwrap();
        assert!(a.is_connected().await && b.is_connected().await);
        b.disconnect().await;
        tokio::time::sleep(std::time::Duration::from_secs(6)).await;
        assert!(
            !a.is_connected().await,
            "对方主动断开（Goodbye）后不许自动重连（#17）"
        );
        assert!(!b.is_connected().await);
        accept_alive.store(false, Ordering::Relaxed);
    }
