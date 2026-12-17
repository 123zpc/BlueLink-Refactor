    use super::same_transport_addr;

    #[test]
    fn 同一设备去前缀相等() {
        // QA 322：经典两侧都带 classic:；BLE 扫描 ID 裸、peer_addr 带 ble:；
        // 局域网扫描 ID 带 tcp:、peer_addr 为裸 ip:port。
        assert!(same_transport_addr(
            "classic:40:EC:99:30:14:88",
            "classic:40:EC:99:30:14:88"
        ));
        assert!(same_transport_addr("ble:AA-BB-CC", "AA-BB-CC"));
        assert!(same_transport_addr("simpleble:AA-BB-CC", "AA-BB-CC"));
        assert!(same_transport_addr(
            "192.168.1.5:8321",
            "tcp:192.168.1.5:8321"
        ));
    }

    #[test]
    fn 不同设备与空串不等() {
        assert!(!same_transport_addr(
            "classic:40:EC:99:30:14:88",
            "classic:34:C9:3D:AC:1E:57"
        ));
        assert!(!same_transport_addr("ble:AA", "ble:BB"));
        assert!(!same_transport_addr("", "classic:40:EC:99:30:14:88"));
        assert!(!same_transport_addr("classic:40:EC:99:30:14:88", ""));
    }

    #[test]
    fn 种类不同不算同一台且大小写不敏感() {
        // QA 322（Flash 再审）：同一台双模设备的经典与 BLE 传输裸地址
        // 相同（同 MAC），种类都已知却不同时不是同一条连接，不许误判。
        assert!(!same_transport_addr(
            "classic:40:EC:99:30:14:88",
            "ble:40:EC:99:30:14:88"
        ));
        assert!(!same_transport_addr("ble:AA-BB-CC", "simpleble:AA-BB-CC"));
        // 裸地址只差大小写是同一台（MAC/UUID 各层写法可能不同）。
        assert!(same_transport_addr(
            "classic:40:ec:99:30:14:88",
            "classic:40:EC:99:30:14:88"
        ));
        assert!(same_transport_addr("ble:aa-bb-cc", "AA-BB-CC"));
    }
