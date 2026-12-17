    use super::*;

    fn img(w: u32, h: u32, fill: u8) -> ClipContent {
        ClipContent::Image {
            width: w,
            height: h,
            rgba: vec![fill; (w * h * 4) as usize],
        }
    }

    /// #16 核心回归（2026-11-22 双机日志复刻）：A 复制 → 发送；
    /// B 应用后，本机读回的内容经系统格式转换（文字 \n→\r\n、
    /// 图片 alpha 通道翻转）字节已变——B 的监视必须认出这是同步
    /// 来的（SyncEcho、绝不回发）；万一回声仍漏到 A，A 的 apply
    /// 必须按发送登记丢弃（EchoDrop、绝不写入）。
    #[test]
    fn 格式转换回声被状态机拦截() {
        // A：用户复制文字 → 裁决发送 → 登记
        let mut a = ClipGuard::default();
        let text = ClipContent::Text("第一行\n第二行".into());
        assert!(matches!(a.poll_decide(&text, None), ClipPollDecision::Send));
        a.note_sent(text.hash());
        // A 再读到同一内容：无变化
        assert!(matches!(
            a.poll_decide(&text, None),
            ClipPollDecision::Unchanged
        ));

        // B：收到 → 裁决写入 → 登记（回读哈希 = 转换形态的哈希）
        let mut b = ClipGuard::default();
        assert!(matches!(b.apply_decide(&text), ClipApplyDecision::Proceed));
        let readback = ClipContent::Text("第一行\r\n第二行".into());
        b.note_applied(text.clone(), Some(readback.hash()));
        // B 监视读到转换形态：同步回声，不发送
        assert!(matches!(
            b.poll_decide(&readback, None),
            ClipPollDecision::SyncEcho
        ));
        // B 监视读到原形态：同样认得出
        assert!(matches!(
            b.poll_decide(&text, None),
            ClipPollDecision::SyncEcho
        ));

        // 假设回声仍漏回 A：A 按发送登记丢弃，绝不写入（历史不重复）
        assert!(matches!(a.apply_decide(&text), ClipApplyDecision::EchoDrop));
        // A 收到 B 的等价转换形态（线缆哈希不同）：靠基线/应用账判本机已有
        let mut a2 = ClipGuard::default();
        a2.note_applied(text.clone(), Some(text.hash()));
        assert!(matches!(
            a2.apply_decide(&readback),
            ClipApplyDecision::AlreadyLocal
        ));
    }

    /// #16 图片路径：alpha 通道被系统翻转（0↔255）+ 个别字节微差，
    /// 仍判等价；整图行翻转（真差异）不许误认。
    #[test]
    fn 图片格式转换等价判定() {
        let orig = img(4, 3, 7);
        let mut converted = img(4, 3, 7);
        if let ClipContent::Image { rgba, .. } = &mut converted {
            for i in (3..rgba.len()).step_by(4) {
                rgba[i] = 255; // alpha 全翻转
            }
            rgba[0] = 9; // 个别字节微差（预算内）
        }
        assert!(clip_equiv(&orig, &converted));
        let mut b = ClipGuard::default();
        b.note_applied(orig.clone(), Some(converted.hash()));
        assert!(matches!(
            b.poll_decide(&converted, None),
            ClipPollDecision::SyncEcho
        ));

        // 行翻转 = 内容真变了：不许认成同步回声
        let mut flipped = img(4, 3, 7);
        if let ClipContent::Image { rgba, .. } = &mut flipped {
            let row = 4 * 4usize;
            let mut rows: Vec<Vec<u8>> = rgba.chunks(row).map(|c| c.to_vec()).collect();
            rows.reverse();
            *rgba = rows.concat();
            // 填充值全同翻转看不出，改成行间不同填充再翻
            for (ri, r) in rgba.chunks_mut(row).enumerate() {
                for byte in r.iter_mut() {
                    *byte = (ri * 40) as u8;
                }
            }
        }
        let mut orig2 = img(4, 3, 0);
        if let ClipContent::Image { rgba, .. } = &mut orig2 {
            let row = 4 * 4usize;
            for (ri, r) in rgba.chunks_mut(row).enumerate() {
                for byte in r.iter_mut() {
                    *byte = ((2 - ri) * 40) as u8;
                }
            }
        }
        assert!(!clip_equiv(&orig2, &flipped), "行序不同的图片不许判等价");
    }

    /// #16 发送登记有界：挤掉最旧的后，老回声不再拦截（可接受的
    /// 边界），新登记始终有效；用户真新复制永远判 Send。
    #[test]
    fn 发送登记有界且新内容放行() {
        let mut g = ClipGuard::default();
        let mut hashes = Vec::new();
        for i in 0..(CLIP_SENT_CAP + 4) {
            let c = ClipContent::Text(format!("内容{i}"));
            hashes.push(c.hash());
            g.note_sent(c.hash());
        }
        assert_eq!(g.sent.len(), CLIP_SENT_CAP);
        let newest = ClipContent::Text(format!("内容{}", CLIP_SENT_CAP + 3));
        assert!(matches!(
            g.apply_decide(&newest),
            ClipApplyDecision::EchoDrop
        ));
        let fresh = ClipContent::Text("全新内容".into());
        assert!(matches!(
            g.poll_decide(&fresh, None),
            ClipPollDecision::Send
        ));
        assert!(matches!(g.apply_decide(&fresh), ClipApplyDecision::Proceed));
    }

    /// QA 268：大小门按线上字节判（以默认上限 64KB 为例）——文字看
    /// 原始字节（恰好 64KB 可发、+1 超限）；图片看 zstd 压缩后的
    /// 实际发送大小（原始 256KB 的纯色图压后远小于 64KB 不算超，
    /// 压不动的随机数据按原大小判超）。超限分支在 poll 路径里先于
    /// 任何登记 return，已发账不进、手动同步仍可发（结构保证，
    /// 无系统剪贴板不做集成测）。
    #[test]
    fn 自动上限按线上字节判() {
        // 边界：恰好 64KB 可发、+1 超限（字面量钉死数值，防常量被误改）
        assert!(!clip_over_limit(64 * 1024, 64 * 1024));
        assert!(clip_over_limit(64 * 1024 + 1, 64 * 1024));
        // 文字：原始字节即线上字节
        let text_ok = "x".repeat(64 * 1024);
        assert!(!clip_over_limit(text_ok.len(), 64 * 1024));
        let text_big = "x".repeat(64 * 1024 + 1);
        assert!(clip_over_limit(text_big.len(), 64 * 1024));
        // 图片（纯色）：原始 256KB，压缩后按实际发送大小判、不过限
        let (data, algo) = clip_image_payload(vec![7u8; 256 * 1024]);
        assert_eq!(algo, COMP_ZSTD);
        assert!(
            !clip_over_limit(data.len(), 64 * 1024),
            "纯色图压缩后 {} 字节，应按压缩后大小判过",
            data.len()
        );
        // 图片（随机数据压不动）：线上字节仍超 64KB，判超
        let mut rnd = vec![0u8; 80 * 1024];
        let mut s: u32 = 0x1234_5678;
        for b in rnd.iter_mut() {
            s = s.wrapping_mul(1664525).wrapping_add(1013904223);
            *b = (s >> 24) as u8;
        }
        let (data2, _) = clip_image_payload(rnd);
        assert!(clip_over_limit(data2.len(), 64 * 1024));
    }

    /// QA 268 追加：上限设置值的解析与钳制——缺失/空/非法串与 0、
    /// 负数落默认 64KB，范围外正数钳到 [16KB, 2MB] 两端，范围内
    /// 原样（字面量钉死，防范围/默认被误改）。
    #[test]
    fn 上限设置解析与钳制() {
        assert_eq!(parse_clip_max_kb(None), 64);
        assert_eq!(parse_clip_max_kb(Some("")), 64);
        assert_eq!(parse_clip_max_kb(Some("abc")), 64);
        assert_eq!(parse_clip_max_kb(Some("64.5")), 64);
        assert_eq!(parse_clip_max_kb(Some("0")), 64);
        assert_eq!(parse_clip_max_kb(Some("-5")), 64);
        assert_eq!(parse_clip_max_kb(Some("16")), 16);
        assert_eq!(parse_clip_max_kb(Some("64")), 64);
        assert_eq!(parse_clip_max_kb(Some("2048")), 2048);
        assert_eq!(parse_clip_max_kb(Some("1")), 16);
        assert_eq!(parse_clip_max_kb(Some("15")), 16);
        assert_eq!(parse_clip_max_kb(Some("4096")), 2048);
        // 写入侧钳制同口径
        assert_eq!(clamp_clip_max_kb(0), 64);
        assert_eq!(clamp_clip_max_kb(-1), 64);
        assert_eq!(clamp_clip_max_kb(8), 16);
        assert_eq!(clamp_clip_max_kb(99999), 2048);
        // 默认字节常量与标签写法
        assert_eq!(CLIPBOARD_AUTO_MAX_BYTES, 64 * 1024);
        assert_eq!(clip_limit_label(64 * 1024), "64KB");
        assert_eq!(clip_limit_label(128 * 1024), "128KB");
        assert_eq!(clip_limit_label(2 * 1024 * 1024), "2MB");
    }

    /// QA 268 追加：两个上限设置在 Node 上的往返——未设时默认
    /// 64KB；写入后直读即新值（即时生效口径）；越界写入被钳制；
    /// 自动/手动互不串扰。
    #[test]
    fn 上限设置读写往返() {
        let base = std::env::temp_dir().join(format!(
            "bl-clipmax-test-{}-{}",
            std::process::id(),
            "roundtrip"
        ));
        let _ = std::fs::remove_dir_all(&base);
        let node = Node::new(&base, "测试机").expect("建节点");
        assert_eq!(node.clipboard_auto_max_kb(), 64);
        assert_eq!(node.clipboard_manual_max_kb(), 64);
        assert_eq!(node.clipboard_auto_max_bytes(), 64 * 1024);
        assert_eq!(node.clipboard_manual_max_bytes(), 64 * 1024);
        node.set_clipboard_auto_max_kb(128).expect("写自动上限");
        assert_eq!(node.clipboard_auto_max_kb(), 128);
        assert_eq!(node.clipboard_auto_max_bytes(), 128 * 1024);
        assert_eq!(node.clipboard_manual_max_kb(), 64, "自动写入不应动手动");
        node.set_clipboard_manual_max_kb(99999).expect("写手动上限");
        assert_eq!(node.clipboard_manual_max_kb(), 2048, "越界写入应钳到 2MB");
        assert_eq!(node.clipboard_manual_max_bytes(), 2 * 1024 * 1024);
        node.set_clipboard_manual_max_kb(1).expect("写手动上限");
        assert_eq!(node.clipboard_manual_max_kb(), 16, "低于下限应钳到 16KB");
        let _ = std::fs::remove_dir_all(&base);
    }

    /// QA 268 / #18：延后裁决（文字图片共用）——不繁忙直发；繁忙时
    /// 同一内容连延 15 拍（仅第一拍带 first）后强发防饿死，裁决后账
    /// 清零；延后中途换内容计数清零重新让行，不继承旧进度。
    #[test]
    fn 延后裁决让行与防饿死() {
        let mut g = ClipGuard::default();
        let busy = CLIP_DEFER_LAG_BYTES + 1;
        // 不繁忙：直发
        assert!(matches!(g.defer_verdict("h1", 0), ClipDefer::Send));
        // 繁忙：连延 15 拍，第 16 拍强发，账清零
        for i in 1..=CLIP_DEFER_MAX_TICKS {
            match g.defer_verdict("h1", busy) {
                ClipDefer::Defer { first } => {
                    assert_eq!(first, i == 1, "第 {i} 拍的 first 标记不对")
                }
                ClipDefer::Send => panic!("第 {i} 拍应延后"),
            }
        }
        assert!(
            matches!(g.defer_verdict("h1", busy), ClipDefer::Send),
            "连延到上限必须强发"
        );
        assert_eq!(g.clip_defer_count, 0);
        assert!(g.clip_defer_hash.is_none());
        // 延后中途换内容：重新计数，不继承
        assert!(matches!(
            g.defer_verdict("h1", busy),
            ClipDefer::Defer { first: true }
        ));
        assert!(matches!(
            g.defer_verdict("h1", busy),
            ClipDefer::Defer { first: false }
        ));
        assert!(
            matches!(
                g.defer_verdict("h2", busy),
                ClipDefer::Defer { first: true }
            ),
            "换内容应清零重新让行"
        );
        assert_eq!(g.clip_defer_hash.as_deref(), Some("h2"));
        // 繁忙解除：立刻直发并清账
        assert!(matches!(g.defer_verdict("h2", 0), ClipDefer::Send));
        assert_eq!(g.clip_defer_count, 0);
        assert!(g.clip_defer_hash.is_none());
    }
