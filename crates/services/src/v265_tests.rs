use super::*;

/// #13 日期分夹名：UTC+8 口径下与日历一致（含跨年/闰年边界）。
#[test]
fn 接收日期目录名正确() {
    assert_eq!(receive_date_dir_name(0), "1970-01-01");
    // 2026-11-22 12:00 UTC = 北京时间 20:00，仍是 22 日
    assert_eq!(receive_date_dir_name(1_795_348_800_000), "2026-11-22");
    // 2026-11-22 17:00 UTC = 北京时间 23 日 01:00，跨日
    assert_eq!(receive_date_dir_name(1_795_366_800_000), "2026-11-23");
    // 2024-02-29 闰日（2024-02-29 12:00 UTC）
    assert_eq!(receive_date_dir_name(1_709_208_000_000), "2024-02-29");
}

/// #12 排空语义的地基：loopback 连接 send 后 outbound_lag 必须归零
/// （直连流 flush 即交付），服务层据此才敢进「校验中」。
#[tokio::test]
async fn 环回连接出站滞留归零() {
    let (a, b) = bluelink_transport::loopback_pair();
    a.send(&Frame::Control(Control::Ping)).await.unwrap();
    assert_eq!(a.outbound_lag(), 0);
    assert_eq!(b.recv().await.unwrap(), Frame::Control(Control::Ping));
    assert!(b.last_inbound_byte_ms() > 0, "入站字节活动应被记录");
}

