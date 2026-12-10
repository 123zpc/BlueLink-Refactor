//! QA 293：WSA 错误码 → 用户人话文案的共用映射表（全仓单一落点）。
//!
//! 分工铁律：日志侧永远保留原始错误串（含「WSA 错误 N」原文，诊断靠它）；
//! 只有给用户看的文案才过本模块翻译。所有用户可见出口（手动连接、扫描
//! 启动、连接页状态文案、局域网连接）共用 `humanize_error`，不许各处
//! 再散写码值特判（旧 bt_state 里 `contains("10048")` 的散点即本轮收编
//! 对象）。
//!
//! 文案口径：每条 = 一句「发生了什么」+ 一句「怎么办」；成因拿不准的
//! 措辞留余地（「可能」），不编造确定性原因。

/// 一个 WSA 码的人话：(发生了什么, 怎么办)。
pub fn wsa_text(code: i32) -> Option<(&'static str, &'static str)> {
    Some(match code {
        10013 => (
            "权限被系统拒绝，蓝牙可能被系统设置或安全软件限制",
            "请确认系统蓝牙已开启；若装有安全软件，请放行本应用后再试",
        ),
        10022 => (
            "本机蓝牙还没准备好，连接没能发出去",
            "请等几秒再试；若刚开机或刚从睡眠唤醒，请等蓝牙完全就绪后再连接",
        ),
        10038 => (
            "蓝牙连接通道状态异常",
            "请重启应用后再试；若仍不行，请重启电脑",
        ),
        10047 => (
            "本机蓝牙协议配置异常，连接没能发出去",
            "请重启应用后再试；若仍不行，请重启电脑",
        ),
        10048 => (
            "需要的蓝牙端口已被占用",
            "可能有另一个 BlueLink 或老版本正在运行，请关掉它再重启本应用",
        ),
        10049 => (
            "对方设备现在连不上，可能还没打开 BlueLink 或不在附近",
            "请确认对方已开机、蓝牙已开启并打开 BlueLink，然后再重试",
        ),
        10050 => (
            "本机蓝牙不可用，蓝牙可能已关闭或适配器异常",
            "请确认系统蓝牙已开启；若设备管理器里看不到蓝牙，请关机断电后再开机",
        ),
        10051 => ("对方设备不在可达范围内", "请把两台设备放近一些，再重试"),
        10052 => (
            "连接被中途重置",
            "请稍后重试；若反复出现，请把两台设备放近一些",
        ),
        10053 => (
            "连接中途被中止",
            "请稍后重试；若反复出现，请把两台设备放近一些，并确认对方 BlueLink 仍在运行",
        ),
        10054 => (
            "连接被对方断开，对方可能关闭了蓝牙或退出了应用",
            "请确认对方蓝牙已开启、BlueLink 仍在运行，然后再重试",
        ),
        10060 => (
            "连接超时，对方没有回应",
            "请确认对方已开机、蓝牙已开启并打开 BlueLink，且距离不要太远，然后再重试",
        ),
        10061 => (
            "对方拒绝了连接，对方的 BlueLink 服务可能没有开启",
            "请确认对方已打开 BlueLink，然后再重试",
        ),
        10064 => (
            "对方设备没有响应，可能已关机或关闭了蓝牙",
            "请确认对方已开机、蓝牙已开启，然后再重试",
        ),
        10065 => (
            "找不到对方设备，对方可能不在蓝牙范围内",
            "请把两台设备放近一些，并确认对方蓝牙已开启，然后再重试",
        ),
        10091 => (
            "系统网络组件还没准备好",
            "请稍等片刻再试；若仍不行，请重启电脑",
        ),
        10092 => ("系统网络组件版本异常", "请重启电脑后再试"),
        10093 => (
            "系统网络组件尚未初始化",
            "请稍等片刻再试；若仍不行，请重启应用或电脑",
        ),
        _ => return None,
    })
}

/// 从原始错误串里提取 WSA 码。只认本仓实际产生的三种格式：
/// 经典蓝牙的「WSA 错误 {code}」、WSAStartup 的「（错误 {code}）」、
/// std::io 的「(os error {code})」；且只接受 10000–10999 的数字，
/// 避免把端口号、小错误码等无关数字误抓成 WSA 码。
pub fn extract_wsa_code(text: &str) -> Option<i32> {
    for marker in ["WSA 错误 ", "（错误 ", "(os error "] {
        if let Some(pos) = text.find(marker) {
            let rest = &text[pos + marker.len()..];
            let digits: String = rest.chars().take_while(|c| c.is_ascii_digit()).collect();
            if let Ok(code) = digits.parse::<i32>() {
                if (10000..=10999).contains(&code) {
                    return Some(code);
                }
            }
        }
    }
    None
}

/// QA 293 追加口径：带码文案一律在整句最后标注「（错误码 N）」，
/// 不许把码夹在句中。正文（不带句末句号）后接「。（错误码 N）」；
/// 兜底文案与 app 侧「本机蓝牙不可用」优先文案共用本函数收尾，
/// 保证全仓标注形态一致。
pub fn with_error_code(text: &str, code: i32) -> String {
    format!("{text}。（错误码 {code}）")
}

