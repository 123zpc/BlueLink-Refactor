    use super::*;

    // 「保存全部图片」：按组内顺序存为 1、2、3…（保留原扩展名）；
    // 成员文件缺失时跳过且不补号错位（第 2 张缺失 → 只有 1.jpg 与 3.jpg）。
    #[test]
    fn 保存全部图片按序命名且缺失不补号() {
        let base = std::env::temp_dir().join(format!("bl-group-test-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&base);
        let node = Node::new(&base, "测试机").expect("建节点");
        let dl = node.download_dir();
        std::fs::create_dir_all(&dl).unwrap();
        let mut items = Vec::new();
        for (i, name) in ["a.jpg", "b.png", "c.jpg"].iter().enumerate() {
            let fid = format!("file-{i}");
            let p = dl.join(name);
            if i != 1 {
                std::fs::write(&p, format!("data-{i}")).unwrap();
            }
            node.storage
                .save_file(&FileMeta {
                    id: fid.clone(),
                    name: name.to_string(),
                    size: 6,
                    sha256: String::new(),
                    path: p.to_string_lossy().to_string(),
                    mime: None,
                })
                .unwrap();
            items.push(GroupItem {
                msg_id: format!("m-{i}"),
                file_id: fid,
                name: name.to_string(),
                size: 6,
                sha256: String::new(),
                idx: i as u32,
            });
        }
        node.storage
            .create_conversation(&Conversation {
                id: "conv-1".to_string(),
                kind: ConversationKind::Peer,
                peer_device_id: None,
                title: "对端".to_string(),
                draft: String::new(),
                last_read_id: None,
                created_at: 0,
            })
            .unwrap();
        node.storage
            .insert_message(&Message {
                id: "g1".to_string(),
                conversation_id: "conv-1".to_string(),
                sender: Sender::Peer,
                kind: MessageKind::ImageGroup,
                body: group_manifest_json(&items),
                file_id: None,
                reply_to: None,
                status: MessageStatus::Received,
                created_at: 0,
                seq: 0,
            })
            .unwrap();
        let out = base.join("out");
        let (ok, total) = node.save_group_images("g1", &out).expect("保存");
        assert_eq!((ok, total), (2, 3));
        assert!(out.join("1.jpg").exists());
        assert!(!out.join("2.png").exists(), "缺失成员不落盘也不补号");
        assert!(out.join("3.jpg").exists());
        assert_eq!(
            std::fs::read_to_string(out.join("3.jpg")).unwrap(),
            "data-2",
            "序号与内容对应组内顺序"
        );
        let _ = std::fs::remove_dir_all(&base);
    }
