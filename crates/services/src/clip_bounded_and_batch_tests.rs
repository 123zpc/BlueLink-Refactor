    use super::*;

    /// 任务一核心机制：带截止的调用——快闭包拿到结果，慢闭包在
    /// 预算内返回 None（降级），绝不陪它等完。
    #[test]
    fn 截止包装快慢两路() {
        let fast = call_with_deadline(std::time::Duration::from_millis(500), || 42);
        assert_eq!(fast, Some(42));
        let start = std::time::Instant::now();
        let slow = call_with_deadline(std::time::Duration::from_millis(100), || {
            std::thread::sleep(std::time::Duration::from_secs(2));
            7
        });
        assert_eq!(slow, None, "超时必须降级为 None");
        assert!(
            start.elapsed() < std::time::Duration::from_secs(1),
            "降级必须在预算量级内返回，不能陪慢闭包等完"
        );
    }

    /// 任务一锁审计：锁被长时间持有时，带截止的获取等满即放弃；
    /// 锁空闲时立即拿到。
    #[test]
    fn 带截止锁不无限排队() {
        let m = std::sync::Mutex::new(1);
        let free = lock_with_deadline(&m, std::time::Duration::from_millis(500));
        assert!(free.is_some());
        drop(free);
        let _held = m.lock().unwrap();
        let start = std::time::Instant::now();
        let blocked = lock_with_deadline(&m, std::time::Duration::from_millis(100));
        assert!(blocked.is_none(), "锁被占时等满截止必须放弃");
        assert!(start.elapsed() < std::time::Duration::from_secs(1));
    }

    /// 历史缓冲：相邻同内容不重复记、超容挤最旧、取最新 N 条为
    /// 时间正序（旧→新）。
    #[test]
    fn 历史缓冲去重限容与正序() {
        let mut g = ClipGuard::default();
        let a = ClipContent::Text("甲".into());
        g.note_history(a.clone());
        g.note_history(a.clone()); // 相邻重复：不记第二遍
        assert_eq!(g.history.len(), 1);
        for i in 0..12 {
            g.note_history(ClipContent::Text(format!("条目{i}")));
        }
        assert_eq!(g.history.len(), CLIP_HISTORY_CAP, "超容必须挤最旧");
        let latest3 = g.history_latest(3);
        assert_eq!(latest3.len(), 3);
        assert_eq!(latest3[0], ClipContent::Text("条目9".into()));
        assert_eq!(latest3[2], ClipContent::Text("条目11".into()));
        assert_eq!(g.history_latest(99).len(), CLIP_HISTORY_CAP);
    }

    /// 多条整批：对方按序应用 3 条后，单槽 applied 只剩最后一条。
    /// poll 侧整批账覆盖全部——读到整批中任何一条都是同步回声，
    /// 绝不回发（方向规矩）。apply 侧自复测 #6 起改口径：只有剪
    /// 贴板正装着的那一条（最后一条）判已有，前两条重发到达判
    /// 真更新照常写入——否则原机 A→B→A 时接收机变不回 A。
    #[test]
    fn 整批应用后每条都被回声抑制覆盖() {
        let mut b = ClipGuard::default();
        let items: Vec<ClipContent> = (0..3)
            .map(|i| ClipContent::Text(format!("第{i}条")))
            .collect();
        for it in &items {
            assert!(matches!(b.apply_decide(it), ClipApplyDecision::Proceed));
            b.note_applied(it.clone(), Some(it.hash()));
        }
        // apply 侧（先查，apply_decide 不改状态）：剪贴板停在最后
        // 一条上，它判已有；前两条判真更新
        assert!(
            matches!(b.apply_decide(&items[2]), ClipApplyDecision::AlreadyLocal),
            "剪贴板正装着的整批最后一条应判本机已有"
        );
        for it in &items[..2] {
            assert!(
                matches!(b.apply_decide(it), ClipApplyDecision::Proceed),
                "剪贴板已换内容时整批旧条目 {} 重发到达应照常写入（#6）",
                it.hash()
            );
        }
        // poll 侧：整批中任何一条被读到都是同步回声，绝不回发
        for it in &items {
            assert!(
                matches!(b.poll_decide(it, None), ClipPollDecision::SyncEcho),
                "整批中的 {} 未被 poll 侧回声抑制覆盖",
                it.hash()
            );
        }
    }

    /// 复测 #6+#8 回归（用户定案的方向规矩）：机器1 复制 A、B、A，
    /// 机器2 依次接收——第三份 A 到达时机器2 剪贴板停在 B，必须
    /// 照常写入变回 A；而机器2 上的 A、B 永远不许回发到机器1。
    #[test]
    fn 接收机不回发且原机重发旧内容照常写入() {
        let a = ClipContent::Text("内容A".into());
        let b_content = ClipContent::Text("内容B".into());
        let mut rx = ClipGuard::default();
        // A、B 先后同步到达并写入
        assert!(matches!(rx.apply_decide(&a), ClipApplyDecision::Proceed));
        rx.note_applied(a.clone(), Some(a.hash()));
        assert!(matches!(
            rx.apply_decide(&b_content),
            ClipApplyDecision::Proceed
        ));
        rx.note_applied(b_content.clone(), Some(b_content.hash()));
        // 第三份 A 到达：剪贴板停在 B，判真更新（旧口径凭应用账
        // 里有 A 判已有丢弃——这就是 A→B→A 第三份同步不了的真因）
        assert!(
            matches!(rx.apply_decide(&a), ClipApplyDecision::Proceed),
            "原机重发的 A 被接收侧应用账误吞（#6）"
        );
        rx.note_applied(a.clone(), Some(a.hash()));
        // 写入后剪贴板停在 A：再来一份 A 判已有，不重写
        assert!(matches!(
            rx.apply_decide(&a),
            ClipApplyDecision::AlreadyLocal
        ));
        // 接收机 poll 侧：读到 A、B 都是同步回声，永不回发
        assert!(matches!(
            rx.poll_decide(&a, None),
            ClipPollDecision::SyncEcho
        ));
        assert!(matches!(
            rx.poll_decide(&b_content, None),
            ClipPollDecision::SyncEcho
        ));
    }

    /// 复测 #7 回归：同一份内容被用户重新复制（内容没变、系统序
    /// 号变了）要判新复制——它就是现在的最新一条；序号没变则仍
    /// 是无变化，不许每拍重发；发送没落实前序号不推进、重试不丢；
    /// 同步回声排在重复制前面（接收机上序号怎么变都不回发）。
    #[test]
    fn 同内容重新复制判新复制() {
        let a = ClipContent::Text("内容A".into());
        let mut g = ClipGuard::default();
        // 原机：复制 A 并发送成功，序号基线立在 10
        assert!(matches!(
            g.poll_decide(&a, Some(10)),
            ClipPollDecision::Send
        ));
        g.note_sent(a.hash());
        g.note_seq(Some(10));
        // 没再复制：序号不变，无变化
        assert!(matches!(
            g.poll_decide(&a, Some(10)),
            ClipPollDecision::Unchanged
        ));
        // 重新复制 A：序号变 11，判新复制；没落实前再读仍判 Send（重试不丢）
        assert!(matches!(
            g.poll_decide(&a, Some(11)),
            ClipPollDecision::Send
        ));
        assert!(matches!(
            g.poll_decide(&a, Some(11)),
            ClipPollDecision::Send
        ));
        g.note_sent(a.hash());
        g.note_seq(Some(11));
        assert!(matches!(
            g.poll_decide(&a, Some(11)),
            ClipPollDecision::Unchanged
        ));
        // 接收机：A 是同步写入的，序号再变也判回声，绝不回发
        let mut rx = ClipGuard::default();
        rx.note_applied(a.clone(), Some(a.hash()));
        assert!(matches!(
            rx.poll_decide(&a, Some(42)),
            ClipPollDecision::SyncEcho
        ));
        assert!(matches!(
            rx.poll_decide(&a, Some(43)),
            ClipPollDecision::SyncEcho
        ));
    }

    /// 手动模式观察登记：推进基线（再读判无变化）但绝不进发送
    /// 登记——没发出去的内容若被对方传回，必须照常判 Proceed。
    #[test]
    fn 手动观察只推进基线不冒充已发送() {
        let mut g = ClipGuard::default();
        let c = ClipContent::Text("手动攒着的内容".into());
        assert!(matches!(g.poll_decide(&c, None), ClipPollDecision::Send));
        g.note_observed(c.hash());
        assert!(matches!(
            g.poll_decide(&c, None),
            ClipPollDecision::Unchanged
        ));
        assert!(g.sent.is_empty(), "没发出去不许进发送登记");
        // 对方若传回同一内容：因基线相同判「本机已有」（不重复写），
        // 但绝不能是 EchoDrop——那是发送登记命中，观察登记不许冒充。
        assert!(matches!(
            g.apply_decide(&c),
            ClipApplyDecision::AlreadyLocal
        ));
    }

    /// QA 256 占用重试骨架：关时只试一次；开时占用就重试到
    /// 成功为止；一直占用则试满整个窗口才放弃（次数 >1）。
    #[test]
    fn 占用重试骨架() {
        use std::time::Duration;
        // 关：占用也只试一次
        let mut n = 0;
        let out = clip_occupied_retry(
            false,
            Duration::from_millis(120),
            Duration::from_millis(10),
            || {
                n += 1;
                ("x", true)
            },
        );
        assert_eq!(out, "x");
        assert_eq!(n, 1, "关闭时不许重试");
        // 开：第 3 次成功就停
        let mut n = 0;
        let out = clip_occupied_retry(
            true,
            Duration::from_secs(5),
            Duration::from_millis(10),
            || {
                n += 1;
                (n, n < 3)
            },
        );
        assert_eq!(out, 3);
        assert_eq!(n, 3);
        // 开：一直占用，窗口耗尽才放弃且确实重试过。
        // 断言只验骨架构造保证的事实——至少重试一次、且窗口未满
        // 绝不提前放弃；不验具体次数：共享 CI 机上 sleep 严重过冲
        // （macOS 实测 10ms 睡成 40ms+，120ms 窗口只塞下 3 次），
        // 次数断言必然偶发误报（2026-12-02 v1.1.0 CI 实栽）。
        let mut n = 0;
        let t0 = std::time::Instant::now();
        clip_occupied_retry(
            true,
            Duration::from_millis(120),
            Duration::from_millis(10),
            || {
                n += 1;
                ((), true)
            },
        );
        assert!(n >= 2, "窗口内应至少重试一次，实际 {n} 次");
        assert!(
            t0.elapsed() >= Duration::from_millis(120),
            "窗口未耗尽不许提前放弃，实际 {:?}",
            t0.elapsed()
        );
        // 非占用失败：开了也不重试
        let mut n = 0;
        clip_occupied_retry(
            true,
            Duration::from_secs(5),
            Duration::from_millis(10),
            || {
                n += 1;
                ((), false)
            },
        );
        assert_eq!(n, 1, "非占用失败不许重试");
        // 占用判定：中英文串都认，校验失败不认
        assert!(clip_err_is_occupied("剪贴板被其他程序占用"));
        assert!(clip_err_is_occupied("The clipboard is occupied"));
        assert!(!clip_err_is_occupied(
            "写入后回读验证未通过（已还原原内容）"
        ));
    }

    /// 设置回落口径：条数只认 1/2/3/5、方式只认 manual，其余回落
    /// 默认（auto / 1 条）；快捷键空值回落 Ctrl+Alt+V。
    #[test]
    fn 同步设置存取与非法回落() {
        let base = std::env::temp_dir().join(format!("bl-clip-set-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&base);
        let node = Node::new(&base, "测试机").expect("建节点");
        assert_eq!(node.clipboard_sync_mode(), "auto");
        assert_eq!(node.clipboard_sync_count(), 1);
        assert_eq!(node.clipboard_sync_hotkey(), "Ctrl+Alt+V");
        // QA 256：强制同步默认关，开关存取往返
        assert!(!node.clipboard_force_sync(), "强制同步默认必须关");
        node.set_clipboard_force_sync(true).unwrap();
        assert!(node.clipboard_force_sync());
        node.set_clipboard_force_sync(false).unwrap();
        assert!(!node.clipboard_force_sync());
        node.set_clipboard_sync_mode("manual").unwrap();
        assert_eq!(node.clipboard_sync_mode(), "manual");
        node.set_clipboard_sync_mode("乱填").unwrap();
        assert_eq!(node.clipboard_sync_mode(), "auto", "非法方式必须回落 auto");
        node.set_clipboard_sync_count(5).unwrap();
        assert_eq!(node.clipboard_sync_count(), 5);
        node.set_clipboard_sync_count(4).unwrap();
        assert_eq!(node.clipboard_sync_count(), 1, "4 不在选项内，必须回落 1");
        node.set_clipboard_sync_hotkey("Ctrl+Shift+P").unwrap();
        assert_eq!(node.clipboard_sync_hotkey(), "Ctrl+Shift+P");
        let _ = std::fs::remove_dir_all(&base);
    }