/// 把一条原始错误串翻译成给用户看的文案：
/// - 含已映射的 WSA 码 → 「发生了什么。怎么办（错误码 N）」；
/// - 含未映射的 WSA 码 → 通用兜底文案（码在句末，方便报障）；
/// - 不含 WSA 码 → 原样返回（既有人话文案不受影响）。
pub fn humanize_error(text: &str) -> String {
    let Some(code) = extract_wsa_code(text) else {
        return text.to_string();
    };
    match wsa_text(code) {
        Some((what, advice)) => format!("{what}。{advice}（错误码 {code}）"),
        None => with_error_code(
            "操作失败：请稍后重试；若反复出现，请把应用日志发给开发者",
            code,
        ),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// 本轮映射表覆盖的全部码（任务书点名 + 经典蓝牙常见码）。
    const CODES: [i32; 18] = [
        10013, 10022, 10038, 10047, 10048, 10049, 10050, 10051, 10052, 10053, 10054, 10060, 10061,
        10064, 10065, 10091, 10092, 10093,
    ];

    #[test]
    fn qa293_映射表逐码齐全() {
        for code in CODES {
            let (what, advice) = wsa_text(code).unwrap_or_else(|| panic!("码 {code} 未映射"));
            assert!(!what.is_empty() && !advice.is_empty(), "码 {code} 文案为空");
            // 人话输出形态：两句 + 码以「（错误码 N）」标注在整句最后，
            // 且不再出现原始「WSA 错误」字样
            let raw = format!("蓝牙错误：经典蓝牙连接失败（WSA 错误 {code}）");
            let out = humanize_error(&raw);
            assert!(
                out.ends_with(&format!("（错误码 {code}）")),
                "码 {code} 输出未以（错误码 N）结尾：{out}"
            );
            assert!(!out.contains("WSA"), "码 {code} 输出仍带原始字样：{out}");
        }
    }

    #[test]
    fn qa293_关键码文案钉死() {
        // 今早实报两码的定性必须与日志定案一致
        let (what, _) = wsa_text(10022).unwrap();
        assert!(what.contains("还没准备好"), "10022 文案偏离定案：{what}");
        let (what, _) = wsa_text(10049).unwrap();
        assert!(what.contains("连不上"), "10049 文案偏离定案：{what}");
        let (what, _) = wsa_text(10060).unwrap();
        assert!(what.contains("超时"), "10060 文案：{what}");
        let (what, _) = wsa_text(10048).unwrap();
        assert!(what.contains("占用"), "10048 文案：{what}");
        let (what, _) = wsa_text(10050).unwrap();
        assert!(what.contains("本机蓝牙不可用"), "10050 文案：{what}");
    }

    #[test]
    fn qa293_未映射码走兜底() {
        assert!(wsa_text(10099).is_none());
        let out = humanize_error("经典蓝牙连接失败（WSA 错误 10099）");
        // 兜底文案全文钉死：码不许再夹在句中，一律在句末标注
        assert_eq!(
            out,
            "操作失败：请稍后重试；若反复出现，请把应用日志发给开发者。（错误码 10099）"
        );
        assert!(
            out.ends_with("（错误码 10099）"),
            "兜底未以错误码结尾：{out}"
        );
        assert!(out.contains("应用日志"), "兜底须给报障路径：{out}");
    }

    #[test]
    fn qa293_句末标注共用形态() {
        // app 侧「本机蓝牙不可用」优先文案与兜底共用 with_error_code 收尾，
        // 标注形态必须一致：正文 +「。（错误码 N）」、码在整句最后。
        let out = with_error_code("连接失败：本机蓝牙不可用（未检测到蓝牙适配器）", 10050);
        assert_eq!(
            out,
            "连接失败：本机蓝牙不可用（未检测到蓝牙适配器）。（错误码 10050）"
        );
        assert!(out.ends_with("（错误码 10050）"));
    }

    #[test]
    fn qa293_提取认三种格式且不误抓() {
        assert_eq!(
            extract_wsa_code("经典蓝牙连接失败（WSA 错误 10022）"),
            Some(10022)
        );
        assert_eq!(
            extract_wsa_code("经典蓝牙 WSAStartup 失败（错误 10093）"),
            Some(10093)
        );
        assert_eq!(
            extract_wsa_code("Connection refused (os error 10061)"),
            Some(10061)
        );
        // 无关数字不许误抓：端口号、无前缀数字、范围外的小错误码
        assert_eq!(extract_wsa_code("连接 192.168.1.10:7800 失败"), None);
        assert_eq!(extract_wsa_code("启动失败（错误 5）"), None);
        assert_eq!(extract_wsa_code("连接码不正确"), None);
    }

    #[test]
    fn qa293_无码文案原样返回() {
        for s in [
            "连接码不正确",
            "连接已取消",
            "经典蓝牙不可用",
            "对方缺少 BlueLink 服务",
        ] {
            assert_eq!(humanize_error(s), s, "既有人话被误改：{s}");
        }
    }
}
