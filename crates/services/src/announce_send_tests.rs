    use super::*;

    fn temp_node(name: &str) -> (Arc<Node>, PathBuf) {
        let base =
            std::env::temp_dir().join(format!("bl-announce-test-{}-{}", name, std::process::id()));
        let _ = std::fs::remove_dir_all(&base);
        let node = Node::new(&base, "测试机").expect("建节点");
        node.storage
            .create_conversation(&Conversation {
                id: "conv-t".to_string(),
                kind: ConversationKind::Peer,
                peer_device_id: Some("peer-dev".to_string()),
                title: "对端".to_string(),
                draft: String::new(),
                last_read_id: None,
                created_at: 0,
            })
            .unwrap();
        (node, base)
    }

    fn test_session() -> Arc<PeerSession> {
        let (conn, _peer_conn) = bluelink_transport::loopback_pair();
        Arc::new(PeerSession {
            conn: Arc::new(conn),
            peer: Device {
                device_id: "peer-dev".to_string(),
                name: "对端".to_string(),
                code: "000000".to_string(),
                last_seen: 0,
            },
            conversation_id: "conv-t".to_string(),
            last_inbound_ms: AtomicU64::new(0),
            peer_goodbye: AtomicBool::new(false),
            peer_app_version: String::new(),
            peer_relay_update: false,
            peer_relay_update_v2: false,
        })
    }

    /// QA 267 两段式顺序：宣布返回时消息已落库（Sending）、文件
    /// 记录已在且哈希为空（回写只发生在补全段，与后台算没算完
    /// 无关）；补全后哈希回写、传输 ID 按哈希+对端派生。
    #[tokio::test]
    async fn 宣布先落库上屏补全才回写哈希() {
        let (node, base) = temp_node("顺序");
        let file = base.join("安装包.exe");
        std::fs::write(&file, b"fake-installer-bytes").unwrap();
        let session = test_session();
        let ann = node
            .announce_file_send(&session, &file)
            .await
            .expect("宣布");
        let msg = node
            .storage
            .get_message(&ann.msg_id)
            .unwrap()
            .expect("消息已落库");
        assert_eq!(msg.status, MessageStatus::Sending);
        assert_eq!(msg.kind, MessageKind::File);
        let file_id = msg.file_id.clone().expect("消息带文件 ID");
        assert_eq!(file_id, ann.file_id);
        let meta = node
            .storage
            .get_file(&file_id)
            .unwrap()
            .expect("文件记录已落库");
        assert_eq!(meta.sha256, "", "宣布段不回写哈希");
        assert_eq!(meta.size, 20);
        let prep = node.complete_file_send(&session, ann).await.expect("补全");
        let want_sha = sha256_file(&file).unwrap();
        assert_eq!(prep.sha, want_sha);
        assert_eq!(prep.transfer_id, derive_transfer_id(&want_sha, "peer-dev"));
        let meta = node.storage.get_file(&file_id).unwrap().unwrap();
        assert_eq!(meta.sha256, want_sha, "补全段已回写哈希");
        let _ = std::fs::remove_dir_all(&base);
    }

    /// QA 267 失败收尾：源路径是目录（元数据可读、内容永远读不出，
    /// 失败与机器速度无关）→ 补全报错；按发送失败收尾后消息落
    /// Failed，文件记录保留（重发还能凭路径重试）。
    #[tokio::test]
    async fn 哈希失败消息落失败且记录保留() {
        let (node, base) = temp_node("失败");
        let file = base.join("读不出的.bin");
        std::fs::create_dir(&file).unwrap();
        let session = test_session();
        let ann = node
            .announce_file_send(&session, &file)
            .await
            .expect("宣布");
        let msg_id = ann.msg_id.clone();
        let file_id = ann.file_id.clone();
        let err = node.complete_file_send(&session, ann).await;
        assert!(err.is_err(), "目录读不出内容，哈希必须失败");
        node.fail_file_send_before_start(&msg_id, None);
        let msg = node.storage.get_message(&msg_id).unwrap().unwrap();
        assert_eq!(msg.status, MessageStatus::Failed);
        assert!(
            node.storage.get_file(&file_id).unwrap().is_some(),
            "文件记录保留，重发可凭路径重试"
        );
        let _ = std::fs::remove_dir_all(&base);
    }
