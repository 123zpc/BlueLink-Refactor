    use super::*;

    #[test]
    fn zstd分片压缩往返一致() {
        let data = "可压缩的文本内容，用于验证 zstd 往返。"
            .repeat(200)
            .into_bytes();
        let packed = try_compress(&data, "记录.txt").expect("文本应可压缩");
        assert!(packed.len() < data.len());
        let back = decompress(&packed, COMP_ZSTD).unwrap();
        assert_eq!(back, data);
    }

    #[test]
    fn 已知压缩格式跳过压缩() {
        let data = vec![7u8; 4096];
        assert!(try_compress(&data, "归档.zip").is_none());
        assert!(try_compress(&data, "照片.JPG").is_none());
        assert!(try_compress(&data, "文档.pdf").is_none());
    }

    #[test]
    fn 压完变大则直传() {
        // 随机数据压不动 → 返回 None 走直传
        let mut x: u32 = 0x12345678;
        let data: Vec<u8> = (0..2048)
            .map(|_| {
                x = x.wrapping_mul(1664525).wrapping_add(1013904223);
                (x >> 24) as u8
            })
            .collect();
        assert!(try_compress(&data, "随机.bin").is_none());
    }

    #[test]
    fn 旧版zlib标志干净失败并提示升级() {
        let err = decompress(b"whatever", COMP_ZLIB_LEGACY).unwrap_err();
        let msg = format!("{err}");
        assert!(
            msg.contains("旧版") && msg.contains("升级"),
            "提示原文：{msg}"
        );
    }

    #[test]
    fn 未知压缩标志干净失败() {
        let err = decompress(b"whatever", 9).unwrap_err();
        assert!(format!("{err}").contains("不认识的压缩算法"));
    }
