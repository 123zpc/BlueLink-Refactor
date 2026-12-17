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
