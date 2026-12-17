/// 一次 AI 调用的结果：正文 + 思考开关的生效情况
/// （None = 没带开关或无从得知，如对端是旧版本；Some(false) = 带了但没生效）。
#[derive(Debug)]
pub struct AiOutcome {
    pub text: String,
    pub thinking_applied: Option<bool>,
    /// 结构化工具调用（QA 276）：仅网关本机直连路径在上游返回时填充
    /// （OpenAI 形态 tool_calls 数组原样）；AI 页与对端转发路径恒为 None。
    pub tool_calls: Option<serde_json::Value>,
    /// 上游真实结束原因（QA 276）：同上，其余路径为 None，
    /// 出口侧按无工具调用兜底为 "stop"（与旧版写死口径一致）。
    pub finish_reason: Option<String>,
    /// 上游真实用量（QA 280）：直连与转发路径都透传；上游没给
    /// （含旧版宿主）时为 None，出口宁可不回用量也不编数。
    pub usage: Option<bluelink_ai::AiUsage>,
    /// 思考正文全文（QA 282，A2）：上游 reasoning_content 全文；
    /// 转发路径由宿主分片的思考增量累积，上游没给时为空串。
    pub reasoning: String,
    /// 上游响应元信息（QA 282，A7/A9）：响应 id / 实际执行模型 /
    /// system_fingerprint；上游没给（含旧版宿主）时为 None，出口
    /// 侧退回自生成 id 与网关模型名，不冒充上游真值。
    pub id: Option<String>,
    pub model: Option<String>,
    pub system_fingerprint: Option<String>,
}

/// AI 请求级选项的服务层别名（与 ai 层同构，直接透传）。
pub type AiCallOptions = bluelink_ai::AiRequestOptions;

/// 流式事件（QA 282）：网关出口消费的统一事件形态——直连路径由
/// ai 层事件转换而来，转发路径由宿主分片/Done 转换而来（工具调用
/// 在蓝牙上不逐片拆，由 Done 整段在收尾时逐个补发为分片事件）。
#[derive(Debug, Clone)]
pub enum AiStreamEvent {
    Text(String),
    Reasoning(String),
    ToolCallFragment(serde_json::Value),
    Meta {
        id: Option<String>,
        model: Option<String>,
        system_fingerprint: Option<String>,
    },
}

/// ㉓ 历史上下文 token 预算（估算口径，见 estimate_tokens）：组装上下文
/// 时从最新往旧装、装满为止，被丢弃的老内容改走摘要纪要。
pub const AI_HISTORY_TOKEN_BUDGET: usize = 24_000;

/// ㉓ 历史摘要的长度上限（字）。
pub const AI_SUMMARY_MAX_CHARS: usize = 300;

/// 粗估 token 数（启发式估算、非精确分词，只用于预算裁剪不作计费
/// 依据）：非 ASCII 字符（中文等）约 1 字 1 token，ASCII 约 4 字符
/// 1 token。
pub fn estimate_tokens(text: &str) -> usize {
    let mut tokens = 0usize;
    let mut ascii_run = 0usize;
    for ch in text.chars() {
        if ch.is_ascii() {
            ascii_run += 1;
        } else {
            tokens += ascii_run.div_ceil(4) + 1;
            ascii_run = 0;
        }
    }
    tokens + ascii_run.div_ceil(4)
}

/// ㉓ 预算裁剪（纯函数，组装与测试共用）：bodies 为正序历史正文，返回
/// 保留段的起始下标——从最新往旧累加估算 token（每条 +4 结构开销），
/// 装满预算为止；最新一条无条件保留（最新一轮不许截断）。
/// AI 文本附件入参（v1.0.1）：name 是展示文件名，content 是已解码的
/// 文本全文。前端入队时已按同一组上限校验（类型/单件/总量/件数），
/// ai_push_and_answer 里还有第二道闸防绕过；超限整条拒绝、绝不截断。
pub struct AiAttachmentIn {
    pub name: String,
    pub content: String,
}
pub const AI_ATT_MAX_SINGLE: usize = 512 * 1024;
pub const AI_ATT_MAX_TOTAL: usize = 512 * 1024;
pub const AI_ATT_MAX_COUNT: usize = 5;

pub fn ai_kept_from(bodies: &[&str]) -> usize {
    let mut used = 0usize;
    let mut kept = 0usize;
    for body in bodies.iter().rev() {
        let cost = estimate_tokens(body) + 4;
        if kept > 0 && used + cost > AI_HISTORY_TOKEN_BUDGET {
            break;
        }
        used += cost;
        kept += 1;
    }
    bodies.len() - kept
}
