    use super::{fallback_should_show, notify_body};

    /// QA 303 回归：8 秒兜底只在前端从未就绪时亮窗；用户主动藏窗后
    /// 任何定时路径不得复活窗口（实报「关到托盘过一会自己弹出来」）。
    #[test]
    fn fallback_show_only_when_ui_never_ready() {
        // 前端异常从未就绪、用户没藏窗、窗口不可见 → 兜底亮窗
        assert!(fallback_should_show(false, false, false));
        // ui_ready 已调 + 用户藏到托盘 → 8 秒后仍须保持隐藏
        assert!(!fallback_should_show(true, true, false));
        // ui_ready 已调（哪怕没记藏窗标记）→ 不亮
        assert!(!fallback_should_show(true, false, false));
        // 前端未就绪但用户已主动藏窗 → 不复活（托盘点击仍可打开）
        assert!(!fallback_should_show(false, true, false));
        // 窗口本就可见 → 无事可做
        assert!(!fallback_should_show(false, false, true));
    }
    use bluelink_domain::{GroupItem, Message, MessageKind, MessageStatus, Sender};

    fn msg(kind: MessageKind, body: String) -> Message {
        Message {
            id: "t".into(),
            conversation_id: "c".into(),
            sender: Sender::Peer,
            kind,
            body,
            file_id: None,
            reply_to: None,
            status: MessageStatus::Delivered,
            created_at: 0,
            seq: 0,
        }
    }

    /// v1.0.1 回归：图片组通知正文必须是人话摘要，绝不许再漏清单 JSON。
    #[test]
    fn notify_body_imagegroup_is_summary_not_json() {
        let items: Vec<GroupItem> = (0..4)
            .map(|i| GroupItem {
                msg_id: format!("m{i}"),
                file_id: format!("f{i}"),
                name: format!("p{i}.png"),
                size: 10,
                sha256: String::new(),
                idx: i,
            })
            .collect();
        let body = bluelink_domain::group_manifest_json(&items);
        let out = notify_body(&msg(MessageKind::ImageGroup, body));
        assert_eq!(out, "图片组 · 共 4 张");
        assert!(!out.contains("msg_id") && !out.contains('{'));
        // 清单坏掉也只给类型名，不回落原文
        let out = notify_body(&msg(MessageKind::ImageGroup, "{\"v\":1".into()));
        assert_eq!(out, "图片组");
    }

    #[test]
    fn notify_body_file_and_text() {
        assert_eq!(
            notify_body(&msg(MessageKind::File, "截图.PNG".into())),
            "图片 · 截图.PNG"
        );
        assert_eq!(
            notify_body(&msg(MessageKind::File, "报表.xlsx".into())),
            "文件 · 报表.xlsx"
        );
        // 文本：空白折叠后 60 字截断，与前端 msgSummary 同口径
        let long = "一二三四五六七八九十".repeat(8);
        let out = notify_body(&msg(MessageKind::Text, format!("  {long}\n")));
        assert_eq!(out.chars().count(), 61);
        assert!(out.ends_with('…'));
        assert_eq!(
            notify_body(&msg(MessageKind::Text, "你好\n  世界".into())),
            "你好 世界"
        );
    }

    /// QA 270 门控真值表：开发者模式恒启动；有经典蓝牙的平台普通
    /// 模式不启动（本改动的核心）；无经典蓝牙的平台 BLE 是唯一
    /// 通道，普通模式也必须启动，不许被门控误伤。
    #[test]
    fn ble_family_gate_truth_table() {
        use super::ble_family_enabled;
        assert!(ble_family_enabled(true, true));
        assert!(ble_family_enabled(true, false));
        assert!(!ble_family_enabled(false, true));
        assert!(ble_family_enabled(false, false));
    }

    /// FF03-1/FF03-2 令牌槽语义：重叠装填作废旧令牌（先行生成
    /// 重新归停止按钮管辖）；迟到的收尾清槽不许误伤已接管的新
    /// 令牌；本命令收尾清掉自己的令牌，槽不留陈旧值。
    #[test]
    fn ai_cancel_slot_overlap_and_disarm() {
        use super::{arm_cancel_slot, disarm_cancel_slot};
        let rt = tokio::runtime::Runtime::new().unwrap();
        rt.block_on(async {
            let slot: tokio::sync::Mutex<Option<bluelink_ai::CancelToken>> =
                tokio::sync::Mutex::new(None);
            let a = arm_cancel_slot(&slot).await;
            let b = arm_cancel_slot(&slot).await;
            assert!(a.is_cancelled(), "新命令接管时旧令牌应被作废");
            assert!(!b.is_cancelled(), "新令牌不应被误伤");
            // 先行命令此刻才收尾：清的是旧令牌，不许动槽里的新令牌
            disarm_cancel_slot(&slot, &a).await;
            assert!(slot.lock().await.is_some(), "迟到的清槽不应清掉新令牌");
            // 当前命令收尾：清掉自己，槽回空
            disarm_cancel_slot(&slot, &b).await;
            assert!(slot.lock().await.is_none(), "本命令收尾应清掉自己的令牌");
        });
    }

    /// QA 284：安装包类型只认 exe（NSIS）/msi，大小写不敏感，
    /// 其余扩展名与无扩展名一律拒绝——启动方式按类型分流，认错
    /// 类型等于用错参数口径。
    #[test]
    fn qa284_installer_kind_by_extension() {
        use super::installer_kind;
        use std::path::Path;
        assert_eq!(
            installer_kind(Path::new("BlueLink_1.1.11_x64-setup.exe")),
            Some(super::InstallerKind::Nsis)
        );
        assert_eq!(
            installer_kind(Path::new("BlueLink_1.1.11_x64_en-US.msi")),
            Some(super::InstallerKind::Msi)
        );
        assert_eq!(
            installer_kind(Path::new("SETUP.EXE")),
            Some(super::InstallerKind::Nsis)
        );
        assert_eq!(installer_kind(Path::new("update.zip")), None);
        assert_eq!(installer_kind(Path::new("noext")), None);
    }

    /// QA 284：可写性探针——真实临时目录可写、不存在的目录不可写；
    /// 探针文件测后必须清掉，不许在目标目录留垃圾。
    #[test]
    fn qa284_dir_writable_probe() {
        use super::dir_writable;
        let dir = std::env::temp_dir().join(format!("bl-qa284-probe-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        assert!(dir_writable(&dir), "临时目录应可写");
        let leftovers: Vec<_> = std::fs::read_dir(&dir)
            .unwrap()
            .filter_map(|e| e.ok())
            .collect();
        assert!(leftovers.is_empty(), "探针文件应已自清");
        std::fs::remove_dir(&dir).ok();
        assert!(!dir_writable(&dir), "不存在的目录应判不可写");
    }

    /// QA 284：NSIS 参数口径与 updater 插件 Passive 一致（/P
    /// /UPDATE /R），有原启动参数时才追加 /ARGS 续传。
    #[test]
    fn qa284_nsis_args_match_plugin_passive() {
        use super::nsis_update_args;
        assert_eq!(nsis_update_args(&[]), vec!["/P", "/UPDATE", "/R"]);
        assert_eq!(
            nsis_update_args(&["--flag".to_string()]),
            vec!["/P", "/UPDATE", "/R", "/ARGS", "--flag"]
        );
    }

    /// QA 284：MSI 参数口径——/i + 引号包路径在最前，其后是插件
    /// 同款 /passive /promptrestart 与装完拉起应用的开关。
    #[test]
    fn qa284_msi_args_match_plugin_passive() {
        use super::msi_update_args;
        let args = msi_update_args(std::path::Path::new("C:\\Temp\\a b.msi"), &[]);
        assert_eq!(
            args,
            vec![
                "/i",
                "\"C:\\Temp\\a b.msi\"",
                "/passive",
                "/promptrestart",
                "AUTOLAUNCHAPP=True"
            ]
        );
        let args = msi_update_args(
            std::path::Path::new("C:\\Temp\\a.msi"),
            &["--flag".to_string()],
        );
        assert_eq!(
            args.last().map(|s| s.as_str()),
            Some("LAUNCHAPPARGS=\"--flag\"")
        );
    }

    /// QA 288：请求注意判定真值表——对端真人消息且窗口不在
    /// 「可见且聚焦」时才闪；正看着不闪，自己/AI/系统消息不闪。
    #[test]
    fn qa288_should_request_attention_truth_table() {
        use super::should_request_attention;
        // 不在场形态都闪：隐藏到托盘 / 最小化失焦 / 被其他窗口压住
        assert!(should_request_attention(true, false, false, false));
        assert!(should_request_attention(true, false, true, false));
        assert!(should_request_attention(true, false, false, true));
        // 可见且聚焦 = 正看着应用：不闪
        assert!(!should_request_attention(true, false, true, true));
        // 来源过滤：自己发的与 AI 消息（is_peer=false）、系统消息不闪
        assert!(!should_request_attention(false, false, false, false));
        assert!(!should_request_attention(true, true, false, false));
    }

    /// QA 291：四象限启动规格钉死——尤其 (Nsis, 非提权) 必须带
    /// /P /UPDATE /R：QA 284 该分支曾裸 spawn 漏接，安装包按全新
    /// 安装走、要求先卸载旧版（用户实报），此断言防再漏。
    #[test]
    fn qa291_launch_spec_all_quadrants() {
        use super::{launch_spec, InstallerKind, LaunchSpec};
        let nsis = std::path::Path::new("C:\\Temp\\BlueLink-setup.exe");
        let msi = std::path::Path::new("C:\\Temp\\BlueLink.msi");
        let msiexec = std::path::Path::new("C:\\Windows\\System32\\msiexec.exe");
        // NSIS 非提权：spawn 本体 + 更新口径参数（本轮修复点）
        assert_eq!(
            launch_spec(nsis, InstallerKind::Nsis, false, &[], msiexec),
            LaunchSpec::Spawn {
                program: nsis.to_path_buf(),
                args: vec!["/P".into(), "/UPDATE".into(), "/R".into()],
            }
        );
        // NSIS 非提权 + 原启动参数：/ARGS 续传与提权分支同口径
        assert_eq!(
            launch_spec(
                nsis,
                InstallerKind::Nsis,
                false,
                &["--flag".to_string()],
                msiexec
            ),
            LaunchSpec::Spawn {
                program: nsis.to_path_buf(),
                args: vec![
                    "/P".into(),
                    "/UPDATE".into(),
                    "/R".into(),
                    "/ARGS".into(),
                    "--flag".into()
                ],
            }
        );
        // NSIS 提权：runas 动词、参数同口径拼接
        assert_eq!(
            launch_spec(nsis, InstallerKind::Nsis, true, &[], msiexec),
            LaunchSpec::Shell {
                verb: "runas",
                file: nsis.to_path_buf(),
                params: "/P /UPDATE /R".into(),
            }
        );
        // MSI：非提权 open / 提权 runas，文件均为 msiexec、参数以 /i 起
        for (elevated, verb) in [(false, "open"), (true, "runas")] {
            match launch_spec(msi, InstallerKind::Msi, elevated, &[], msiexec) {
                LaunchSpec::Shell {
                    verb: v,
                    file,
                    params,
                } => {
                    assert_eq!(v, verb);
                    assert_eq!(file, msiexec.to_path_buf());
                    assert!(params.starts_with("/i "), "MSI 参数应以 /i 起：{params}");
                }
                other => panic!("MSI 应走 Shell 规格，实际 {other:?}"),
            }
        }
    }

    /// QA 284：UAC 取消（1223 与其 HRESULT 形态）必须归类为
    /// Cancelled 给专门提示；其余错误码归 Failed，不许把真失败
    /// 也说成用户取消。
    #[test]
    fn qa284_classify_launch_failure() {
        use super::{classify_launch_failure, LaunchFailure};
        assert_eq!(classify_launch_failure(1223), LaunchFailure::Cancelled);
        assert_eq!(
            classify_launch_failure(0x8007_04C7),
            LaunchFailure::Cancelled
        );
        assert_eq!(classify_launch_failure(5), LaunchFailure::Failed);
        assert_eq!(classify_launch_failure(2), LaunchFailure::Failed);
        let msg = super::launch_failure_message(LaunchFailure::Cancelled, "x");
        assert!(msg.contains("取消了管理员授权"), "取消提示应是人话：{msg}");
    }

    /// QA 284：直连平台键——MSI/NSIS 各选同类包，未知回退无后缀键。
    #[test]
    fn qa284_direct_platform_key_for_bundle() {
        use super::direct_platform_key_for;
        assert_eq!(direct_platform_key_for(Some("msi")), "windows-x86_64-msi");
        assert_eq!(direct_platform_key_for(Some("nsis")), "windows-x86_64-nsis");
        assert_eq!(direct_platform_key_for(None), "windows-x86_64");
        assert_eq!(direct_platform_key_for(Some("other")), "windows-x86_64");
    }

    /// QA 284：latest.json 解析——按平台键取到版本/地址/签名；
    /// 缺键、缺签名、非官方域名地址都要拒绝（与中继取包同口径）。
    #[test]
    fn qa284_parse_direct_update() {
        use super::parse_direct_update;
        let v = serde_json::json!({
            "version": "1.1.11",
            "platforms": {
                "windows-x86_64-msi": {
                    "url": "https://github.com/123zpc/BlueLink-Refactor/releases/download/v1.1.11/BlueLink_1.1.11_x64_en-US.msi",
                    "signature": "c2ln"
                }
            }
        });
        let (ver, url, sig) = parse_direct_update(&v, "windows-x86_64-msi").unwrap();
        assert_eq!(ver, "1.1.11");
        assert!(url.ends_with(".msi"));
        assert_eq!(sig, "c2ln");
        assert!(
            parse_direct_update(&v, "windows-x86_64-nsis").is_err(),
            "缺平台键应拒绝"
        );
        let bad = serde_json::json!({
            "version": "1.1.11",
            "platforms": { "windows-x86_64-msi": { "url": "https://example.com/x.msi", "signature": "c2ln" } }
        });
        assert!(
            parse_direct_update(&bad, "windows-x86_64-msi").is_err(),
            "非官方地址应拒绝"
        );
        let nosig = serde_json::json!({
            "version": "1.1.11",
            "platforms": { "windows-x86_64-msi": { "url": "https://github.com/x.msi", "signature": "" } }
        });
        assert!(
            parse_direct_update(&nosig, "windows-x86_64-msi").is_err(),
            "缺签名应拒绝"
        );
    }
