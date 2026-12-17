    use super::*;

    fn temp_node(name: &str) -> (Arc<Node>, PathBuf) {
        let base =
            std::env::temp_dir().join(format!("bl-p01-test-{}-{}", name, std::process::id()));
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

    fn test_session() -> (Arc<PeerSession>, bluelink_transport::Conn) {
        let (conn, peer_conn) = bluelink_transport::loopback_pair();
        let session = Arc::new(PeerSession {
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
        });
        (session, peer_conn)
    }

    /// 对端回的拒收帧：先 FileCancel、再 FileAccept（已全收），
    /// 与整组已取消的拒收舞步一致。
    async fn expect_reject(peer_conn: &mut bluelink_transport::Conn) {
        let frame = peer_conn.recv().await.expect("应收到拒收帧");
        assert!(matches!(frame, Frame::Control(Control::FileCancel { .. })));
        let frame = peer_conn.recv().await.expect("应收到已全收确认");
        assert!(matches!(frame, Frame::Control(Control::FileAccept { .. })));
    }

    #[test]
    fn 传输id只认安全字符() {
        // 本机派生格式（derive_transfer_id 产出，36 位 UUID 形）
        assert!(is_safe_transfer_id("a1b2c3d4-e5f6-7890-abcd-ef1234567890"));
        assert!(is_safe_transfer_id("abc-DEF_123"));
        assert!(is_safe_transfer_id(&"a".repeat(128)));
        assert!(!is_safe_transfer_id(""));
        assert!(!is_safe_transfer_id("../escape"));
        assert!(!is_safe_transfer_id("..\\escape"));
        assert!(!is_safe_transfer_id("a/b"));
        assert!(!is_safe_transfer_id("a b"));
        assert!(!is_safe_transfer_id("a.b"));
        assert!(!is_safe_transfer_id(&"a".repeat(129)));
    }

    #[test]
    fn 文件名只留末段穿越全拦() {
        assert_eq!(
            sanitize_received_filename("../../evil.exe").unwrap(),
            "evil.exe"
        );
        assert_eq!(
            sanitize_received_filename("C:\\Windows\\System32\\a.dll").unwrap(),
            "a.dll"
        );
        assert_eq!(sanitize_received_filename("/etc/passwd").unwrap(), "passwd");
        assert_eq!(
            sanitize_received_filename("dir/sub/报告 2026.tar.gz").unwrap(),
            "报告 2026.tar.gz"
        );
        assert_eq!(
            sanitize_received_filename("报告 2026.tar.gz").unwrap(),
            "报告 2026.tar.gz"
        );
        assert_eq!(
            sanitize_received_filename("a b c.txt").unwrap(),
            "a b c.txt"
        );
        assert!(sanitize_received_filename("..").is_err());
        assert!(sanitize_received_filename(".").is_err());
        assert!(sanitize_received_filename("").is_err());
        assert!(sanitize_received_filename("   ").is_err());
        assert!(sanitize_received_filename("../").is_err());
        assert!(sanitize_received_filename("..\\").is_err());
    }

    #[test]
    fn windows保留设备名加前缀() {
        assert_eq!(sanitize_received_filename("CON").unwrap(), "_CON");
        assert_eq!(sanitize_received_filename("con.txt").unwrap(), "_con.txt");
        assert_eq!(sanitize_received_filename("NUL").unwrap(), "_NUL");
        assert_eq!(sanitize_received_filename("com1").unwrap(), "_com1");
        assert_eq!(sanitize_received_filename("LPT9.dat").unwrap(), "_LPT9.dat");
        // 非保留名不动（词干不等于保留名）
        assert_eq!(
            sanitize_received_filename("CONCERT.mp3").unwrap(),
            "CONCERT.mp3"
        );
        assert_eq!(sanitize_received_filename("mycon").unwrap(), "mycon");
    }

    #[tokio::test]
    async fn 恶意传输id不落盘() {
        let (node, base) = temp_node("恶意id");
        let (session, mut peer_conn) = test_session();
        node.on_file_offer(
            &session,
            "../../escape".to_string(),
            "m1".to_string(),
            "a.txt".to_string(),
            4,
            "sha".to_string(),
            None,
            None,
            false,
        )
        .await
        .expect("拒收不应报错");
        // 接收账未建
        assert!(!node.recv_files.lock().await.contains_key("../../escape"));
        // 目录外无文件：修前这里会在 base 下生成 escape.part
        assert!(!base.join("escape.part").exists());
        assert!(!base.join("downloads").join("escape.part").exists());
        // 对端收到拒收舞步（FileCancel + 已全收 FileAccept）
        expect_reject(&mut peer_conn).await;
        let _ = std::fs::remove_dir_all(&base);
    }

    #[tokio::test]
    async fn 恶意文件名只留末段落盘不越界() {
        let (node, base) = temp_node("恶意名");
        let (session, _peer_conn) = test_session();
        node.on_file_offer(
            &session,
            "tid-1".to_string(),
            "m1".to_string(),
            "../../evil.exe".to_string(),
            4,
            "sha".to_string(),
            None,
            None,
            false,
        )
        .await
        .expect("净化后应正常接收");
        // 接收账里存的是净化后的名字，.part 在接收目录内
        let guard = node.recv_files.lock().await;
        let st = guard.get("tid-1").expect("接收账已建");
        assert_eq!(st.name, "evil.exe");
        assert!(st.part_path.starts_with(node.download_dir()));
        assert!(!base.join("evil.exe").exists());
        drop(guard);
        let _ = std::fs::remove_dir_all(&base);
    }

    #[tokio::test]
    async fn 无名可取的文件名直接拒收() {
        let (node, base) = temp_node("无名");
        let (session, mut peer_conn) = test_session();
        node.on_file_offer(
            &session,
            "tid-2".to_string(),
            "m1".to_string(),
            "..".to_string(),
            4,
            "sha".to_string(),
            None,
            None,
            false,
        )
        .await
        .expect("拒收不应报错");
        assert!(!node.recv_files.lock().await.contains_key("tid-2"));
        assert!(!base.join("downloads").join("tid-2.part").exists());
        expect_reject(&mut peer_conn).await;
        let _ = std::fs::remove_dir_all(&base);
    }

    #[tokio::test]
    async fn 合法中文名正常落盘() {
        let (node, base) = temp_node("中文名");
        let (session, _peer_conn) = test_session();
        let data: &[u8] = b"hello bluelink";
        let mut hasher = Sha256::new();
        hasher.update(data);
        let sha = format!("{:x}", hasher.finalize());
        let name = "报告 2026.tar.gz";
        node.on_file_offer(
            &session,
            "tid-ok".to_string(),
            "m1".to_string(),
            name.to_string(),
            data.len() as u64,
            sha,
            None,
            None,
            false,
        )
        .await
        .expect("要约");
        node.on_file_chunk(
            &session,
            FileChunk {
                transfer_id: "tid-ok".to_string(),
                offset: 0,
                compression: COMP_NONE,
                data: data.to_vec(),
            },
        )
        .await
        .expect("分片");
        node.on_file_done(&session, "tid-ok".to_string(), None)
            .await
            .expect("收尾");
        // 落在接收目录下按日分夹，内容一致
        let landed = node
            .download_dir()
            .join(receive_date_dir_name(now_ms()))
            .join(name);
        assert!(landed.exists(), "中文名文件应落盘：{}", landed.display());
        assert_eq!(std::fs::read(&landed).unwrap(), data);
        let _ = std::fs::remove_dir_all(&base);
    }

    // --- P1-4：set_len 上限（MAX_RECV_FILE_SIZE = 10GB）---

    #[test]
    fn 文件大小上限边界() {
        assert!(is_acceptable_file_size(0));
        assert!(is_acceptable_file_size(4));
        assert!(is_acceptable_file_size(MAX_RECV_FILE_SIZE - 1));
        assert!(is_acceptable_file_size(MAX_RECV_FILE_SIZE));
        assert!(!is_acceptable_file_size(MAX_RECV_FILE_SIZE + 1));
        assert!(!is_acceptable_file_size(5 * 1024 * 1024 * 1024 * 1024));
        assert!(!is_acceptable_file_size(u64::MAX));
    }

    #[tokio::test]
    async fn 谎报5tb文件要约拒收不落盘() {
        let (node, base) = temp_node("谎报大");
        let (session, mut peer_conn) = test_session();
        node.on_file_offer(
            &session,
            "tid-big".to_string(),
            "m1".to_string(),
            "movie.mkv".to_string(),
            5 * 1024 * 1024 * 1024 * 1024,
            "sha".to_string(),
            None,
            None,
            false,
        )
        .await
        .expect("拒收不应报错");
        // 接收账未建、.part 未落盘
        assert!(!node.recv_files.lock().await.contains_key("tid-big"));
        assert!(!node.download_dir().join("tid-big.part").exists());
        // 对端收到拒收舞步（FileCancel + 已全收 FileAccept）
        expect_reject(&mut peer_conn).await;
        let _ = std::fs::remove_dir_all(&base);
    }

    #[tokio::test]
    async fn 上限整10gb文件正常接收() {
        let (node, base) = temp_node("上限整");
        let (session, _peer_conn) = test_session();
        node.on_file_offer(
            &session,
            "tid-max".to_string(),
            "m1".to_string(),
            "big.bin".to_string(),
            MAX_RECV_FILE_SIZE,
            "sha".to_string(),
            None,
            None,
            false,
        )
        .await
        .expect("上限内应正常接收");
        // 接收账已建、.part 已预占（稀疏文件，不实际占块）
        let guard = node.recv_files.lock().await;
        let st = guard.get("tid-max").expect("接收账已建");
        assert_eq!(st.total, MAX_RECV_FILE_SIZE);
        assert!(st.part_path.exists());
        assert_eq!(
            std::fs::metadata(&st.part_path).unwrap().len(),
            MAX_RECV_FILE_SIZE
        );
        drop(guard);
        let _ = std::fs::remove_dir_all(&base);
    }

    #[tokio::test]
    async fn 超大更新包要约同样拒收() {
        // 上限在 id/名校验后、组清单落库前统一检查，更新包不例外
        // （官方包远小于上限，正常更新不受影响）。
        let (node, base) = temp_node("超大包");
        let (session, mut peer_conn) = test_session();
        node.on_file_offer(
            &session,
            "tid-upd".to_string(),
            "m1".to_string(),
            "update-package.bin".to_string(),
            11 * 1024 * 1024 * 1024,
            "sha".to_string(),
            None,
            None,
            true,
        )
        .await
        .expect("拒收不应报错");
        assert!(!node.recv_files.lock().await.contains_key("tid-upd"));
        assert!(!node.download_dir().join("tid-upd.part").exists());
        expect_reject(&mut peer_conn).await;
        let _ = std::fs::remove_dir_all(&base);
    }