/// v1.5.3：BLE 链路发文件使用 8 KB 分片（而非 64 KB），并在发送端取消时
/// 立刻终止发片循环并向对端送出 FileCancel。
#[tokio::test]
async fn ble_发送使用8kb分片且取消立即通知对端() {
    let base = std::env::temp_dir().join(format!("bl-v153-ble-cancel-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&base);
    let node = Node::new(&base, "win-sender").expect("建节点");
    let file_path = base.join("payload.bin");
    // 128 KB 不可压缩伪随机载荷，确保触发多片 8 KB 发送并在传输中取消
    let mut seed: u32 = 0x1530;
    let payload: Vec<u8> = (0..(128 * 1024))
        .map(|_| {
            seed = seed.wrapping_mul(1664525).wrapping_add(1013904223);
            (seed >> 16) as u8
        })
        .collect();
    std::fs::write(&file_path, &payload).unwrap();

    let (a_io, b_io) = tokio::io::duplex(256 * 1024);
    let conn_a = bluelink_transport::Conn::new(a_io, "ble:mac-receiver".into());
    let conn_b = bluelink_transport::Conn::new(b_io, "ble:win-sender".into());
    assert!(conn_a.is_ble());

    let node_attach = node.clone();
    let attach_task =
        tokio::spawn(async move { node_attach.attach(conn_a, false, "123456").await });
    // 模拟对端完成握手
    match conn_b.recv().await.unwrap() {
        Frame::Control(Control::Hello { .. }) => {}
        other => panic!("期望 Hello，实际 {other:?}"),
    }
    conn_b
        .send(&Frame::Control(Control::HelloAck {
            device_id: "mac-dev-1".into(),
            device_name: "Mac-M2".into(),
            accepted: true,
            reason: None,
            app_version: "1.5.3".into(),
            relay_update: false,
            relay_update_v2: false,
        }))
        .await
        .unwrap();
    attach_task.await.unwrap().expect("握手应成功");

    let node_send = node.clone();
    let send_path = file_path.clone();
    let send_task = tokio::spawn(async move { node_send.send_file(&send_path, None).await });

    // 收要约（跳过握手后自动同步的 ClipboardState 等控制帧）并同意接收
    let (tid, mid) = loop {
        match tokio::time::timeout(std::time::Duration::from_secs(2), conn_b.recv()).await {
            Ok(Ok(Frame::Control(Control::FileOffer {
                transfer_id,
                msg_id,
                ..
            }))) => break (transfer_id, msg_id),
            Ok(Ok(Frame::Control(Control::ClipboardState { .. }))) => continue,
            other => panic!("期望 FileOffer，实际 {other:?}"),
        }
    };
    conn_b
        .send(&Frame::Control(Control::FileAccept {
            transfer_id: tid.clone(),
            received: vec![],
        }))
        .await
        .unwrap();

    // 首片长度必须为 8 KB（而非 64 KB）
    match conn_b.recv().await.unwrap() {
        Frame::Chunk(ch) => {
            assert_eq!(ch.transfer_id, tid);
            assert_eq!(ch.offset, 0);
            assert_eq!(ch.data.len(), 8 * 1024, "BLE 链路单分片应为 8 KB");
        }
        other => panic!("期望首个 8KB FileChunk，实际 {other:?}"),
    }

    // 立即取消传输：对端必须在短时间内收到 FileCancel
    node.cancel_transfer(&tid, &mid).await;
    let mut saw_cancel = false;
    for _ in 0..32 {
        match tokio::time::timeout(std::time::Duration::from_secs(2), conn_b.recv()).await {
            Ok(Ok(Frame::Control(Control::FileCancel { transfer_id }))) if transfer_id == tid => {
                saw_cancel = true;
                break;
            }
            Ok(Ok(Frame::Chunk(ch))) => {
                assert!(ch.data.len() <= 8 * 1024);
            }
            Ok(Ok(_)) => {}
            other => panic!("等待 FileCancel 时异常：{other:?}"),
        }
    }
    assert!(saw_cancel, "取消发送后对端必须收到 FileCancel");
    let _ = send_task.await.unwrap();
    let _ = std::fs::remove_dir_all(&base);
}

/// v1.5.3 跨会话硬锁回归：已连接设备 A 时，后端必须拒绝向设备 B 发送（verify_active_conversation）
/// 或重发设备 B 的失败消息（resend_message），绝不把设备 B 的消息误发给设备 A；
/// 同理对当前已连接设备 A 的发送与重发必须正常放行。
#[tokio::test]
async fn 已连接设备a时拒绝向设备b发送或重发消息() {
    let base = std::env::temp_dir().join(format!("bl-v153-peer-guard-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&base);
    let node = Node::new(&base, "local-host").expect("建节点");

    // 未连接时 active_conversation_info 为 None，verify_active_conversation 报错
    assert!(node.active_conversation_info().await.is_none());
    assert!(node
        .verify_active_conversation(Some("peer-a"))
        .await
        .is_err());

    let (a_io, b_io) = tokio::io::duplex(64 * 1024);
    let conn_a = bluelink_transport::Conn::new(a_io, "tcp:127.0.0.1:7800".into());
    let conn_b = bluelink_transport::Conn::new(b_io, "tcp:127.0.0.1:7801".into());

    let node_attach = node.clone();
    let attach_task =
        tokio::spawn(async move { node_attach.attach(conn_a, false, "123456").await });
    match conn_b.recv().await.unwrap() {
        Frame::Control(Control::Hello { .. }) => {}
        other => panic!("期望 Hello，实际 {other:?}"),
    }
    conn_b
        .send(&Frame::Control(Control::HelloAck {
            device_id: "dev-a".into(),
            device_name: "Device-A".into(),
            accepted: true,
            reason: None,
            app_version: "1.5.3".into(),
            relay_update: false,
            relay_update_v2: false,
        }))
        .await
        .unwrap();
    attach_task.await.unwrap().expect("握手应成功");

    let (conv_a, peer_name) = node
        .active_conversation_info()
        .await
        .expect("连接后应返回活跃会话快照");
    assert_eq!(conv_a, "peer-dev-a");
    assert_eq!(peer_name, "Device-A");

    // 校验活跃会话：A 放行，B 拒绝，None 兼容放行
    assert!(node.verify_active_conversation(Some(&conv_a)).await.is_ok());
    assert!(node.verify_active_conversation(None).await.is_ok());
    let err = node
        .verify_active_conversation(Some("peer-dev-b"))
        .await
        .expect_err("已连 A 时指定 B 必须被拒绝");
    assert!(
        err.to_string().contains("当前连接的不是该设备"),
        "错误信息应明确说明不是当前设备：{err}"
    );

    // 构造设备 B 的历史会话与失败消息
    let conv_b = "peer-dev-b".to_string();
    node.storage
        .create_conversation(&Conversation {
            id: conv_b.clone(),
            kind: ConversationKind::Peer,
            peer_device_id: Some("dev-b".into()),
            title: "Device-B".into(),
            draft: String::new(),
            last_read_id: None,
            created_at: now_ms(),
        })
        .unwrap();
    let msg_b = Message {
        id: "msg-fail-b".into(),
        conversation_id: conv_b.clone(),
        sender: Sender::Me,
        kind: MessageKind::Text,
        body: "发给B的失败消息".into(),
        file_id: None,
        reply_to: None,
        status: MessageStatus::Failed,
        created_at: now_ms(),
        seq: 0,
        category_color: None,
        category_note: None,
    };
    node.storage.insert_message(&msg_b).unwrap();

    // 重发设备 B 的失败消息：必须被后端硬拒，且状态保持 Failed
    let resend_err = node
        .resend_message(&msg_b.id)
        .await
        .expect_err("已连 A 时重发 B 的消息必须被拒");
    assert!(
        resend_err.to_string().contains("其他设备会话"),
        "重发拒绝原因应明确：{resend_err}"
    );
    let stored_b = node.storage.get_message(&msg_b.id).unwrap().unwrap();
    assert_eq!(stored_b.status, MessageStatus::Failed);

    // 服务层直调跨会话硬锁：绕过 Tauri 命令直接调 Node::send_* 也必须全部被拒绝，且不向 A 发任何帧
    let dummy_file = base.join("dummy.txt");
    std::fs::write(&dummy_file, b"hello").unwrap();
    let txt_err = node
        .send_text("误发给B", None, Some(&conv_b))
        .await
        .expect_err("已连 A 时 send_text 指定 B 必须被服务层拒绝");
    assert!(
        txt_err.to_string().contains("当前连接的不是该设备"),
        "send_text 拒绝原因应明确：{txt_err}"
    );
    let file_err = node
        .send_file(&dummy_file, Some(&conv_b))
        .await
        .expect_err("已连 A 时 send_file 指定 B 必须被服务层拒绝");
    assert!(
        file_err.to_string().contains("当前连接的不是该设备"),
        "send_file 拒绝原因应明确：{file_err}"
    );
    let batch_err = node
        .send_files_batch(std::slice::from_ref(&dummy_file), Some(&conv_b))
        .await
        .expect_err("已连 A 时 send_files_batch 指定 B 必须被服务层拒绝");
    assert!(
        batch_err.to_string().contains("当前连接的不是该设备"),
        "send_files_batch 拒绝原因应明确：{batch_err}"
    );
    let group_err = node
        .send_image_group(&[dummy_file.clone(), dummy_file.clone()], Some(&conv_b))
        .await
        .expect_err("已连 A 时 send_image_group 指定 B 必须被服务层拒绝");
    assert!(
        group_err.to_string().contains("当前连接的不是该设备"),
        "send_image_group 拒绝原因应明确：{group_err}"
    );
    node.send_typing(true, Some(&conv_b)).await;

    // 排干握手后的控制帧（如 ClipboardState），确认 A 没收到 B 的 ChatText 或 Typing
    let msg_a = Message {
        id: "msg-fail-a".into(),
        conversation_id: conv_a.clone(),
        sender: Sender::Me,
        kind: MessageKind::Text,
        body: "发给A的重发消息".into(),
        file_id: None,
        reply_to: None,
        status: MessageStatus::Failed,
        created_at: now_ms(),
        seq: 0,
        category_color: None,
        category_note: None,
    };
    node.storage.insert_message(&msg_a).unwrap();
    node.resend_message(&msg_a.id)
        .await
        .expect("重发当前已连接设备 A 的失败消息应成功");

    let mut saw_a = false;
    for _ in 0..8 {
        match tokio::time::timeout(std::time::Duration::from_secs(2), conn_b.recv()).await {
            Ok(Ok(Frame::Control(Control::Typing { .. }))) => {
                panic!("绝不能把设备 B 会话的 Typing 状态发给设备 A");
            }
            Ok(Ok(Frame::Control(Control::ChatText { msg_id, text, .. }))) => {
                assert_ne!(msg_id, msg_b.id, "绝不能把设备 B 的消息发给设备 A");
                if msg_id == msg_a.id {
                    assert_eq!(text, "发给A的重发消息");
                    saw_a = true;
                    break;
                }
            }
            Ok(Ok(_)) => continue,
            other => panic!("等待 A 的重发文本帧异常：{other:?}"),
        }
    }
    assert!(saw_a, "设备 A 应收到属于自己的重发消息");
    let _ = std::fs::remove_dir_all(&base);
}

/// v1.5.3 文件保存地址与打开/改名路径加固回归：
/// 1. `set_download_dir` 拒绝普通文件路径，接受可写目录并持久化；
/// 2. `unique_land_path` 同日同名文件自动分配 `stem (1).ext`、`stem (2).ext`，不覆盖旧文件；
/// 3. `rename_message_file` 对自定义接收目录下的文件同步改磁盘名；
/// 4. `is_same_file_path` 正确识别同一文件（含相对/冗余路径），避免另存为截断为 0 字节。
#[test]
fn 保存目录可写校验_同名去重_改名与同路径保护() {
    let base = std::env::temp_dir().join(format!("bl-v153-save-path-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&base);
    std::fs::create_dir_all(&base).unwrap();
    let node = Node::new(&base.join("data"), "local-host").expect("建节点");

    // 1. 传一个普通文件路径给 set_download_dir 必须被拒，不影响原目录
    let not_a_dir = base.join("plain-file.txt");
    std::fs::write(&not_a_dir, b"abc").unwrap();
    let orig_dl = node.download_dir();
    assert!(node.set_download_dir(Some(&not_a_dir)).is_err());
    assert_eq!(node.download_dir(), orig_dl);

    // 切换到合法自定义下载目录
    let custom_dl = base.join("custom-downloads");
    let eff = node.set_download_dir(Some(&custom_dl)).unwrap();
    assert_eq!(eff, custom_dl);
    assert_eq!(node.download_dir(), custom_dl);

    // 2. 同日同名去重：不覆盖已有文件
    let day_dir = custom_dl.join("2027-01-01");
    std::fs::create_dir_all(&day_dir).unwrap();
    let first = unique_land_path(&day_dir, "report.pdf").unwrap();
    assert_eq!(first, day_dir.join("report.pdf"));
    std::fs::write(&first, b"v1").unwrap();
    let second = unique_land_path(&day_dir, "report.pdf").unwrap();
    assert_eq!(second, day_dir.join("report (1).pdf"));
    std::fs::write(&second, b"v2").unwrap();
    let third = unique_land_path(&day_dir, "report.pdf").unwrap();
    assert_eq!(third, day_dir.join("report (2).pdf"));
    assert_eq!(std::fs::read(&first).unwrap(), b"v1");

    // 3. 自定义保存目录下的文件改名必须同步改磁盘文件
    let conv_id = "peer-dev-rename".to_string();
    node.storage
        .create_conversation(&Conversation {
            id: conv_id.clone(),
            kind: ConversationKind::Peer,
            peer_device_id: Some("dev-rename".into()),
            title: "Peer".into(),
            draft: String::new(),
            last_read_id: None,
            created_at: now_ms(),
        })
        .unwrap();
    let orig_file = day_dir.join("old.txt");
    std::fs::write(&orig_file, b"hello").unwrap();
    let fid = "fid-custom-rename".to_string();
    node.storage
        .save_file(&FileMeta {
            id: fid.clone(),
            name: "old.txt".into(),
            size: 5,
            sha256: "deadbeef".into(),
            path: orig_file.to_string_lossy().to_string(),
            mime: None,
        })
        .unwrap();
    let mid = "mid-custom-rename".to_string();
    node.storage
        .insert_message(&Message {
            id: mid.clone(),
            conversation_id: conv_id,
            sender: Sender::Peer,
            kind: MessageKind::File,
            body: "old.txt".into(),
            file_id: Some(fid.clone()),
            reply_to: None,
            status: MessageStatus::Received,
            created_at: now_ms(),
            seq: 0,
            category_color: None,
            category_note: None,
        })
        .unwrap();
    let renamed = node.rename_message_file(&mid, "renamed.txt").unwrap();
    assert_eq!(renamed, "renamed.txt");
    let renamed_path = day_dir.join("renamed.txt");
    assert!(
        renamed_path.exists(),
        "自定义保存目录下的文件应同步改磁盘名"
    );
    assert!(!orig_file.exists());
    assert_eq!(
        node.storage.get_file(&fid).unwrap().unwrap().path,
        renamed_path.to_string_lossy()
    );

    // 4. is_same_file_path 识别同文件与不同文件
    assert!(is_same_file_path(
        &renamed_path,
        &day_dir.join(".").join("renamed.txt")
    ));
    assert!(!is_same_file_path(&renamed_path, &first));

    let _ = std::fs::remove_dir_all(&base);
}
