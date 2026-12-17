    use super::*;

    fn temp_node(name: &str) -> (Arc<Node>, PathBuf) {
        let base =
            std::env::temp_dir().join(format!("bl-asset-test-{}-{}", name, std::process::id()));
        let _ = std::fs::remove_dir_all(&base);
        let node = Node::new(&base, "测试机").expect("建节点");
        (node, base)
    }

    #[test]
    fn is_path_under_roots_basic() {
        let roots = vec![PathBuf::from("/data/downloads")];
        // 正常子文件放行（含多级子目录）
        assert!(is_path_under_roots(
            Path::new("/data/downloads/a.jpg"),
            &roots
        ));
        assert!(is_path_under_roots(
            Path::new("/data/downloads/2026-12-17/a.jpg"),
            &roots
        ));
        // 根目录本身放行
        assert!(is_path_under_roots(Path::new("/data/downloads"), &roots));
        // 目录外拒绝
        assert!(!is_path_under_roots(Path::new("/etc/passwd"), &roots));
        assert!(!is_path_under_roots(Path::new("/data/other/a.jpg"), &roots));
        // 兄弟前缀目录拒绝（downloads_evil 不是 downloads 的子目录）
        assert!(!is_path_under_roots(
            Path::new("/data/downloads_evil/a.jpg"),
            &roots
        ));
        // 多根：落在第二根下放行、落在根外拒绝
        let roots2 = vec![PathBuf::from("/a"), PathBuf::from("/b")];
        assert!(is_path_under_roots(Path::new("/b/x"), &roots2));
        assert!(!is_path_under_roots(Path::new("/c/x"), &roots2));
    }

    #[test]
    fn node_allows_download_dir_and_registered_paths() {
        let (node, base) = temp_node("allow");
        let dl = node.download_dir();
        // 接收目录下的文件放行
        let recv = dl.join("2026-12-17").join("pic.jpg");
        std::fs::create_dir_all(recv.parent().unwrap()).unwrap();
        std::fs::write(&recv, b"x").unwrap();
        assert!(node.is_asset_allowed(&recv));
        // 目录外文件拒绝
        let outside = base.join("other").join("evil.txt");
        std::fs::create_dir_all(outside.parent().unwrap()).unwrap();
        std::fs::write(&outside, b"x").unwrap();
        assert!(!node.is_asset_allowed(&outside));
        // 兄弟前缀目录拒绝
        let sib = base.join("downloads_evil").join("x.jpg");
        std::fs::create_dir_all(sib.parent().unwrap()).unwrap();
        std::fs::write(&sib, b"x").unwrap();
        assert!(!node.is_asset_allowed(&sib));
        // 登记后放行（模拟已发送文件的原路径）
        node.register_asset_path(&outside);
        assert!(node.is_asset_allowed(&outside));
        // 不存在的文件拒绝（规范化失败）
        assert!(!node.is_asset_allowed(&base.join("no-such-file.jpg")));
        let _ = std::fs::remove_dir_all(&base);
    }

    #[test]
    #[cfg(unix)]
    fn node_rejects_symlink_escape() {
        use std::os::unix::fs::symlink;
        let (node, base) = temp_node("symlink");
        let dl = node.download_dir();
        let outside = base.join("secret.txt");
        std::fs::write(&outside, b"s").unwrap();
        let link = dl.join("link.txt");
        symlink(&outside, &link).unwrap();
        // 链接在接收目录内，但规范化后指向目录外，必须拒绝
        assert!(!node.is_asset_allowed(&link));
        let _ = std::fs::remove_dir_all(&base);
    }

    #[test]
    fn node_preloads_registered_paths_from_db() {
        let (node, base) = temp_node("preload");
        // 模拟一条已发送文件的记录（原路径在接收目录外）
        let sent = base.join("photos").join("sent.jpg");
        std::fs::create_dir_all(sent.parent().unwrap()).unwrap();
        std::fs::write(&sent, b"x").unwrap();
        node.storage
            .save_file(&FileMeta {
                id: "f-preload".to_string(),
                name: "sent.jpg".to_string(),
                size: 1,
                sha256: String::new(),
                path: sent.to_string_lossy().to_string(),
                mime: None,
            })
            .unwrap();
        // 重建节点：预热应把该路径记入白名单
        drop(node);
        let node2 = Node::new(&base, "测试机").expect("重建节点");
        assert!(node2.is_asset_allowed(&sent));
        let _ = std::fs::remove_dir_all(&base);
    }
