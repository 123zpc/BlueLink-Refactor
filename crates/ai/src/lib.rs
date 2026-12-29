//! AI 客户端：OpenAI 兼容接口（/chat/completions），支持流式输出。
//! 错误按需求规范分成五类，各有明确中文文案（见 AiError 的展示文本）。

use futures_util::StreamExt;
use serde::{Deserialize, Serialize};
use thiserror::Error;

/// 对话消息（OpenAI 格式）。
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
pub struct ChatMessage {
    pub role: String,
    pub content: String,
}

/// 富消息（v2.6.2，#13）：保留 OpenAI 消息的完整形态——content 原样
/// （字符串/分段数组/null）、tool_calls、tool_call_id、reasoning_content。
/// 本地 API 网关与 AI 转发必须走这个类型：旧链路把消息压平为
/// (role, content 字符串)，tool_calls 被丢弃后，assistant 的
/// content=null 与失去前置的 tool 消息被上游直接拒（真 DeepSeek
/// 实测 400），长历史里只要有一对工具调用就全盘失败。
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
pub struct RichMessage {
    pub role: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub content: Option<serde_json::Value>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub tool_calls: Option<serde_json::Value>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub tool_call_id: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub reasoning_content: Option<String>,
    /// 其余字段原样携带（QA 282，A8）：name 等已知字段之外的键经
    /// flatten 收进这里、序列化时原样吐回——消息在网关里只换形态
    /// 不丢字段（全透传口径），不再按五字段白名单收窄。
    #[serde(default, flatten, skip_serializing_if = "serde_json::Map::is_empty")]
    pub extra: serde_json::Map<String, serde_json::Value>,
}

impl RichMessage {
    /// 纯文本消息的便捷构造（内部调用点用）。
    pub fn text(role: &str, content: &str) -> Self {
        Self {
            role: role.to_string(),
            content: Some(serde_json::Value::String(content.to_string())),
            tool_calls: None,
            tool_call_id: None,
            reasoning_content: None,
            extra: serde_json::Map::new(),
        }
    }
}

/// 取消息内容的纯文本：字符串直取；分段数组拼接 text 段（非文本段跳过）；
/// null/缺失为空串。与本地 API 网关旧解析口径一致。
pub fn rich_content_text(content: Option<&serde_json::Value>) -> String {
    match content {
        Some(serde_json::Value::String(s)) => s.clone(),
        Some(serde_json::Value::Array(parts)) => {
            let mut out = String::new();
            for p in parts {
                match p {
                    serde_json::Value::String(s) => out.push_str(s),
                    v if v.get("type").and_then(|t| t.as_str()) == Some("text") => {
                        if let Some(t) = v.get("text").and_then(|t| t.as_str()) {
                            out.push_str(t);
                        }
                    }
                    _ => {}
                }
            }
            out
        }
        _ => String::new(),
    }
}

/// 把富消息规范化为可直接发给上游的 JSON 消息数组（#13 核心修复）。
/// QA 282（A8）起改「底稿 + 最小修正」姿势：消息先按原样序列化
/// （content 分段数组、name 等扩展字段、未知 role 全部原样），
/// 只做两处有真 DeepSeek 实测依据的修正（2026-11-21 二分复现）：
/// 一是 assistant 的 content 缺失且无 tool_calls/reasoning_content
/// 时上游回 400，故补 content:""（空串实测可过）；带 tool_calls 时
/// content 显式置 null（规范形态，实测可过）。二是 role=tool 的
/// 消息若找不到带匹配 tool_calls 的前置 assistant 时上游回 400，
/// 故降级为 user（有意行为，实测依据同上）：内容与扩展字段不丢，
/// 仅摘除对 user 无意义且可能触发上游校验的 tool_call_id。
/// 其余一律原样——旧版在此把分段数组压平纯文本（图片段静默丢
/// 弃）、未知 role 压成 user，都是白名单收窄，不再重演。
pub fn normalize_messages(msgs: &[RichMessage]) -> Vec<serde_json::Value> {
    // 先算每条 tool 消息是否有合法前置：向前跳过连续 tool 消息，
    // 找到最近的 assistant，检查其 tool_calls 是否含本条的 id。
    let tool_ok: Vec<bool> = msgs
        .iter()
        .enumerate()
        .map(|(i, m)| {
            if m.role != "tool" {
                return false;
            }
            let Some(want) = m.tool_call_id.as_deref() else {
                return false;
            };
            let mut j = i;
            while j > 0 {
                j -= 1;
                if msgs[j].role == "tool" {
                    continue;
                }
                if msgs[j].role != "assistant" {
                    return false;
                }
                return msgs[j]
                    .tool_calls
                    .as_ref()
                    .and_then(|t| t.as_array())
                    .map(|arr| {
                        arr.iter()
                            .any(|c| c.get("id").and_then(|v| v.as_str()) == Some(want))
                    })
                    .unwrap_or(false);
            }
            false
        })
        .collect();
    msgs.iter()
        .enumerate()
        .map(|(i, m)| {
            // 底稿：消息原样序列化（扩展字段经 flatten 一并带出）
            let mut v = serde_json::to_value(m).unwrap_or_else(|_| {
                serde_json::json!({"role": m.role, "content": rich_content_text(m.content.as_ref())})
            });
            let has_calls = m
                .tool_calls
                .as_ref()
                .map(|t| t.as_array().map(|a| !a.is_empty()).unwrap_or(false))
                .unwrap_or(false);
            if m.role == "assistant" {
                if has_calls {
                    if m.content.is_none() {
                        // 规范形态：content 显式 null（序列化时被
                        // skip 掉，这里补回，实测可过）
                        v["content"] = serde_json::Value::Null;
                    }
                } else if m.content.is_none() && m.reasoning_content.is_none() {
                    // 上游硬拒形态（实测 400）：补空串
                    v["content"] = serde_json::json!("");
                }
            } else if m.role == "tool" && !tool_ok[i] {
                // 失去前置 tool_calls 的工具结果：降级为 user（有意
                // 行为，依据见头注释），内容不丢、摘 tool_call_id
                v["role"] = serde_json::json!("user");
                if let Some(obj) = v.as_object_mut() {
                    obj.remove("tool_call_id");
                }
                if m.content.is_none() {
                    // user 消息同样不许缺 content 键（评审 QA 282）
                    v["content"] = serde_json::json!("");
                }
            } else if m.role == "tool" && m.content.is_none() {
                // tool 消息缺 content 键会被上游按畸形请求拒（评审
                // QA 282）：底稿序列化 skip 掉 None，这里补空串
                v["content"] = serde_json::json!("");
            }
            // 空 tool_calls 数组不是有效形态：摘键（评审 QA 282；
            // 旧实现从不输出该键）
            if m.tool_calls
                .as_ref()
                .and_then(|t| t.as_array())
                .map(|a| a.is_empty())
                .unwrap_or(false)
            {
                if let Some(obj) = v.as_object_mut() {
                    obj.remove("tool_calls");
                }
            }
            v
        })
        .collect()
}

/// AI 错误分类（与 REQUIREMENTS 的五类错误一一对应）。
#[derive(Debug, Error)]
pub enum AiError {
    #[error("尚未配置 AI：请先在设置里填写接口地址、密钥和模型")]
    NotConfigured,
    #[error("网络连接失败：请检查网络后重试")]
    Network,
    #[error("接口拒绝了请求：密钥无效或无权限，请检查设置")]
    Auth,
    #[error("请求过于频繁或额度不足：请稍后再试")]
    RateLimited,
    #[error("接口返回异常（状态码 {0}）：请稍后重试")]
    Server(u16),
    /// 上游错误原文（v2.6.2，#13）：非鉴权/限流类失败时把上游返回的
    /// 错误正文（截断脱敏后）带出来——旧版只留状态码，上游到底拒什么
    /// 无从查起，TRAE 长历史 422 就是这样被吞掉的。
    #[error("接口返回异常（状态码 {0}）：{1}")]
    Upstream(u16, String),
    /// 上游错误原样（QA 282，A3）：状态码、错误正文与 Retry-After
    /// 完整保留（正文不截断不折叠，上限 32KB 防异常巨体）。非成功
    /// 状态一律走这个变体——401/403/429 不再只剩分类文案、正文
    /// 被丢；网关据此把上游错误原样回给调用方（含 body 里的 code
    /// 字段），应用内展示仍是这一条文案。
    #[error("接口返回异常（状态码 {status}）：{body}")]
    UpstreamRaw {
        status: u16,
        body: String,
        retry_after: Option<String>,
    },
    #[error("接口返回内容无法解析")]
    BadResponse,
    /// 被调用方取消（QA 277）：协作式取消令牌触发后流式读循环与
    /// 在飞请求立即以此收尾，上游连接随之关闭、生成中止。
    #[error("已取消")]
    Cancelled,
}

/// AI 配置（v2.2 起补全字段：流式开关、温度、最大回复长度、系统提示词）。
/// 新字段都带默认值，旧的三字段构造与旧数据不受影响。
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
pub struct AiConfig {
    pub base_url: String,
    pub api_key: String,
    pub model: String,
    /// 是否流式输出（默认开；关时整段返回）。
    #[serde(default = "default_true")]
    pub stream: bool,
    /// 温度（0–2），None 表示不传给接口、用接口默认。
    #[serde(default)]
    pub temperature: Option<f32>,
    /// 最大回复长度（tokens），None 表示不限。
    #[serde(default)]
    pub max_tokens: Option<u32>,
    /// 系统提示词（为空则不附加）。由实际调用上游的一侧自动加在消息列表最前。
    #[serde(default)]
    pub system_prompt: String,
}

fn default_true() -> bool {
    true
}

impl Default for AiConfig {
    fn default() -> Self {
        Self {
            base_url: String::new(),
            api_key: String::new(),
            model: String::new(),
            stream: true,
            temperature: None,
            max_tokens: None,
            system_prompt: String::new(),
        }
    }
}

/// 单次请求级选项（v2.6.1）：覆盖配置级参数，随请求走——本机直连时
/// 直接进请求体，经对端转发时随 AiProxy 请求带到对端、对端组装请求体时用。
/// 全部 None = 完全按配置走（旧行为）。
#[derive(Debug, Clone, Default, PartialEq)]
pub struct AiRequestOptions {
    /// 思考模式开关：Some(true)=开、Some(false)=关、None=不指定。
    /// 仅 DeepSeek 兼容接口认这个参数（见 thinking_supported），其余接口忽略。
    pub thinking: Option<bool>,
    /// 温度：Some 时覆盖配置里的温度。
    pub temperature: Option<f32>,
    /// 最大回复长度：Some 时覆盖配置里的设置。
    pub max_tokens: Option<u32>,
    /// top_p：配置里没有此项，只有请求级才有（本地 API 网关透传用）。
    pub top_p: Option<f32>,
    /// 工具声明（QA 276）：OpenAI 形态的 tools 数组原样 JSON，本地 API
    /// 网关从调用方请求里透传；Some 时原样写进上游请求体，None 不带
    /// （纯聊天行为与旧版完全一致）。转发帧 AiProxyRequest 自 QA 276
    /// 起同样承载此字段，对端路径与本机直连同口径（QA 282/A11 订正：
    /// 旧注释称「转发帧暂不承载」与实现不符，已删）。
    pub tools: Option<serde_json::Value>,
    /// 工具选择策略（QA 276）：与 tools 配套透传（字符串或对象原样）。
    pub tool_choice: Option<serde_json::Value>,
    /// 调用方原始参数底稿（QA 282，A1）：本地 API 网关把调用方请求
    /// 里除网关托管键（messages/model/stream/tools/tool_choice）外
    /// 的全部顶层字段原样收进这里（stop、response_format、
    /// max_completion_tokens、thinking、stream_options 子字段等长尾
    /// 参数都在内）；组装上游请求体时以它为底、只覆写网关必须改
    /// 的键，不再按白名单逐项提取——未知字段默认透传（全透传口径）。
    pub passthrough: Option<serde_json::Value>,
}

/// 上游真实用量（QA 280）：OpenAI 标准三项取上游真值，此前管线完全
/// 不解析 usage，本地 API 的用量只能拿字符数现编、流式更是恒 0，
/// 调用方软件（harness 类）的用量显示全错。缓存命中（QA 281）：
/// DeepSeek 形态 prompt_cache_hit_tokens 与 OpenAI 形态
/// prompt_tokens_details.cached_tokens 都认，出口统一回 OpenAI
/// 标准形态；上游没给则不带，绝不编数（QA 280 真值口径不变）。
/// 底稿（QA 282，A5）：parse 时把上游 usage 原文整份存进 raw，
/// 出口以底稿为底、只覆写标准三项与缓存命中的标准出口字段——
/// prompt_cache_miss_tokens、completion_tokens_details（reasoning
/// _tokens 等）及其余未知子字段随底稿原样透传，不再按白名单丢弃。
#[derive(Debug, Clone, Default, PartialEq)]
pub struct AiUsage {
    pub prompt_tokens: u64,
    pub completion_tokens: u64,
    pub total_tokens: u64,
    /// 缓存命中 token 数（QA 281）：上游给了才有，没给恒 None。
    pub cached_tokens: Option<u64>,
    /// 上游 usage 原文底稿（QA 282）：parse 的来源 JSON 整份；
    /// 手工构造（测试/内部合成）时为 None，出口退回标准三项形态。
    pub raw: Option<serde_json::Value>,
}

impl AiUsage {
    /// 从上游 usage JSON 解析：prompt/completion 两项缺一视为上游
    /// 没给（返回 None，出口宁可不回也不编数）；total 缺失时按两项
    /// 之和补（仍是上游真值口径，不是估算）。缓存命中两家形态都认：
    /// DeepSeek 的 prompt_cache_hit_tokens 优先，其次 OpenAI 的
    /// prompt_tokens_details.cached_tokens；都没有则 None。
    /// 原文整份存入 raw 作出口底稿（QA 282，A5）。
    pub fn parse(v: &serde_json::Value) -> Option<Self> {
        let prompt_tokens = v.get("prompt_tokens").and_then(|n| n.as_u64())?;
        let completion_tokens = v.get("completion_tokens").and_then(|n| n.as_u64())?;
        let total_tokens = v
            .get("total_tokens")
            .and_then(|n| n.as_u64())
            .unwrap_or(prompt_tokens + completion_tokens);
        let cached_tokens = v
            .get("prompt_cache_hit_tokens")
            .and_then(|n| n.as_u64())
            .or_else(|| {
                v.get("prompt_tokens_details")
                    .and_then(|d| d.get("cached_tokens"))
                    .and_then(|n| n.as_u64())
            });
        Some(Self {
            prompt_tokens,
            completion_tokens,
            total_tokens,
            cached_tokens,
            raw: Some(v.clone()),
        })
    }

    /// 出口 JSON 形态（QA 282，A5）：以底稿为底，覆写标准三项；
    /// 有缓存命中真值时把 OpenAI 标准出口字段
    /// prompt_tokens_details.cached_tokens 覆写/补齐（底稿里的
    /// 其余 details 子字段保留）；底稿没有的字段绝不合成
    /// （不编数口径不变）。无底稿时退回 QA 281 的标准形态。
    pub fn to_json(&self) -> serde_json::Value {
        let mut j = self
            .raw
            .clone()
            .filter(|r| r.is_object())
            .unwrap_or_else(|| {
                serde_json::json!({
                    "prompt_tokens": self.prompt_tokens,
                    "completion_tokens": self.completion_tokens,
                    "total_tokens": self.total_tokens,
                })
            });
        j["prompt_tokens"] = self.prompt_tokens.into();
        j["completion_tokens"] = self.completion_tokens.into();
        j["total_tokens"] = self.total_tokens.into();
        if let Some(c) = self.cached_tokens {
            let details = j.get_mut("prompt_tokens_details").filter(|d| d.is_object());
            match details {
                Some(d) => {
                    d["cached_tokens"] = c.into();
                }
                None => {
                    j["prompt_tokens_details"] = serde_json::json!({ "cached_tokens": c });
                }
            }
        }
        j
    }
}

/// 富消息调用的完整结果（QA 276）：旧返回值只有（正文，思考是否生效），
/// 结构化工具调用在解析层必然蒸发——本地 API 的调用方（harness 类工具）
/// 只能看到 DSML 原文。此结构体把上游的 tool_calls 与真实结束原因一并
/// 带回；纯聊天时 tool_calls 为 None、finish_reason 为上游原值，
/// 上层行为与旧版一致。
#[derive(Debug, Clone, Default, PartialEq)]
pub struct RichChatOutcome {
    /// 完整正文（只有工具调用、无正文时为空串，不再误报 BadResponse）。
    pub text: String,
    /// 思考开关是否真被上游接受（口径同旧返回值第二项）。
    pub thinking_applied: bool,
    /// 上游返回的结构化工具调用（OpenAI 形态 tool_calls 数组原样）；无则 None。
    pub tool_calls: Option<serde_json::Value>,
    /// 上游给的结束原因（"stop" / "tool_calls" / "length" 等）；没给则 None。
    pub finish_reason: Option<String>,
    /// 上游真实用量（QA 280）：上游给了才有；没给恒 None，出口不编数。
    pub usage: Option<AiUsage>,
    /// 思考正文全文（QA 282，A2）：上游流式/非流式回的
    /// reasoning_content 逐片累积；没回则为空串。此前响应侧全链
    /// 丢弃，接入工具看不到思考过程、多轮回喂链单向断裂。
    pub reasoning: String,
    /// 上游响应 id（QA 282，A7）：响应体/分片顶层 id 原值；
    /// 上游没给则 None，出口此时才生成，绝不冒充上游真值。
    pub id: Option<String>,
    /// 上游响应里自报的实际执行模型（QA 282，A9）：出口响应的
    /// model 以它为准，不拿配置名冒充实际执行者；没给则 None。
    pub model: Option<String>,
    /// 上游 system_fingerprint（QA 282，A7）：给了才透传。
    pub system_fingerprint: Option<String>,
}

/// 富消息流式事件（QA 282）：正文之外，思考增量、工具调用分片与
/// 响应元信息都逐个外发——旧版回调只有正文一条道，reasoning 在
/// 解析层就蒸发、工具调用只能等流结束整段带回（出口被迫收尾
/// 整段一发，A7）。Meta 在上游分片首次带出 id/model/指纹时发
/// 一次（同一响应内恒定），出口据此用上游真值组装分片。
#[derive(Debug, Clone, PartialEq)]
pub enum RichStreamEvent {
    Text(String),
    Reasoning(String),
    ToolCallFragment(serde_json::Value),
    Meta {
        id: Option<String>,
        model: Option<String>,
        system_fingerprint: Option<String>,
    },
}

/// 上游是否支持思考模式开关：目前只有 DeepSeek 兼容接口认 thinking 参数
/// （{"type":"enabled"/"disabled"}）。按接口地址判断——地址里带 deepseek
/// 字样才算，宁可漏报不可假装支持（开关没生效必须如实提示用户）。
pub fn thinking_supported(base_url: &str) -> bool {
    base_url.to_ascii_lowercase().contains("deepseek")
}

impl AiConfig {
    pub fn is_ready(&self) -> bool {
        !self.base_url.trim().is_empty()
            && !self.api_key.trim().is_empty()
            && !self.model.trim().is_empty()
    }

    /// 组装请求体：带上已设置的温度/最大长度；系统提示词自动置顶（调用方已带 system 时不重复加）。
    /// 无选项版仅供单测与旧调用点，新代码走 build_body_opts。
    #[allow(dead_code)]
    fn build_body(&self, messages: &[ChatMessage], stream: bool) -> serde_json::Value {
        self.build_body_opts(messages, stream, &AiRequestOptions::default())
            .0
    }

    /// 带请求级选项组装请求体。thinking 是否真被带上由返回值告知调用方
    /// （不支持的上游不带、且要如实提示，不许假装开了）。
    fn build_body_opts(
        &self,
        messages: &[ChatMessage],
        stream: bool,
        opts: &AiRequestOptions,
    ) -> (serde_json::Value, bool) {
        let mut msgs: Vec<serde_json::Value> = Vec::with_capacity(messages.len() + 1);
        let prompt = self.system_prompt.trim();
        if !prompt.is_empty() && messages.first().map(|m| m.role.as_str()) != Some("system") {
            msgs.push(serde_json::json!({"role": "system", "content": prompt}));
        }
        msgs.extend(
            messages
                .iter()
                .map(|m| serde_json::json!({"role": m.role, "content": m.content})),
        );
        self.assemble_body(msgs, stream, opts)
    }

    /// 富消息版请求体（v2.6.2）：消息先经 normalize_messages 规范化，
    /// 其余参数口径与 build_body_opts 完全一致。
    fn build_body_rich(
        &self,
        messages: &[RichMessage],
        stream: bool,
        opts: &AiRequestOptions,
    ) -> (serde_json::Value, bool) {
        let mut msgs: Vec<serde_json::Value> = Vec::with_capacity(messages.len() + 1);
        let prompt = self.system_prompt.trim();
        if !prompt.is_empty() && messages.first().map(|m| m.role.as_str()) != Some("system") {
            msgs.push(serde_json::json!({"role": "system", "content": prompt}));
        }
        msgs.extend(normalize_messages(messages));
        self.assemble_body(msgs, stream, opts)
    }

    /// 组装上游请求体（QA 282，A1）：以调用方参数底稿为底，只覆写
    /// 网关必须改的键——这是全透传口径的落点，旧版按封闭字段集
    /// 重建请求体，长尾参数（stop/response_format/seed 等）在前门
    /// 就被静默丢弃。覆写规则：
    /// - model/messages/stream 由网关定（执行侧配置与规范化消息）；
    /// - stream_options 与底稿合并：流式时强制 include_usage=true
    ///   拿上游真值（QA 280，下游出口再按调用方原意决定发不发），
    ///   底稿的其余子字段原样保留，不再整表覆盖；
    /// - temperature/top_p：底稿没有时才由请求级/配置级补；
    /// - 长度上限：底稿带 max_completion_tokens 或 max_tokens 时
    ///   原样保留、不按配置另补；两者都没有才按请求级/配置级补
    ///   max_tokens。例外：DeepSeek 兼容接口不认 max_completion_tokens
    ///   （实测被忽略），底稿只有它时镜像一份到 max_tokens 才真生效；
    /// - tools/tool_choice 与 thinking 由请求级选项覆写（底稿同名
    ///   键在网关入口已被托管提取，不会双写）。
    fn assemble_body(
        &self,
        msgs: Vec<serde_json::Value>,
        stream: bool,
        opts: &AiRequestOptions,
    ) -> (serde_json::Value, bool) {
        let mut body = serde_json::json!({});
        if let Some(p) = &opts.passthrough {
            if let Some(obj) = p.as_object() {
                for (k, v) in obj {
                    body[k] = v.clone();
                }
            }
        }
        body["model"] = serde_json::json!(self.model);
        body["messages"] = serde_json::Value::Array(msgs);
        body["stream"] = serde_json::json!(stream);
        // 显式 null 的语义键按「未给」处理（评审 QA 282）：null 不是
        // 有效值——thinking:null 若按「已有」保留会跳过开关布尔且
        // applied 误报，max_completion_tokens:null 会挡住配置补全并
        // 被镜像成 max_tokens:null 发给上游。一律摘除后走正常缺省
        // 逻辑；其余长尾字段的 null 不动（原样透传是调用方与上游
        // 之间的事）。
        for k in [
            "thinking",
            "max_completion_tokens",
            "max_tokens",
            "temperature",
            "top_p",
        ] {
            if body.get(k).map(|v| v.is_null()).unwrap_or(false) {
                if let Some(o) = body.as_object_mut() {
                    o.remove(k);
                }
            }
        }
        // stream_options 合并（QA 282）：底稿是对象时在它之上覆写，
        // 不是对象（调用方给的怪值）时流式按网关需要重建、非流式原样。
        if stream {
            let mut so = body
                .get("stream_options")
                .and_then(|v| v.as_object().cloned())
                .unwrap_or_default();
            // 用量回传（QA 280）：向上游强制要 usage，与下游是否
            // 要求无关——先把真值拿到手，出口再按 include_usage 决定。
            so.insert("include_usage".to_string(), serde_json::json!(true));
            body["stream_options"] = serde_json::Value::Object(so);
        }
        if body.get("temperature").is_none() {
            if let Some(t) = opts.temperature.or(self.temperature) {
                body["temperature"] = t.into();
            }
        }
        if body.get("max_tokens").is_none() && body.get("max_completion_tokens").is_none() {
            if let Some(m) = opts.max_tokens.or(self.max_tokens) {
                body["max_tokens"] = m.into();
            }
        }
        // 长度上限翻译（QA 282 真实验收补正）：DeepSeek 兼容接口不认
        // max_completion_tokens（实测原样带上会被上游忽略、生成不设
        // 限），只认 max_tokens；故对这类接口把 max_completion_tokens
        // 镜像一份到 max_tokens（原字段保留，两者并存上游亦可接受）。
        // 非 DeepSeek 接口（如 OpenAI 本家）原生认 max_completion_tokens，
        // 不动，避免给不认 max_tokens 的模型硬塞字段。
        if body.get("max_tokens").is_none() && thinking_supported(&self.base_url) {
            if let Some(m) = body.get("max_completion_tokens").cloned() {
                body["max_tokens"] = m;
            }
        }
        if body.get("top_p").is_none() {
            if let Some(p) = opts.top_p {
                body["top_p"] = p.into();
            }
        }
        // 工具声明（QA 276）：调用方给了才带，原样透传；不给则请求体里
        // 完全不出现这两个字段（纯聊天与旧版逐字节一致）。
        if let Some(t) = &opts.tools {
            body["tools"] = t.clone();
            // tool_choice 只随 tools 一起带（评审 QA 276 二轮 #1）：
            // 单独出现会被上游按畸形请求拒绝
            if let Some(tc) = &opts.tool_choice {
                body["tool_choice"] = tc.clone();
            }
        }
        // 思考模式：底稿带了 thinking（如网关调用方给的对象形态，
        // 可能含 budget_tokens 等附加键）就原样保留、不许用开关
        // 布尔覆写丢键；没给底稿时才按请求级布尔开关（界面/帧）
        // 生成标准形态。仅 DeepSeek 兼容接口认 thinking 参数，
        // 其余接口经第二个返回值如实告知未生效。reasoning_effort
        // 等其余思考控制字段一直在底稿里原样透传（QA 282，A6：
        // 不再硬编码 None 把调用方的思考控制无声吞掉）。
        let mut thinking_applied = false;
        if body.get("thinking").is_some() {
            thinking_applied = thinking_supported(&self.base_url);
        } else if let Some(on) = opts.thinking {
            if thinking_supported(&self.base_url) {
                body["thinking"] = serde_json::json!({
                    "type": if on { "enabled" } else { "disabled" }
                });
                thinking_applied = true;
            }
        }
        (body, thinking_applied)
    }
}

/// 流式字节的增量 UTF-8 解码器（v2.6.5，#4）：网络块边界任意切分，
/// 一个多字节汉字可能被劈成两半分落前后两块。旧实现对每块单独
/// from_utf8_lossy——劈开的汉字两半各自变成替换符（U+FFFD），回复里
/// 出现「一□□话」式乱码、时有时无全看切口。此解码器保留未完的尾
/// 字节到下一块，只在完整字符边界解码；真正非法的字节（上游不是
/// UTF-8 时）才按 lossy 语义替换单个字节，绝不连累后续字符。
#[derive(Default)]
pub struct Utf8StreamDecoder {
    pending: Vec<u8>,
}

impl Utf8StreamDecoder {
    pub fn new() -> Self {
        Self::default()
    }

    /// 喂入一块字节，返回本块能完整解出的文本（未完尾字节留待下块）。
    pub fn push(&mut self, bytes: &[u8]) -> String {
        self.pending.extend_from_slice(bytes);
        let mut out = String::new();
        loop {
            match std::str::from_utf8(&self.pending) {
                Ok(s) => {
                    out.push_str(s);
                    self.pending.clear();
                    break;
                }
                Err(e) => {
                    let valid = e.valid_up_to();
                    if valid > 0 {
                        // valid_up_to 之前的部分按 Utf8Error 的约定必是合法
                        // UTF-8（valid_up_to 即首个非法字节的位置），故此次
                        // from_utf8 必成功；用 expect 而不用 unchecked：
                        // 万一约定被打破也只 panic、不 UB（P2-3）。
                        let s = std::str::from_utf8(&self.pending[..valid])
                            .expect("valid_up_to 之前的字节必是合法 UTF-8");
                        out.push_str(s);
                        self.pending.drain(..valid);
                    }
                    match e.error_len() {
                        // 尾部是不完整的多字节序列：留着等下一块拼齐
                        None => break,
                        // 中间真有非法字节：替换这一个字节后继续，不许整段变替换符
                        Some(n) => {
                            out.push('\u{FFFD}');
                            self.pending.drain(..n.min(self.pending.len()));
                        }
                    }
                }
            }
        }
        out
    }

    /// 流结束时收尾：残留的未完字节按 lossy 语义给出（正常流不该有残留）。
    pub fn finish(&mut self) -> String {
        if self.pending.is_empty() {
            return String::new();
        }
        let s = String::from_utf8_lossy(&self.pending).into_owned();
        self.pending.clear();
        s
    }
}

/// 从一行 SSE 数据中提取增量文本（纯函数，便于测试）。
/// 返回 None 表示该行不带增量（如 [DONE] 或心跳）。
pub fn parse_sse_delta(line: &str) -> Option<String> {
    let data = line.strip_prefix("data:")?.trim();
    if data == "[DONE]" || data.is_empty() {
        return None;
    }
    let v: serde_json::Value = serde_json::from_str(data).ok()?;
    v.pointer("/choices/0/delta/content")?
        .as_str()
        .map(|s| s.to_string())
}

/// 一行 SSE 数据的富解析结果（QA 276，纯函数）：正文增量之外，还带
/// 工具调用分片与结束原因——旧 parse_sse_delta 只取正文，上游即使
/// 返回了结构化 tool_calls 也会被整段丢弃。
#[derive(Debug, Default, PartialEq)]
pub struct SseRichDelta {
    /// 正文增量（本行没有正文增量时 None）。
    pub content: Option<String>,
    /// 思考正文增量（QA 282，A2）：delta.reasoning_content；没给则 None。
    pub reasoning: Option<String>,
    /// 本行的工具调用分片（delta.tool_calls 数组元素原样，带 index）。
    pub tool_call_fragments: Vec<serde_json::Value>,
    /// 本行给出的结束原因（只在收尾行非 null）；没给则 None。
    pub finish_reason: Option<String>,
    /// 本行带的上游真实用量（QA 280）：只在末尾 usage 分片出现
    /// （该分片 choices 为空数组）；没给则 None。
    pub usage: Option<AiUsage>,
    /// 响应元信息（QA 282，A7/A9）：分片顶层 id / model /
    /// system_fingerprint，同一响应内恒定；没给则 None。
    pub id: Option<String>,
    pub model: Option<String>,
    pub system_fingerprint: Option<String>,
}

pub fn parse_sse_rich_delta(line: &str) -> Option<SseRichDelta> {
    let data = line.strip_prefix("data:")?.trim();
    if data == "[DONE]" || data.is_empty() {
        return None;
    }
    let v: serde_json::Value = serde_json::from_str(data).ok()?;
    let mut out = SseRichDelta::default();
    // 用量分片（QA 280）：OpenAI 形态下 choices 为空、usage 在顶层，
    // 不能因取不到 choice 就整行丢弃——真值只在这一行出现。
    if let Some(u) = v.get("usage").filter(|u| !u.is_null()) {
        out.usage = AiUsage::parse(u);
    }
    out.id = v.get("id").and_then(|i| i.as_str()).map(|s| s.to_string());
    out.model = v
        .get("model")
        .and_then(|m| m.as_str())
        .map(|s| s.to_string());
    out.system_fingerprint = v
        .get("system_fingerprint")
        .and_then(|f| f.as_str())
        .map(|s| s.to_string());
    let Some(choice) = v.pointer("/choices/0") else {
        // 没有任何 choice 又没有用量 → 与本解析无关的行（只带
        // 元信息的行仍要交出去，出口要用上游真值组装分片）
        return if out.usage.is_some()
            || out.id.is_some()
            || out.model.is_some()
            || out.system_fingerprint.is_some()
        {
            Some(out)
        } else {
            None
        };
    };
    if let Some(c) = choice.pointer("/delta/content").and_then(|c| c.as_str()) {
        out.content = Some(c.to_string());
    }
    if let Some(r) = choice
        .pointer("/delta/reasoning_content")
        .and_then(|r| r.as_str())
    {
        if !r.is_empty() {
            out.reasoning = Some(r.to_string());
        }
    }
    if let Some(arr) = choice
        .pointer("/delta/tool_calls")
        .and_then(|t| t.as_array())
    {
        out.tool_call_fragments = arr.clone();
    }
    if let Some(f) = choice.get("finish_reason").and_then(|f| f.as_str()) {
        out.finish_reason = Some(f.to_string());
    }
    Some(out)
}

/// 流式工具调用分片聚合（QA 276）：上游把一次工具调用拆成多片增量——
/// id/type/函数名通常只在首片出现，arguments 是逐段追加的字符串片段。
/// 按 index 分组拼接，流结束时产出完整的 OpenAI 形态 tool_calls 数组。
#[derive(Debug, Default)]
pub struct ToolCallAssembler {
    calls: Vec<serde_json::Value>,
    /// 各槽位是否真收到过分片（评审 QA 276 二轮 #2）：上游若只发
    /// index=1（不合规范），finish 不许把占位的空 call 0 一起输出。
    touched: Vec<bool>,
}

impl ToolCallAssembler {
    pub fn new() -> Self {
        Self::default()
    }

    /// 喂入一片 delta.tool_calls 元素（以其 index 定位所属调用）。
    pub fn push(&mut self, frag: &serde_json::Value) {
        let idx = frag.get("index").and_then(|i| i.as_u64()).unwrap_or(0) as usize;
        while self.calls.len() <= idx {
            self.calls.push(serde_json::json!({
                "id": "",
                "type": "function",
                "function": {"name": "", "arguments": ""}
            }));
            self.touched.push(false);
        }
        self.touched[idx] = true;
        let slot = &mut self.calls[idx];
        if let Some(id) = frag.get("id").and_then(|v| v.as_str()) {
            if !id.is_empty() {
                slot["id"] = serde_json::Value::String(id.to_string());
            }
        }
        if let Some(t) = frag.get("type").and_then(|v| v.as_str()) {
            if !t.is_empty() {
                slot["type"] = serde_json::Value::String(t.to_string());
            }
        }
        if let Some(f) = frag.get("function") {
            // 函数名与 arguments 同为增量语义：非空片段依次往后拼。
            if let Some(n) = f.get("name").and_then(|v| v.as_str()) {
                if !n.is_empty() {
                    let mut cur = slot["function"]["name"].as_str().unwrap_or("").to_string();
                    cur.push_str(n);
                    slot["function"]["name"] = serde_json::Value::String(cur);
                }
            }
            if let Some(a) = f.get("arguments").and_then(|v| v.as_str()) {
                if !a.is_empty() {
                    let mut cur = slot["function"]["arguments"]
                        .as_str()
                        .unwrap_or("")
                        .to_string();
                    cur.push_str(a);
                    slot["function"]["arguments"] = serde_json::Value::String(cur);
                }
            }
        }
    }

    /// 拼好的 tool_calls 数组；从未收到任何分片时返回 None。
    /// 只输出真收到过分片的槽位（占位空槽剔除，见 touched 注释）。
    pub fn finish(self) -> Option<serde_json::Value> {
        let calls: Vec<serde_json::Value> = self
            .calls
            .into_iter()
            .zip(self.touched)
            .filter(|(_, t)| *t)
            .map(|(c, _)| c)
            .collect();
        if calls.is_empty() {
            None
        } else {
            Some(serde_json::Value::Array(calls))
        }
    }
}

/// DSML 标记的固定前缀（DeepSeek 原生工具调用的线上格式）。某些上游/
/// 中转不认 tools 参数、只回纯文本时，模型的调用意图会以这种形态
/// 写进正文——QA 276 的兜底层负责把它翻回结构化 tool_calls。
const DSML_OPEN: &str = "<｜｜DSML｜｜";
const DSML_CLOSE: &str = "</｜｜DSML｜｜";

fn dsml_skip_ws(s: &str, mut pos: usize) -> usize {
    while pos < s.len() && s.as_bytes()[pos].is_ascii_whitespace() {
        pos += 1;
    }
    pos
}

/// 找 DSML 开标签 `<｜｜DSML｜｜ 关键词 …>`：从 from 起扫描前缀，
/// 关键词对不上（含别的 DSML 标签）就继续找下一处。命中返回
/// （标签起始, `>` 之后的位置）；标签属性段一并跳过（tool_calls 无属性，
/// 属性解析由 invoke/parameter 的专用解析做，这里只用于块边界定位）。
fn find_dsml_open(s: &str, from: usize, keyword: &str) -> Option<(usize, usize)> {
    let mut i = from;
    while let Some(rel) = s[i..].find(DSML_OPEN) {
        let start = i + rel;
        let pos = dsml_skip_ws(s, start + DSML_OPEN.len());
        if s[pos..].starts_with(keyword) {
            // 关键词后只许空白紧跟 '>'（tool_calls 标签无属性）：中间夹了
            // 任意文本（如 "tool_calls 任意文本 >"）一律不算开标签，
            // 防止把正文连同假块一起误吞（评审 QA 276 #1）。
            let p = dsml_skip_ws(s, pos + keyword.len());
            if s.as_bytes().get(p) == Some(&b'>') {
                return Some((start, p + 1));
            }
        }
        i = start + DSML_OPEN.len();
    }
    None
}

/// 找 DSML 闭标签 `</｜｜DSML｜｜ 关键词>`，口径同 find_dsml_open。
fn find_dsml_close(s: &str, from: usize, keyword: &str) -> Option<(usize, usize)> {
    let mut i = from;
    while let Some(rel) = s[i..].find(DSML_CLOSE) {
        let start = i + rel;
        let mut pos = dsml_skip_ws(s, start + DSML_CLOSE.len());
        if s[pos..].starts_with(keyword) {
            pos += keyword.len();
            pos = dsml_skip_ws(s, pos);
            if s.as_bytes().get(pos) == Some(&b'>') {
                return Some((start, pos + 1));
            }
        }
        i = start + DSML_CLOSE.len();
    }
    None
}

/// 从标签属性段里取 key="value"（key 前须是段首或空白，防子串误配）。
fn dsml_attr(attrs: &str, key: &str) -> Option<String> {
    let pat = format!("{key}=\"");
    let mut i = 0;
    while let Some(rel) = attrs[i..].find(&pat) {
        let start = i + rel;
        if start == 0 || attrs.as_bytes()[start - 1].is_ascii_whitespace() {
            let vstart = start + pat.len();
            let vend = attrs[vstart..].find('"')? + vstart;
            return Some(attrs[vstart..vend].to_string());
        }
        i = start + pat.len();
    }
    None
}

/// 解析一个 invoke 开标签（pos 须在 DSML_OPEN 处）：返回（函数名, `>` 后位置）。
fn parse_dsml_invoke_open(s: &str, pos: usize) -> Option<(String, usize)> {
    if !s[pos..].starts_with(DSML_OPEN) {
        return None;
    }
    let mut p = dsml_skip_ws(s, pos + DSML_OPEN.len());
    if !s[p..].starts_with("invoke") {
        return None;
    }
    p += "invoke".len();
    if !s
        .as_bytes()
        .get(p)
        .map(|b| b.is_ascii_whitespace())
        .unwrap_or(false)
    {
        return None;
    }
    let gt = s[p..].find('>')? + p;
    let name = dsml_attr(&s[p..gt], "name")?;
    Some((name, gt + 1))
}

/// 解析一个 parameter 元素：返回（参数名, 参数值, `</…parameter>` 后位置）。
/// string="true"（或缺省）时值恒为字符串（内容长得像 JSON 也不许变型）；
/// string="false" 时值按 JSON 解析嵌入，坏 JSON 整块判失败、不吞内容。
fn parse_dsml_parameter(s: &str, pos: usize) -> Option<(String, serde_json::Value, usize)> {
    if !s[pos..].starts_with(DSML_OPEN) {
        return None;
    }
    let mut p = dsml_skip_ws(s, pos + DSML_OPEN.len());
    if !s[p..].starts_with("parameter") {
        return None;
    }
    p += "parameter".len();
    if !s
        .as_bytes()
        .get(p)
        .map(|b| b.is_ascii_whitespace())
        .unwrap_or(false)
    {
        return None;
    }
    let gt = s[p..].find('>')? + p;
    let attrs = &s[p..gt];
    let name = dsml_attr(attrs, "name")?;
    let is_string = dsml_attr(attrs, "string")
        .map(|v| v != "false")
        .unwrap_or(true);
    let vstart = gt + 1;
    let (cstart, cend) = find_dsml_close(s, vstart, "parameter")?;
    let raw = &s[vstart..cstart];
    let value = if is_string {
        serde_json::Value::String(raw.to_string())
    } else {
        serde_json::from_str::<serde_json::Value>(raw.trim()).ok()?
    };
    Some((name, value, cend))
}

/// 解析 tool_calls 块内部（一个或多个 invoke）：任一处语法不成立
/// 返回 None（整块按普通正文处理，绝不吞内容）。arguments 按
/// OpenAI 形态组装为 JSON 对象字符串：字符串参数原样、JSON 参数
/// （string="false"）解析后嵌入。DSML 没有调用 id，按序号合成。
fn parse_dsml_invokes(inner: &str) -> Option<serde_json::Value> {
    let mut calls: Vec<serde_json::Value> = Vec::new();
    let mut pos = dsml_skip_ws(inner, 0);
    while pos < inner.len() {
        let (name, next) = parse_dsml_invoke_open(inner, pos)?;
        pos = next;
        let mut args = serde_json::Map::new();
        loop {
            pos = dsml_skip_ws(inner, pos);
            if let Some((_, cend)) = match_dsml_close_at(inner, pos, "invoke") {
                pos = cend;
                break;
            }
            let (pname, pval, next) = parse_dsml_parameter(inner, pos)?;
            args.insert(pname, pval);
            pos = next;
        }
        calls.push(serde_json::json!({
            "id": format!("call_{}", calls.len()),
            "type": "function",
            "function": {
                "name": name,
                "arguments": serde_json::Value::Object(args).to_string(),
            }
        }));
        pos = dsml_skip_ws(inner, pos);
    }
    if calls.is_empty() {
        None
    } else {
        Some(serde_json::Value::Array(calls))
    }
}

/// pos 处恰好是某个 DSML 闭标签时返回（起始, `>` 后位置）。
fn match_dsml_close_at(s: &str, pos: usize, keyword: &str) -> Option<(usize, usize)> {
    if !s[pos..].starts_with(DSML_CLOSE) {
        return None;
    }
    let mut p = dsml_skip_ws(s, pos + DSML_CLOSE.len());
    if !s[p..].starts_with(keyword) {
        return None;
    }
    p += keyword.len();
    p = dsml_skip_ws(s, p);
    if s.as_bytes().get(p) == Some(&b'>') {
        Some((pos, p + 1))
    } else {
        None
    }
}

/// DSML 兜底解析（QA 276）：在正文里找第一个**语法完整**的
/// tool_calls 块并翻成结构化 tool_calls，返回（剥离该块后的正文,
/// tool_calls）。找不到完整块、或块内语法不成立时返回 None——
/// 正文原样保留，一个字都不吞。语法不成立的候选块会被跳过，
/// 继续找后面的候选（正文里偶然出现的类似字样不误伤真调用）。
pub fn parse_dsml_tool_calls(text: &str) -> Option<(String, serde_json::Value)> {
    let mut from = 0;
    loop {
        let (bs, inner_start) = find_dsml_open(text, from, "tool_calls")?;
        match find_dsml_close(text, inner_start, "tool_calls") {
            Some((bes, be)) => {
                if let Some(calls) = parse_dsml_invokes(&text[inner_start..bes]) {
                    let mut clean = String::with_capacity(text.len());
                    clean.push_str(&text[..bs]);
                    clean.push_str(&text[be..]);
                    return Some((clean, calls));
                }
                from = be;
            }
            None => {
                from = inner_start;
            }
        }
    }
}

/// DSML 兜底的收尾处理（QA 276）：仅当本次请求带了工具声明、且上游
/// 没给结构化 tool_calls 时，才尝试把正文里的 DSML 块翻成结构化
/// 调用；命中时结束原因由 stop/缺失修正为 tool_calls。任一条件不
/// 满足则原样返回——没带 tools 的请求绝不启用这层。
pub fn apply_dsml_fallback(
    text: String,
    tool_calls: Option<serde_json::Value>,
    finish_reason: Option<String>,
    tools_requested: bool,
) -> (String, Option<serde_json::Value>, Option<String>) {
    if !tools_requested || tool_calls.is_some() {
        return (text, tool_calls, finish_reason);
    }
    match parse_dsml_tool_calls(&text) {
        Some((clean, calls)) => {
            let fr = match finish_reason.as_deref() {
                None | Some("stop") => Some("tool_calls".to_string()),
                _ => finish_reason,
            };
            (clean, Some(calls), fr)
        }
        None => (text, None, finish_reason),
    }
}

/// DSML 流式过滤器（QA 276）：带 tools 的流式回复逐片过此过滤，
/// 可能属于 DSML 块的文本先扣住，确保跨分片切分时既不漏解析、
/// 也不把半截标记吐给调用方。块的裁定（提取为调用 / 原样放行）
/// 延迟到流结束统一做：若上游随后给出了结构化 tool_calls，扣住的
/// 正文必须原样放行、不许被摘除丢失（评审 QA 276 #2）；裁定口径
/// 与 parse_dsml_tool_calls 一致（第一个语法完整的块）。
#[derive(Default)]
pub struct DsmlStreamFilter {
    pending: String,
    /// 已确认块起始：其后整段扣住，待 finish 统一裁定。
    holding_block: bool,
    /// 已放行（上游给出了结构化调用）：此后增量直通。
    passthrough: bool,
}

enum BlockStart {
    /// 已是完整的 tool_calls 开标签
    Complete,
    /// 还不足以判定（分片可能把标签切断），先扣住
    Partial,
    /// 不是 tool_calls 块起始
    NotBlock,
}

/// 判定以 DSML_OPEN 开头的 rest 是否 tool_calls 块起始。
fn classify_dsml_block_start(rest: &str) -> BlockStart {
    let after = dsml_skip_ws(rest, DSML_OPEN.len());
    let s = &rest[after..];
    let kw = "tool_calls";
    if s.len() < kw.len() {
        return if kw.starts_with(s) {
            BlockStart::Partial
        } else {
            BlockStart::NotBlock
        };
    }
    if !s.starts_with(kw) {
        return BlockStart::NotBlock;
    }
    // 关键词后只许空白紧跟 '>'（与 find_dsml_open 同口径，评审 QA 276 #1）：
    // 还没看到后续字节时按未定处理，已看到别的字符则明确不是块起始。
    let tail = dsml_skip_ws(s, kw.len());
    match s.as_bytes().get(tail) {
        None => BlockStart::Partial,
        Some(b'>') => BlockStart::Complete,
        _ => BlockStart::NotBlock,
    }
}

/// text 尾部与 DSML_OPEN 前缀重合的长度（分片把标记切断时扣住这截）。
fn dsml_partial_prefix_len(text: &str) -> usize {
    let mut k = DSML_OPEN.len().min(text.len());
    while k > 0 {
        if let Some(prefix) = DSML_OPEN.get(..k) {
            if text.ends_with(prefix) {
                return k;
            }
        }
        k -= 1;
    }
    0
}

impl DsmlStreamFilter {
    pub fn new() -> Self {
        Self::default()
    }

    /// 喂入一片正文增量，返回此刻可安全外发的文本（可为空串）。
    pub fn push(&mut self, delta: &str) -> String {
        if self.passthrough {
            return delta.to_string();
        }
        self.pending.push_str(delta);
        if self.holding_block {
            return String::new();
        }
        let mut out = String::new();
        loop {
            let Some(rel) = self.pending.find(DSML_OPEN) else {
                // 无标记：除尾部可能被切断的标记前缀外全部外发
                let keep = dsml_partial_prefix_len(&self.pending);
                let cut = self.pending.len() - keep;
                out.push_str(&self.pending[..cut]);
                self.pending.drain(..cut);
                break;
            };
            match classify_dsml_block_start(&self.pending[rel..]) {
                BlockStart::NotBlock => {
                    // 假标记：把标记本身当正文发出，继续扫后面
                    let upto = rel + DSML_OPEN.len();
                    out.push_str(&self.pending[..upto]);
                    self.pending.drain(..upto);
                }
                BlockStart::Partial => {
                    // 标记可能被分片切断：标记前正文先发，其余扣住待续
                    out.push_str(&self.pending[..rel]);
                    self.pending.drain(..rel);
                    break;
                }
                BlockStart::Complete => {
                    // 块起始确认：起始前正文先发，其后整段扣住——是否
                    // 提取等流结束时按「上游有无结构化调用」统一裁定
                    out.push_str(&self.pending[..rel]);
                    self.pending.drain(..rel);
                    self.holding_block = true;
                    break;
                }
            }
        }
        out
    }

    /// 上游已给出结构化 tool_calls 分片时调用：扣住的文本原样放行、
    /// 过滤器转直通（与非流式兜底「有结构化调用则不提取」同门控）。
    pub fn release(&mut self) -> String {
        self.passthrough = true;
        std::mem::take(&mut self.pending)
    }

    /// 流结束：返回（剩余应外发文本, 提取到的工具调用）。
    /// has_structured 为 true（上游给了结构化调用）时扣住段原样放行；
    /// 否则对扣住段做完整块解析，命中才剥离，未命中一字不吞。
    pub fn finish(self, has_structured: bool) -> (String, Option<serde_json::Value>) {
        if has_structured || !self.holding_block {
            return (self.pending, None);
        }
        match parse_dsml_tool_calls(&self.pending) {
            Some((clean, calls)) => (clean, Some(calls)),
            None => (self.pending, None),
        }
    }
}

/// 协作式取消令牌（QA 277）：克隆共享同一状态，任一克隆 cancel()
/// 后全部观察者立即醒来。基于 watch 通道（电平触发、不丢唤醒）：
/// 取消发生在等待开始之前，cancelled() 也会立即返回。三条路径
/// （本地 API / 问 AI / 蓝牙转发）统一用它传递「停止生成」。
#[derive(Debug, Clone)]
pub struct CancelToken {
    tx: std::sync::Arc<tokio::sync::watch::Sender<bool>>,
}

impl Default for CancelToken {
    fn default() -> Self {
        Self::new()
    }
}

impl CancelToken {
    pub fn new() -> Self {
        let (tx, _) = tokio::sync::watch::channel(false);
        Self {
            tx: std::sync::Arc::new(tx),
        }
    }

    /// 触发取消（幂等，重复调用无副作用）。
    pub fn cancel(&self) {
        // 必须用 send_replace（FF04-1）：watch::send 在无订阅者时
        // 直接返回 Err、值根本不写入——取消若发生在任何一次
        // cancelled() 订阅建立之前（或两次等待之间的间隙），用
        // send 会被静默丢弃、生成永不停。send_replace 无条件写
        // 值，先到的取消由后续订阅的 borrow 立即可见，头注释
        // 承诺的电平触发/不丢唤醒才真正成立。
        self.tx.send_replace(true);
    }

    pub fn is_cancelled(&self) -> bool {
        *self.tx.borrow()
    }

    /// 是否与另一令牌共享同一状态（克隆关系）：命令层清槽时
    /// 据此确认槽里躺的还是不是本命令的令牌（FF03-2）。
    pub fn is_same(&self, other: &Self) -> bool {
        std::sync::Arc::ptr_eq(&self.tx, &other.tx)
    }

    /// 等到取消触发；已经触发时立即返回。
    pub async fn cancelled(&self) {
        let mut rx = self.tx.subscribe();
        loop {
            if *rx.borrow() {
                return;
            }
            if rx.changed().await.is_err() {
                return;
            }
        }
    }
}

/// 富消息流式的逐行吸收状态（QA 282）：把一行 SSE 富解析结果拆成
/// 对外事件并累积最终结果——正文过 DSML 过滤、思考直通、工具
/// 分片既逐片外发也按 index 拼装、元信息首次见时发一次 Meta。
struct RichStreamState {
    full: String,
    reasoning: String,
    assembler: ToolCallAssembler,
    finish_reason: Option<String>,
    /// 上游真实用量（QA 280）：末尾 usage 分片到达时捕获，后到为准。
    usage: Option<AiUsage>,
    id: Option<String>,
    model: Option<String>,
    system_fingerprint: Option<String>,
    meta_sent: bool,
    /// 已发 Meta 的快照（评审 QA 282）：元信息分多行陆续到达时
    /// 快照有变就补发一次，下游按覆写语义取最新，不再丢晚到项。
    meta_snapshot: (Option<String>, Option<String>, Option<String>),
    /// DSML 流式过滤（QA 276）：仅带 tools 时启用，防半截标记外漏；
    /// 没带 tools 时为 None、正文逐片直通，与旧版逐字节一致。
    dsml_filter: Option<DsmlStreamFilter>,
}

impl RichStreamState {
    fn new(tools_requested: bool) -> Self {
        Self {
            full: String::new(),
            reasoning: String::new(),
            assembler: ToolCallAssembler::new(),
            finish_reason: None,
            usage: None,
            id: None,
            model: None,
            system_fingerprint: None,
            meta_sent: false,
            meta_snapshot: (None, None, None),
            dsml_filter: if tools_requested {
                Some(DsmlStreamFilter::new())
            } else {
                None
            },
        }
    }

    fn absorb(&mut self, d: SseRichDelta, emit: &mut dyn FnMut(RichStreamEvent)) {
        // 元信息：同一响应内恒定，首次拿到任一项就发一次 Meta，
        // 出口赶在首个内容分片之前用上上游真值（QA 282，A7/A9）
        if d.id.is_some() {
            self.id = d.id.clone();
        }
        if d.model.is_some() {
            self.model = d.model.clone();
        }
        if d.system_fingerprint.is_some() {
            self.system_fingerprint = d.system_fingerprint.clone();
        }
        // 首次拿到任一项就发 Meta；其后快照有变（晚到的项补齐）
        // 就补发一次，下游覆写取最新（评审 QA 282）
        let snapshot = (
            self.id.clone(),
            self.model.clone(),
            self.system_fingerprint.clone(),
        );
        if (snapshot.0.is_some() || snapshot.1.is_some() || snapshot.2.is_some())
            && (!self.meta_sent || snapshot != self.meta_snapshot)
        {
            self.meta_sent = true;
            self.meta_snapshot = snapshot.clone();
            emit(RichStreamEvent::Meta {
                id: snapshot.0,
                model: snapshot.1,
                system_fingerprint: snapshot.2,
            });
        }
        if let Some(r) = &d.reasoning {
            self.reasoning.push_str(r);
            emit(RichStreamEvent::Reasoning(r.clone()));
        }
        if let Some(c) = &d.content {
            match &mut self.dsml_filter {
                Some(f) => {
                    let out = f.push(c);
                    if !out.is_empty() {
                        self.full.push_str(&out);
                        emit(RichStreamEvent::Text(out));
                    }
                }
                None => {
                    self.full.push_str(c);
                    emit(RichStreamEvent::Text(c.clone()));
                }
            }
        }
        if !d.tool_call_fragments.is_empty() {
            // 上游已给结构化调用：DSML 过滤立即放行扣住的
            // 正文（评审 QA 276 #2），此后增量直通
            if let Some(f) = &mut self.dsml_filter {
                let out = f.release();
                if !out.is_empty() {
                    self.full.push_str(&out);
                    emit(RichStreamEvent::Text(out));
                }
            }
        }
        for frag in &d.tool_call_fragments {
            self.assembler.push(frag);
            // 分片逐片外发（QA 282，A7）：出口与上游同节奏转发，
            // 不再等流结束整段一发
            emit(RichStreamEvent::ToolCallFragment(frag.clone()));
        }
        if d.finish_reason.is_some() {
            self.finish_reason = d.finish_reason;
        }
        if d.usage.is_some() {
            self.usage = d.usage;
        }
    }

    /// 流结束收尾：DSML 扣住段放行/提取（口径同 QA 276），返回
    /// （工具调用，结束原因）。提取出的调用在此逐个补发分片事件，
    /// 让流式出口也能看见它们（非流式提取发生在 finish 时点）。
    fn finish(
        &mut self,
        emit: &mut dyn FnMut(RichStreamEvent),
    ) -> (Option<serde_json::Value>, Option<String>) {
        let mut tool_calls = std::mem::take(&mut self.assembler).finish();
        if let Some(f) = self.dsml_filter.take() {
            let (rest, extracted) = f.finish(tool_calls.is_some());
            if !rest.is_empty() {
                self.full.push_str(&rest);
                emit(RichStreamEvent::Text(rest));
            }
            if tool_calls.is_none() && extracted.is_some() {
                tool_calls = extracted;
                if let Some(calls) = tool_calls.as_ref().and_then(|t| t.as_array()) {
                    for (i, c) in calls.iter().enumerate() {
                        let mut frag = c.clone();
                        if let Some(obj) = frag.as_object_mut() {
                            obj.insert("index".to_string(), serde_json::json!(i));
                        }
                        emit(RichStreamEvent::ToolCallFragment(frag));
                    }
                }
                if matches!(self.finish_reason.as_deref(), None | Some("stop")) {
                    self.finish_reason = Some("tool_calls".to_string());
                }
            }
        }
        (tool_calls, self.finish_reason.clone())
    }
}

/// AI 客户端。
pub struct AiClient {
    cfg: AiConfig,
    http: reqwest::Client,
}

impl AiClient {
    /// 构建可复用的 HTTP 客户端（带连接与单次读静默超时），供上层节点共享连接池与 TLS 会话。
    pub fn build_http_client() -> reqwest::Client {
        reqwest::Client::builder()
            // 超时兜底（QA 277）：连接 15 秒、单次读静默 300 秒。
            // read_timeout 是「两次读之间」的上限、不是总时长——
            // 长生成只要持续吐字就不会触发，只兜上游彻底挂死
            // （旧版无任何超时，挂死即永等，只能靠外部丢 future）。
            .connect_timeout(std::time::Duration::from_secs(15))
            .read_timeout(std::time::Duration::from_secs(300))
            .build()
            .unwrap_or_else(|_| {
                // 构建失败回退也不能静默丢掉超时（P04-1）：只设
                // 超时的 builder 失败近乎不可能，真失败多半是
                // TLS 栈初始化问题——原样重建一次，超时仍在；
                // 再失败才退默认客户端（此时 TLS 已坏、带不带
                // 超时都连不上，不构成额外风险）。
                reqwest::Client::builder()
                    .connect_timeout(std::time::Duration::from_secs(15))
                    .read_timeout(std::time::Duration::from_secs(300))
                    .build()
                    .unwrap_or_else(|_| reqwest::Client::new())
            })
    }

    /// 使用外部共享的 HTTP 客户端构造 AI 客户端，避免每次请求重建连接池与 TLS 握手。
    pub fn with_http(cfg: AiConfig, http: reqwest::Client) -> Self {
        Self { cfg, http }
    }

    pub fn new(cfg: AiConfig) -> Self {
        Self::with_http(cfg, Self::build_http_client())
    }

    fn endpoint(&self) -> String {
        format!(
            "{}/chat/completions",
            self.cfg.base_url.trim_end_matches('/')
        )
    }

    fn check_ready(&self) -> Result<(), AiError> {
        if self.cfg.is_ready() {
            Ok(())
        } else {
            Err(AiError::NotConfigured)
        }
    }

    /// 非成功状态 → 错误（QA 282，A3）：不再按状态码分类丢正文——
    /// 状态码、错误正文（原样保留，上限 32KB）与 Retry-After 一并
    /// 装进 UpstreamRaw，网关据此原样回给调用方；正文天然不含请求
    /// 头，绝不回显密钥。正文为空时以状态码合成一句说明（出口仍
    /// 是上游状态码，不编造上游没给的错误结构）。
    /// 读错误体同样与取消赛跑（P04-2）：上游回了错误状态又挂住
    /// 正文时，点停止不能陪它等到 read_timeout 兜底才收尾。
    async fn status_error(resp: reqwest::Response, cancel: Option<&CancelToken>) -> AiError {
        let code = resp.status().as_u16();
        let retry_after = resp
            .headers()
            .get(reqwest::header::RETRY_AFTER)
            .and_then(|v| v.to_str().ok())
            .map(|s| s.to_string());
        let body = match cancel {
            Some(tok) => tokio::select! {
                biased;
                _ = tok.cancelled() => return AiError::Cancelled,
                t = resp.text() => t.unwrap_or_default(),
            },
            None => resp.text().await.unwrap_or_default(),
        };
        // 按字节截断到 32KB（评审 QA 282：旧实现按字符数截断，
        // 多字节正文实际可达上限数倍）；在字符边界处收口
        let body: String = if body.len() > 32 * 1024 {
            let mut end = 32 * 1024;
            while !body.is_char_boundary(end) {
                end -= 1;
            }
            body[..end].to_string()
        } else {
            body
        };
        let body = if body.trim().is_empty() {
            format!("上游以状态码 {code} 拒绝了请求，未附错误正文")
        } else {
            body
        };
        AiError::UpstreamRaw {
            status: code,
            body,
            retry_after,
        }
    }

    /// 发出请求并等响应头：带取消令牌时与取消赛跑——非流式调用的
    /// 生成全程都压在这一 await 上（上游生成完才回响应头），不赛跑
    /// 的话点停止要等整段生成结束（QA 277）。
    async fn send_cancellable(
        &self,
        body: &serde_json::Value,
        cancel: Option<&CancelToken>,
    ) -> Result<reqwest::Response, AiError> {
        let req = self
            .http
            .post(self.endpoint())
            .bearer_auth(&self.cfg.api_key)
            .json(body);
        match cancel {
            Some(tok) => tokio::select! {
                biased;
                _ = tok.cancelled() => Err(AiError::Cancelled),
                r = req.send() => r.map_err(|_| AiError::Network),
            },
            None => req.send().await.map_err(|_| AiError::Network),
        }
    }

    /// 读完整响应体解析 JSON：同样与取消赛跑（响应头已到、体还没
    /// 读完时取消也要能立刻收尾）。
    async fn json_cancellable(
        resp: reqwest::Response,
        cancel: Option<&CancelToken>,
    ) -> Result<serde_json::Value, AiError> {
        match cancel {
            Some(tok) => tokio::select! {
                biased;
                _ = tok.cancelled() => Err(AiError::Cancelled),
                r = resp.json() => r.map_err(|_| AiError::BadResponse),
            },
            None => resp.json().await.map_err(|_| AiError::BadResponse),
        }
    }

    /// 流式对话：每收到一段增量就回调 on_delta，结束返回完整文本。
    pub async fn chat_stream<F: FnMut(&str)>(
        &self,
        messages: &[ChatMessage],
        on_delta: F,
    ) -> Result<String, AiError> {
        Ok(self
            .chat_stream_opts(messages, &AiRequestOptions::default(), None, on_delta)
            .await?
            .0)
    }

    /// 带请求级选项的流式对话：返回（完整文本，思考开关是否真被上游
    /// 接受，上游真实用量，思考正文）。用量口径同富消息路径
    /// （QA 280）；思考正文是数据通路（QA 282，A2）：解析层累积
    /// 带回，界面呈现保持现状（问 AI 暂不展示，见 QA 282 报告）。
    /// cancel 为 Some 时流式读循环逐片与取消赛跑：令牌触发立即以
    /// AiError::Cancelled 收尾（响应流随之丢弃、上游连接关闭）。
    pub async fn chat_stream_opts<F: FnMut(&str)>(
        &self,
        messages: &[ChatMessage],
        opts: &AiRequestOptions,
        cancel: Option<&CancelToken>,
        mut on_delta: F,
    ) -> Result<(String, bool, Option<AiUsage>, String), AiError> {
        self.check_ready()?;
        let (body, thinking_applied) = self.cfg.build_body_opts(messages, true, opts);
        let resp = self.send_cancellable(&body, cancel).await?;
        if !resp.status().is_success() {
            return Err(Self::status_error(resp, cancel).await);
        }
        let mut full = String::new();
        let mut reasoning = String::new();
        let mut usage: Option<AiUsage> = None;
        let mut buffer = String::new();
        let mut decoder = Utf8StreamDecoder::new();
        let mut stream = resp.bytes_stream();
        // 一行的吸收：正文走回调、思考与用量累积（与富解析同口径）
        fn absorb_plain(
            line: &str,
            full: &mut String,
            reasoning: &mut String,
            usage: &mut Option<AiUsage>,
            on_delta: &mut dyn FnMut(&str),
        ) {
            if let Some(d) = parse_sse_rich_delta(line) {
                if let Some(r) = &d.reasoning {
                    reasoning.push_str(r);
                }
                if let Some(c) = &d.content {
                    full.push_str(c);
                    on_delta(c);
                }
                if d.usage.is_some() {
                    *usage = d.usage;
                }
            }
        }
        loop {
            let next = match cancel {
                Some(tok) => tokio::select! {
                    biased;
                    _ = tok.cancelled() => return Err(AiError::Cancelled),
                    n = stream.next() => n,
                },
                None => stream.next().await,
            };
            let Some(chunk) = next else { break };
            let bytes = chunk.map_err(|_| AiError::Network)?;
            buffer.push_str(&decoder.push(&bytes));
            while let Some(pos) = buffer.find('\n') {
                let line: String = buffer.drain(..=pos).collect();
                absorb_plain(
                    line.trim(),
                    &mut full,
                    &mut reasoning,
                    &mut usage,
                    &mut on_delta,
                );
            }
        }
        buffer.push_str(&decoder.finish());
        absorb_plain(
            buffer.trim(),
            &mut full,
            &mut reasoning,
            &mut usage,
            &mut on_delta,
        );
        // 只有思考没有正文（如 reasoner 被长度截断在思考阶段）也是
        // 有效输出，不许误杀丢思考（评审 QA 282）
        if full.is_empty() && reasoning.is_empty() {
            return Err(AiError::BadResponse);
        }
        Ok((full, thinking_applied, usage, reasoning))
    }

    /// 非流式对话（代理模式与连通性测试用）。
    pub async fn chat_once(&self, messages: &[ChatMessage]) -> Result<String, AiError> {
        Ok(self
            .chat_once_opts(messages, &AiRequestOptions::default(), None)
            .await?
            .0)
    }

    /// 带请求级选项的非流式对话：返回（完整文本，思考开关是否真被上游
    /// 接受，上游真实用量，思考正文）。思考正文口径同流式版
    /// （QA 282，A2 数据通路）。cancel 语义同流式版（QA 277）。
    pub async fn chat_once_opts(
        &self,
        messages: &[ChatMessage],
        opts: &AiRequestOptions,
        cancel: Option<&CancelToken>,
    ) -> Result<(String, bool, Option<AiUsage>, String), AiError> {
        self.check_ready()?;
        let (body, thinking_applied) = self.cfg.build_body_opts(messages, false, opts);
        let resp = self.send_cancellable(&body, cancel).await?;
        if !resp.status().is_success() {
            return Err(Self::status_error(resp, cancel).await);
        }
        let v: serde_json::Value = Self::json_cancellable(resp, cancel).await?;
        let text = v
            .pointer("/choices/0/message/content")
            .and_then(|c| c.as_str())
            .map(|s| s.to_string())
            .ok_or(AiError::BadResponse)?;
        let usage = v.get("usage").and_then(AiUsage::parse);
        let reasoning = v
            .pointer("/choices/0/message/reasoning_content")
            .and_then(|r| r.as_str())
            .unwrap_or("")
            .to_string();
        Ok((text, thinking_applied, usage, reasoning))
    }

    /// 富消息流式对话（v2.6.2）：网关/转发专用，消息形态完整保留。
    /// QA 276 起返回 RichChatOutcome：正文增量仍经 on_delta 逐片回调，
    /// 工具调用分片在内部按 index 拼好后随结果整段带回。
    /// 本函数是事件版的正文-only 包装（QA 282）：只需要正文的旧
    /// 调用点行为不变，需要思考/工具分片/元信息的走事件版。
    pub async fn chat_rich_stream_opts<F: FnMut(&str)>(
        &self,
        messages: &[RichMessage],
        opts: &AiRequestOptions,
        cancel: Option<&CancelToken>,
        mut on_delta: F,
    ) -> Result<RichChatOutcome, AiError> {
        self.chat_rich_stream_events(messages, opts, cancel, |e| {
            if let RichStreamEvent::Text(t) = e {
                on_delta(&t);
            }
        })
        .await
    }

    /// 富消息流式对话·事件版（QA 282）：正文、思考增量、工具调用
    /// 分片与响应元信息逐个经 on_event 外发——网关出口据此实时组装
    /// OpenAI 流式分片（reasoning_content 增量、tool_calls 逐片、
    /// 首片 role），不再等流结束整段带回。结果 RichChatOutcome
    /// 口径与正文版完全一致（分片在内部照旧按 index 拼好）。
    pub async fn chat_rich_stream_events<F: FnMut(RichStreamEvent)>(
        &self,
        messages: &[RichMessage],
        opts: &AiRequestOptions,
        cancel: Option<&CancelToken>,
        mut on_event: F,
    ) -> Result<RichChatOutcome, AiError> {
        self.check_ready()?;
        let (body, thinking_applied) = self.cfg.build_body_rich(messages, true, opts);
        let resp = self.send_cancellable(&body, cancel).await?;
        if !resp.status().is_success() {
            return Err(Self::status_error(resp, cancel).await);
        }
        let mut st = RichStreamState::new(opts.tools.is_some());
        let mut buffer = String::new();
        let mut decoder = Utf8StreamDecoder::new();
        let mut stream = resp.bytes_stream();
        loop {
            // 逐片与取消赛跑（QA 277）：令牌触发立即收尾，响应流
            // 随之丢弃、上游连接关闭——不等下一片到达才察觉。
            let next = match cancel {
                Some(tok) => tokio::select! {
                    biased;
                    _ = tok.cancelled() => return Err(AiError::Cancelled),
                    n = stream.next() => n,
                },
                None => stream.next().await,
            };
            let Some(chunk) = next else { break };
            let bytes = chunk.map_err(|_| AiError::Network)?;
            buffer.push_str(&decoder.push(&bytes));
            while let Some(pos) = buffer.find('\n') {
                let line: String = buffer.drain(..=pos).collect();
                if let Some(d) = parse_sse_rich_delta(line.trim()) {
                    st.absorb(d, &mut on_event);
                }
            }
        }
        buffer.push_str(&decoder.finish());
        if let Some(d) = parse_sse_rich_delta(buffer.trim()) {
            st.absorb(d, &mut on_event);
        }
        let (tool_calls, finish_reason) = st.finish(&mut on_event);
        // 正文与工具调用都为空才是异常响应（纯工具调用回复正文为空属正常，
        // 旧版在此误报 BadResponse、整段吞掉调用）。
        if st.full.is_empty() && tool_calls.is_none() && st.reasoning.is_empty() {
            return Err(AiError::BadResponse);
        }
        Ok(RichChatOutcome {
            text: st.full,
            thinking_applied,
            tool_calls,
            finish_reason,
            usage: st.usage,
            reasoning: st.reasoning,
            id: st.id,
            model: st.model,
            system_fingerprint: st.system_fingerprint,
        })
    }

    /// 富消息非流式对话（v2.6.2）。QA 276 起一并带回结构化工具调用
    /// 与上游真实结束原因（见 RichChatOutcome）。
    pub async fn chat_rich_once_opts(
        &self,
        messages: &[RichMessage],
        opts: &AiRequestOptions,
        cancel: Option<&CancelToken>,
    ) -> Result<RichChatOutcome, AiError> {
        self.check_ready()?;
        let (body, thinking_applied) = self.cfg.build_body_rich(messages, false, opts);
        let resp = self.send_cancellable(&body, cancel).await?;
        if !resp.status().is_success() {
            return Err(Self::status_error(resp, cancel).await);
        }
        let v: serde_json::Value = Self::json_cancellable(resp, cancel).await?;
        let tool_calls = v
            .pointer("/choices/0/message/tool_calls")
            .and_then(|t| t.as_array())
            .filter(|a| !a.is_empty())
            .cloned()
            .map(serde_json::Value::Array);
        let finish_reason = v
            .pointer("/choices/0/finish_reason")
            .and_then(|f| f.as_str())
            .map(|s| s.to_string());
        let text = match v
            .pointer("/choices/0/message/content")
            .and_then(|c| c.as_str())
        {
            Some(s) => s.to_string(),
            // 带工具调用时 content 合法地为 null/缺失：正文按空串处理
            None if tool_calls.is_some() => String::new(),
            None => return Err(AiError::BadResponse),
        };
        let (text, tool_calls, finish_reason) =
            apply_dsml_fallback(text, tool_calls, finish_reason, opts.tools.is_some());
        // 上游真实用量（QA 280）：响应体 usage 原样解析，没给则 None。
        let usage = v.get("usage").and_then(AiUsage::parse);
        // 思考正文与响应元信息（QA 282，A2/A7/A9）：message 里的
        // reasoning_content 与顶层 id/model/system_fingerprint
        // 原样带回，此前在解析层整段蒸发。
        let reasoning = v
            .pointer("/choices/0/message/reasoning_content")
            .and_then(|r| r.as_str())
            .unwrap_or("")
            .to_string();
        Ok(RichChatOutcome {
            text,
            thinking_applied,
            tool_calls,
            finish_reason,
            usage,
            reasoning,
            id: v.get("id").and_then(|i| i.as_str()).map(|s| s.to_string()),
            model: v
                .get("model")
                .and_then(|m| m.as_str())
                .map(|s| s.to_string()),
            system_fingerprint: v
                .get("system_fingerprint")
                .and_then(|f| f.as_str())
                .map(|s| s.to_string()),
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn sse增量解析() {
        let line = r#"data: {"choices":[{"delta":{"content":"你好"}}]}"#;
        assert_eq!(parse_sse_delta(line).as_deref(), Some("你好"));
        assert_eq!(parse_sse_delta("data: [DONE]"), None);
        assert_eq!(parse_sse_delta(": heartbeat"), None);
        assert_eq!(parse_sse_delta(r#"data: {"choices":[{"delta":{}}]}"#), None);
    }

    /// QA 276：富解析要同时拿出正文、工具分片与结束原因，[DONE]/心跳仍为 None。
    #[test]
    fn sse富解析提取工具分片与结束原因() {
        let line = r#"data: {"choices":[{"delta":{"tool_calls":[{"index":0,"id":"call_1","type":"function","function":{"name":"echo","arguments":""}}]},"finish_reason":null}]}"#;
        let d = parse_sse_rich_delta(line).unwrap();
        assert_eq!(d.content, None);
        assert_eq!(d.tool_call_fragments.len(), 1);
        assert_eq!(d.tool_call_fragments[0]["function"]["name"], "echo");
        assert_eq!(d.finish_reason, None);
        let fin = r#"data: {"choices":[{"delta":{},"finish_reason":"tool_calls"}]}"#;
        let d = parse_sse_rich_delta(fin).unwrap();
        assert_eq!(d.finish_reason.as_deref(), Some("tool_calls"));
        assert_eq!(parse_sse_rich_delta("data: [DONE]"), None);
        assert_eq!(parse_sse_rich_delta(": heartbeat"), None);
    }

    /// QA 276：分片按 index 分组拼接——arguments 逐段追加、两个调用交错也不串。
    #[test]
    fn 工具调用分片按index拼接() {
        let mut a = ToolCallAssembler::new();
        a.push(&serde_json::json!({"index":0,"id":"call_1","type":"function","function":{"name":"echo","arguments":""}}));
        a.push(&serde_json::json!({"index":1,"id":"call_2","type":"function","function":{"name":"read","arguments":"{\"pa"}}));
        a.push(&serde_json::json!({"index":0,"function":{"arguments":"{\"text\":"}}));
        a.push(&serde_json::json!({"index":1,"function":{"arguments":"th\":\"x\"}"}}));
        a.push(&serde_json::json!({"index":0,"function":{"arguments":"\"hi\"}"}}));
        let calls = a.finish().expect("应有工具调用");
        let arr = calls.as_array().unwrap();
        assert_eq!(arr.len(), 2);
        assert_eq!(arr[0]["id"], "call_1");
        assert_eq!(arr[0]["function"]["name"], "echo");
        assert_eq!(arr[0]["function"]["arguments"], "{\"text\":\"hi\"}");
        assert_eq!(arr[1]["function"]["name"], "read");
        assert_eq!(arr[1]["function"]["arguments"], "{\"path\":\"x\"}");
        // 从未收到分片 → None（纯聊天不凭空造出 tool_calls）
        assert_eq!(ToolCallAssembler::new().finish(), None);
        // 评审二轮 #2：只有 index=1 的分片（不合规范的上游）时，
        // finish 只输出真调用，不带占位的空 call 0
        let mut a = ToolCallAssembler::new();
        a.push(&serde_json::json!({"index":1,"id":"call_9","type":"function","function":{"name":"echo","arguments":"{}"}}));
        let calls = a.finish().expect("应有工具调用");
        let arr = calls.as_array().unwrap();
        assert_eq!(arr.len(), 1);
        assert_eq!(arr[0]["id"], "call_9");
    }

    /// QA 276：工具声明只在 opts 给了时才进请求体，给了则原样透传。
    #[test]
    fn 工具声明写入富消息请求体() {
        let cfg = AiConfig {
            base_url: "https://api.deepseek.com".into(),
            api_key: "k".into(),
            model: "deepseek-chat".into(),
            ..Default::default()
        };
        let msgs = vec![RichMessage::text("user", "回声你好")];
        let tools = serde_json::json!([{
            "type": "function",
            "function": {"name": "echo", "parameters": {"type": "object"}}
        }]);
        let opts = AiRequestOptions {
            tools: Some(tools.clone()),
            tool_choice: Some(serde_json::json!("auto")),
            ..Default::default()
        };
        let (body, _) = cfg.build_body_rich(&msgs, false, &opts);
        assert_eq!(body["tools"], tools);
        assert_eq!(body["tool_choice"], "auto");
        // 不给：请求体里完全不出现（纯聊天与旧版一致）
        let (body, _) = cfg.build_body_rich(&msgs, false, &AiRequestOptions::default());
        assert!(body.get("tools").is_none());
        assert!(body.get("tool_choice").is_none());
        // 评审二轮 #1：只有 tool_choice、没有 tools 时两者都不许出现
        let opts = AiRequestOptions {
            tool_choice: Some(serde_json::json!("auto")),
            ..Default::default()
        };
        let (body, _) = cfg.build_body_rich(&msgs, false, &opts);
        assert!(body.get("tools").is_none());
        assert!(body.get("tool_choice").is_none());
    }

    /// 本地桩上游：随机端口收一次请求（记录请求体原文），按给定正文回一次。
    /// 返回（接口地址, 捕获到的请求体）。
    fn 桩上游(
        响应正文: String,
        内容类型: &str,
    ) -> (String, std::sync::Arc<std::sync::Mutex<String>>) {
        use std::io::{Read, Write};
        let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let port = listener.local_addr().unwrap().port();
        let captured = std::sync::Arc::new(std::sync::Mutex::new(String::new()));
        let cap2 = captured.clone();
        let ctype = 内容类型.to_string();
        std::thread::spawn(move || {
            let Ok((mut sock, _)) = listener.accept() else {
                return;
            };
            let mut buf: Vec<u8> = Vec::new();
            let mut tmp = [0u8; 4096];
            let mut header_end: Option<usize> = None;
            let mut content_length = 0usize;
            loop {
                let n = sock.read(&mut tmp).unwrap_or(0);
                if n == 0 {
                    break;
                }
                buf.extend_from_slice(&tmp[..n]);
                if header_end.is_none() {
                    if let Some(pos) = buf.windows(4).position(|w| w == b"\r\n\r\n") {
                        header_end = Some(pos + 4);
                        let head = String::from_utf8_lossy(&buf[..pos]).to_string();
                        for line in head.lines() {
                            if let Some((k, v)) = line.split_once(':') {
                                if k.trim().eq_ignore_ascii_case("content-length") {
                                    content_length = v.trim().parse().unwrap_or(0);
                                }
                            }
                        }
                    }
                }
                if let Some(he) = header_end {
                    if buf.len() >= he + content_length {
                        break;
                    }
                }
            }
            if let Some(he) = header_end {
                *cap2.lock().unwrap() = String::from_utf8_lossy(&buf[he..]).to_string();
            }
            let resp = format!(
                "HTTP/1.1 200 OK\r\ncontent-type: {ctype}\r\ncontent-length: {}\r\nconnection: close\r\n\r\n{响应正文}",
                响应正文.len()
            );
            let _ = sock.write_all(resp.as_bytes());
            let _ = sock.flush();
        });
        (format!("http://127.0.0.1:{port}"), captured)
    }

    fn 桩客户端(地址: String) -> AiClient {
        AiClient::new(AiConfig {
            base_url: 地址,
            api_key: "k".into(),
            model: "m".into(),
            ..Default::default()
        })
    }

    fn echo工具声明() -> AiRequestOptions {
        AiRequestOptions {
            tools: Some(serde_json::json!([{
                "type": "function",
                "function": {
                    "name": "echo",
                    "description": "回声",
                    "parameters": {"type": "object", "properties": {"text": {"type": "string"}}}
                }
            }])),
            ..Default::default()
        }
    }

    /// QA 280：用量解析口径——标准三项原样取；total 缺失按两项之和
    /// 补；核心项缺失视为没给。QA 281：OpenAI 形态的缓存命中要进
    /// 结构并回出口；没给缓存字段时出口不带 prompt_tokens_details。
    #[test]
    fn 用量解析口径() {
        let u = AiUsage::parse(&serde_json::json!({
            "prompt_tokens": 100, "completion_tokens": 30, "total_tokens": 130,
            "prompt_tokens_details": {"cached_tokens": 40}
        }))
        .expect("完整三项应解析");
        assert_eq!(
            u,
            AiUsage {
                prompt_tokens: 100,
                completion_tokens: 30,
                total_tokens: 130,
                cached_tokens: Some(40),
                raw: Some(serde_json::json!({
                    "prompt_tokens": 100, "completion_tokens": 30, "total_tokens": 130,
                    "prompt_tokens_details": {"cached_tokens": 40}
                }))
            }
        );
        // 出口带回 OpenAI 标准形态的缓存命中
        let j = u.to_json();
        assert_eq!(j["prompt_tokens_details"]["cached_tokens"], 40);
        let u = AiUsage::parse(&serde_json::json!({
            "prompt_tokens": 100, "completion_tokens": 30
        }))
        .expect("缺 total 应按和补");
        assert_eq!(u.total_tokens, 130);
        assert_eq!(u.cached_tokens, None);
        assert_eq!(
            AiUsage::parse(&serde_json::json!({"completion_tokens": 30})),
            None
        );
        assert_eq!(AiUsage::parse(&serde_json::json!(null)), None);
        // 出口形态：标准三项；没缓存真值时不带 details（不编数）
        let j = u.to_json();
        assert_eq!(j["prompt_tokens"], 100);
        assert_eq!(j["completion_tokens"], 30);
        assert_eq!(j["total_tokens"], 130);
        assert!(j.get("prompt_tokens_details").is_none());
    }

    /// QA 281：DeepSeek 形态的缓存命中（prompt_cache_hit_tokens）
    /// 必须解析进结构，出口翻译成 OpenAI 标准形态；命中为 0 也是
    /// 上游真值，照样回（与“没给”严格区分）。
    #[test]
    fn 用量缓存命中字段解析() {
        let u = AiUsage::parse(&serde_json::json!({
            "prompt_tokens": 100, "completion_tokens": 30, "total_tokens": 130,
            "prompt_cache_hit_tokens": 88, "prompt_cache_miss_tokens": 12
        }))
        .expect("完整三项应解析");
        assert_eq!(u.cached_tokens, Some(88));
        let j = u.to_json();
        assert_eq!(j["prompt_tokens_details"]["cached_tokens"], 88);
        // 两家形态同时出现时以 DeepSeek 形态为准
        let u = AiUsage::parse(&serde_json::json!({
            "prompt_tokens": 100, "completion_tokens": 30, "total_tokens": 130,
            "prompt_cache_hit_tokens": 88,
            "prompt_tokens_details": {"cached_tokens": 40}
        }))
        .expect("完整三项应解析");
        assert_eq!(u.cached_tokens, Some(88));
        // 命中 0 是真值不是没给
        let u = AiUsage::parse(&serde_json::json!({
            "prompt_tokens": 100, "completion_tokens": 30, "total_tokens": 130,
            "prompt_cache_hit_tokens": 0, "prompt_cache_miss_tokens": 100
        }))
        .expect("完整三项应解析");
        assert_eq!(u.cached_tokens, Some(0));
        assert_eq!(u.to_json()["prompt_tokens_details"]["cached_tokens"], 0);
    }

    /// QA 280：流式请求体主动带 stream_options.include_usage（无论
    /// 下游是否要求）；非流式不带。usage 分片（choices 为空）必须
    /// 被富解析认出，不许因取不到 choice 整行丢弃。
    #[test]
    fn 流式请求体带include_usage且用量分片可解析() {
        let cfg = AiConfig {
            base_url: "https://api.deepseek.com".into(),
            api_key: "k".into(),
            model: "deepseek-chat".into(),
            ..Default::default()
        };
        let msgs = vec![RichMessage::text("user", "在吗")];
        let (body, _) = cfg.build_body_rich(&msgs, true, &AiRequestOptions::default());
        assert_eq!(body["stream_options"]["include_usage"], true);
        let (body, _) = cfg.build_body_rich(&msgs, false, &AiRequestOptions::default());
        assert!(body.get("stream_options").is_none());

        let line = r#"data: {"choices":[],"usage":{"prompt_tokens":100,"completion_tokens":30,"total_tokens":130}}"#;
        let d = parse_sse_rich_delta(line).expect("用量分片应被认出");
        assert_eq!(d.content, None);
        assert_eq!(
            d.usage,
            Some(AiUsage {
                prompt_tokens: 100,
                completion_tokens: 30,
                total_tokens: 130,
                cached_tokens: None,
                raw: Some(serde_json::json!({
                    "prompt_tokens": 100, "completion_tokens": 30, "total_tokens": 130
                }))
            })
        );
        // 普通内容分片不带用量
        let line = r#"data: {"choices":[{"delta":{"content":"你"},"finish_reason":null}]}"#;
        let d = parse_sse_rich_delta(line).unwrap();
        assert_eq!(d.usage, None);
    }

    /// QA 280 非流式：桩上游回已知 usage，客户端必须逐项原样带回。
    #[test]
    fn 非流式带回真实用量() {
        let resp = r#"{"choices":[{"message":{"role":"assistant","content":"你好"},"finish_reason":"stop"}],"usage":{"prompt_tokens":321,"completion_tokens":12,"total_tokens":333}}"#;
        let (addr, _) = 桩上游(resp.to_string(), "application/json");
        let client = 桩客户端(addr);
        let msgs = vec![RichMessage::text("user", "在吗")];
        let rt = tokio::runtime::Runtime::new().unwrap();
        let out = rt
            .block_on(client.chat_rich_once_opts(&msgs, &AiRequestOptions::default(), None))
            .expect("调用应成功");
        assert_eq!(out.text, "你好");
        assert_eq!(
            out.usage,
            Some(AiUsage {
                prompt_tokens: 321,
                completion_tokens: 12,
                total_tokens: 333,
                cached_tokens: None,
                raw: Some(serde_json::json!({
                    "prompt_tokens": 321, "completion_tokens": 12, "total_tokens": 333
                }))
            })
        );
    }

    /// QA 280 非流式：上游不回 usage 时，调用级必须带回 None
    /// （不许现编、不许拿字符数凑数）。
    #[test]
    fn 非流式上游不回用量时带回空() {
        let resp = r#"{"choices":[{"message":{"role":"assistant","content":"你好"},"finish_reason":"stop"}]}"#;
        let (addr, _) = 桩上游(resp.to_string(), "application/json");
        let client = 桩客户端(addr);
        let msgs = vec![RichMessage::text("user", "在吗")];
        let rt = tokio::runtime::Runtime::new().unwrap();
        let out = rt
            .block_on(client.chat_rich_once_opts(&msgs, &AiRequestOptions::default(), None))
            .expect("调用应成功");
        assert_eq!(out.text, "你好");
        assert_eq!(out.usage, None);
    }

    /// QA 280 流式：上游全程不发 usage 分片时，调用级必须带回 None。
    #[test]
    fn 流式上游不回用量时带回空() {
        let sse = concat!(
            "data: {\"choices\":[{\"delta\":{\"content\":\"你好\"},\"finish_reason\":null}]}\n\n",
            "data: {\"choices\":[{\"delta\":{},\"finish_reason\":\"stop\"}]}\n\n",
            "data: [DONE]\n\n"
        );
        let (addr, _) = 桩上游(sse.to_string(), "text/event-stream");
        let client = 桩客户端(addr);
        let msgs = vec![RichMessage::text("user", "在吗")];
        let rt = tokio::runtime::Runtime::new().unwrap();
        let out = rt
            .block_on(client.chat_rich_stream_opts(
                &msgs,
                &AiRequestOptions::default(),
                None,
                |_| {},
            ))
            .expect("调用应成功");
        assert_eq!(out.text, "你好");
        assert_eq!(out.usage, None);
    }

    /// QA 280 流式：末尾 usage 分片（choices 为空）里的真值必须带回，
    /// 且请求体确实向桩上游要了 include_usage。
    #[test]
    fn 流式带回真实用量() {
        let sse = concat!(
            "data: {\"choices\":[{\"delta\":{\"content\":\"你好\"},\"finish_reason\":null}]}\n\n",
            "data: {\"choices\":[{\"delta\":{},\"finish_reason\":\"stop\"}]}\n\n",
            "data: {\"choices\":[],\"usage\":{\"prompt_tokens\":50,\"completion_tokens\":2,\"total_tokens\":52}}\n\n",
            "data: [DONE]\n\n"
        );
        let (addr, captured) = 桩上游(sse.to_string(), "text/event-stream");
        let client = 桩客户端(addr);
        let msgs = vec![RichMessage::text("user", "在吗")];
        let rt = tokio::runtime::Runtime::new().unwrap();
        let out = rt
            .block_on(client.chat_rich_stream_opts(
                &msgs,
                &AiRequestOptions::default(),
                None,
                |_| {},
            ))
            .expect("调用应成功");
        assert_eq!(out.text, "你好");
        assert_eq!(
            out.usage,
            Some(AiUsage {
                prompt_tokens: 50,
                completion_tokens: 2,
                total_tokens: 52,
                cached_tokens: None,
                raw: Some(serde_json::json!({
                    "prompt_tokens": 50, "completion_tokens": 2, "total_tokens": 52
                }))
            })
        );
        let sent: serde_json::Value =
            serde_json::from_str(&captured.lock().unwrap()).expect("请求体应为 JSON");
        assert_eq!(sent["stream_options"]["include_usage"], true);
    }

    /// QA 281 流式：末尾 usage 分片带 DeepSeek 形态缓存命中时，
    /// 调用级必须逐项带回（命中数与上游原文一致）。
    #[test]
    fn 流式分片带回缓存命中() {
        let sse = concat!(
            "data: {\"choices\":[{\"delta\":{\"content\":\"你好\"},\"finish_reason\":null}]}\n\n",
            "data: {\"choices\":[{\"delta\":{},\"finish_reason\":\"stop\"}]}\n\n",
            "data: {\"choices\":[],\"usage\":{\"prompt_tokens\":50,\"completion_tokens\":2,\"total_tokens\":52,\"prompt_cache_hit_tokens\":44,\"prompt_cache_miss_tokens\":6}}\n\n",
            "data: [DONE]\n\n"
        );
        let (addr, _) = 桩上游(sse.to_string(), "text/event-stream");
        let client = 桩客户端(addr);
        let msgs = vec![RichMessage::text("user", "在吗")];
        let rt = tokio::runtime::Runtime::new().unwrap();
        let out = rt
            .block_on(client.chat_rich_stream_opts(
                &msgs,
                &AiRequestOptions::default(),
                None,
                |_| {},
            ))
            .expect("调用应成功");
        assert_eq!(out.text, "你好");
        assert_eq!(
            out.usage,
            Some(AiUsage {
                prompt_tokens: 50,
                completion_tokens: 2,
                total_tokens: 52,
                cached_tokens: Some(44),
                raw: Some(serde_json::json!({
                    "prompt_tokens": 50, "completion_tokens": 2, "total_tokens": 52,
                    "prompt_cache_hit_tokens": 44, "prompt_cache_miss_tokens": 6
                }))
            })
        );
    }

    /// QA 276 非流式：桩上游返回结构化 tool_calls，客户端必须原样带回，
    /// 且请求体里确实带了 tools（声明下行、结构上行两头都通）。
    #[test]
    fn 非流式工具调用结构化带回() {
        let resp = r#"{"choices":[{"message":{"role":"assistant","content":null,"tool_calls":[{"id":"call_1","type":"function","function":{"name":"echo","arguments":"{\"text\":\"hi\"}"}}]},"finish_reason":"tool_calls"}]}"#;
        let (addr, captured) = 桩上游(resp.to_string(), "application/json");
        let client = 桩客户端(addr);
        let msgs = vec![RichMessage::text("user", "回声 hi")];
        let rt = tokio::runtime::Runtime::new().unwrap();
        let out = rt
            .block_on(client.chat_rich_once_opts(&msgs, &echo工具声明(), None))
            .expect("调用应成功");
        assert_eq!(out.text, "");
        assert_eq!(out.finish_reason.as_deref(), Some("tool_calls"));
        let calls = out.tool_calls.expect("应带回 tool_calls");
        assert_eq!(calls[0]["id"], "call_1");
        assert_eq!(calls[0]["function"]["name"], "echo");
        assert_eq!(calls[0]["function"]["arguments"], "{\"text\":\"hi\"}");
        let sent: serde_json::Value =
            serde_json::from_str(&captured.lock().unwrap()).expect("请求体应为 JSON");
        assert_eq!(sent["tools"][0]["function"]["name"], "echo");
    }

    /// QA 276 流式：arguments 被拆成多片逐段下发，客户端须按 index 拼回
    /// 完整字符串；结束原因取上游收尾行的 tool_calls。
    #[test]
    fn 流式工具调用分片拼回() {
        let sse = concat!(
            "data: {\"choices\":[{\"delta\":{\"role\":\"assistant\",\"tool_calls\":[{\"index\":0,\"id\":\"call_1\",\"type\":\"function\",\"function\":{\"name\":\"echo\",\"arguments\":\"\"}}]},\"finish_reason\":null}]}\n\n",
            "data: {\"choices\":[{\"delta\":{\"tool_calls\":[{\"index\":0,\"function\":{\"arguments\":\"{\\\"text\\\":\"}}]},\"finish_reason\":null}]}\n\n",
            "data: {\"choices\":[{\"delta\":{\"tool_calls\":[{\"index\":0,\"function\":{\"arguments\":\"\\\"hi\\\"}\"}}]},\"finish_reason\":null}]}\n\n",
            "data: {\"choices\":[{\"delta\":{},\"finish_reason\":\"tool_calls\"}]}\n\n",
            "data: [DONE]\n\n"
        );
        let (addr, captured) = 桩上游(sse.to_string(), "text/event-stream");
        let client = 桩客户端(addr);
        let msgs = vec![RichMessage::text("user", "回声 hi")];
        let rt = tokio::runtime::Runtime::new().unwrap();
        let mut deltas: Vec<String> = Vec::new();
        let out = rt
            .block_on(
                client.chat_rich_stream_opts(&msgs, &echo工具声明(), None, |d| {
                    deltas.push(d.to_string())
                }),
            )
            .expect("调用应成功");
        assert_eq!(out.text, "");
        assert!(deltas.is_empty(), "纯工具调用不应产生正文增量");
        assert_eq!(out.finish_reason.as_deref(), Some("tool_calls"));
        let calls = out.tool_calls.expect("应带回 tool_calls");
        assert_eq!(calls[0]["id"], "call_1");
        assert_eq!(calls[0]["function"]["name"], "echo");
        assert_eq!(calls[0]["function"]["arguments"], "{\"text\":\"hi\"}");
        let sent: serde_json::Value =
            serde_json::from_str(&captured.lock().unwrap()).expect("请求体应为 JSON");
        assert_eq!(sent["tools"][0]["function"]["name"], "echo");
        assert_eq!(sent["stream"], true);
    }

    /// QA 276 回归：不带 tools 的纯聊天，请求体不出现 tools、正文与
    /// 结束原因与旧版口径一致（非流式 + 流式各一遍）。
    #[test]
    fn 纯聊天回归不变() {
        // 非流式
        let resp = r#"{"choices":[{"message":{"role":"assistant","content":"你好"},"finish_reason":"stop"}]}"#;
        let (addr, captured) = 桩上游(resp.to_string(), "application/json");
        let client = 桩客户端(addr);
        let msgs = vec![RichMessage::text("user", "在吗")];
        let rt = tokio::runtime::Runtime::new().unwrap();
        let out = rt
            .block_on(client.chat_rich_once_opts(&msgs, &AiRequestOptions::default(), None))
            .expect("调用应成功");
        assert_eq!(out.text, "你好");
        assert_eq!(out.tool_calls, None);
        assert_eq!(out.finish_reason.as_deref(), Some("stop"));
        let sent: serde_json::Value =
            serde_json::from_str(&captured.lock().unwrap()).expect("请求体应为 JSON");
        assert!(sent.get("tools").is_none());
        assert!(sent.get("tool_choice").is_none());
        // 流式
        let sse = concat!(
            "data: {\"choices\":[{\"delta\":{\"content\":\"你\"},\"finish_reason\":null}]}\n\n",
            "data: {\"choices\":[{\"delta\":{\"content\":\"好\"},\"finish_reason\":null}]}\n\n",
            "data: {\"choices\":[{\"delta\":{},\"finish_reason\":\"stop\"}]}\n\n",
            "data: [DONE]\n\n"
        );
        let (addr, _) = 桩上游(sse.to_string(), "text/event-stream");
        let client = 桩客户端(addr);
        let mut deltas: Vec<String> = Vec::new();
        let out = rt
            .block_on(client.chat_rich_stream_opts(
                &msgs,
                &AiRequestOptions::default(),
                None,
                |d| deltas.push(d.to_string()),
            ))
            .expect("调用应成功");
        assert_eq!(out.text, "你好");
        assert_eq!(deltas, vec!["你".to_string(), "好".to_string()]);
        assert_eq!(out.tool_calls, None);
        assert_eq!(out.finish_reason.as_deref(), Some("stop"));
    }

    /// QA 276 + #13 复核：工具结果回喂的历史（assistant tool_calls +
    /// tool 结果消息）经客户端发给上游时形态不被改坏。
    #[test]
    fn 工具结果回喂形态保留() {
        let resp = r#"{"choices":[{"message":{"role":"assistant","content":"结果已收到"},"finish_reason":"stop"}]}"#;
        let (addr, captured) = 桩上游(resp.to_string(), "application/json");
        let client = 桩客户端(addr);
        let msgs = vec![
            RichMessage::text("user", "回声 hi"),
            RichMessage {
                role: "assistant".into(),
                content: None,
                tool_calls: Some(serde_json::json!([{
                    "id": "call_1", "type": "function",
                    "function": {"name": "echo", "arguments": "{\"text\":\"hi\"}"}
                }])),
                tool_call_id: None,
                reasoning_content: None,
                extra: serde_json::Map::new(),
            },
            RichMessage {
                role: "tool".into(),
                content: Some(serde_json::json!("hi")),
                tool_calls: None,
                tool_call_id: Some("call_1".into()),
                reasoning_content: None,
                extra: serde_json::Map::new(),
            },
        ];
        let rt = tokio::runtime::Runtime::new().unwrap();
        let out = rt
            .block_on(client.chat_rich_once_opts(&msgs, &echo工具声明(), None))
            .expect("调用应成功");
        assert_eq!(out.text, "结果已收到");
        let sent: serde_json::Value =
            serde_json::from_str(&captured.lock().unwrap()).expect("请求体应为 JSON");
        let sent_msgs = sent["messages"].as_array().unwrap();
        assert_eq!(sent_msgs[1]["tool_calls"][0]["id"], "call_1");
        assert!(sent_msgs[1]["content"].is_null());
        assert_eq!(sent_msgs[2]["role"], "tool");
        assert_eq!(sent_msgs[2]["tool_call_id"], "call_1");
        assert_eq!(sent_msgs[2]["content"], "hi");
    }

    const DSML块: &str = "<｜｜DSML｜｜tool_calls>\n<｜｜DSML｜｜invoke name=\"echo\">\n<｜｜DSML｜｜parameter name=\"text\" string=\"true\">hi</｜｜DSML｜｜parameter>\n<｜｜DSML｜｜parameter name=\"count\" string=\"false\">3</｜｜DSML｜｜parameter>\n</｜｜DSML｜｜invoke>\n</｜｜DSML｜｜tool_calls>";

    /// QA 276 DSML 解析：完整块翻成结构化调用，arguments 里字符串
    /// 参数保持字符串、JSON 参数（string="false"）解析嵌入。
    #[test]
    fn dsml完整块解析为结构化调用() {
        let (clean, calls) = parse_dsml_tool_calls(DSML块).expect("完整块应可解析");
        assert_eq!(clean.trim(), "");
        assert_eq!(calls[0]["type"], "function");
        assert_eq!(calls[0]["function"]["name"], "echo");
        let args: serde_json::Value =
            serde_json::from_str(calls[0]["function"]["arguments"].as_str().unwrap()).unwrap();
        assert_eq!(args["text"], "hi");
        assert_eq!(args["count"], 3);
        // string="true" 的值长得像 JSON 时也恒为字符串，不许变型
        let t = "<｜｜DSML｜｜tool_calls><｜｜DSML｜｜invoke name=\"echo\"><｜｜DSML｜｜parameter name=\"text\" string=\"true\">{\"a\":1}</｜｜DSML｜｜parameter></｜｜DSML｜｜invoke></｜｜DSML｜｜tool_calls>";
        let (_, calls) = parse_dsml_tool_calls(t).expect("应可解析");
        let args: serde_json::Value =
            serde_json::from_str(calls[0]["function"]["arguments"].as_str().unwrap()).unwrap();
        assert_eq!(args["text"], "{\"a\":1}");
    }

    /// QA 276 DSML 解析：真调用混在普通文字中间——块被剥离、前后
    /// 正文一字不丢；假标记（无闭合、语法残缺、正文偶然字样）一律
    /// 不命中、返回 None 让正文原样保留。
    #[test]
    fn dsml混排正文与假标记不误吞() {
        let text = format!("我先查一下。\n{DSML块}\n查完告诉你。");
        let (clean, calls) = parse_dsml_tool_calls(&text).expect("混排块应可解析");
        assert!(clean.contains("我先查一下。"), "前文应保留：{clean}");
        assert!(clean.contains("查完告诉你。"), "后文应保留：{clean}");
        assert!(!clean.contains("DSML"), "块应被剥离：{clean}");
        assert_eq!(calls[0]["function"]["name"], "echo");
        // 无闭合的半截块
        assert_eq!(
            parse_dsml_tool_calls("<｜｜DSML｜｜tool_calls><｜｜DSML｜｜invoke name=\"echo\">"),
            None
        );
        // 语法残缺（invoke 无 name）
        assert_eq!(
            parse_dsml_tool_calls(
                "<｜｜DSML｜｜tool_calls><｜｜DSML｜｜invoke></｜｜DSML｜｜invoke></｜｜DSML｜｜tool_calls>"
            ),
            None
        );
        // 正文里偶然出现 DSML 字样（不是块起始）
        assert_eq!(
            parse_dsml_tool_calls("文档里写到 <｜｜DSML｜｜invoke 的用法，仅此而已"),
            None
        );
        // 坏 JSON 参数（string="false"）整块判失败
        assert_eq!(
            parse_dsml_tool_calls(
                "<｜｜DSML｜｜tool_calls><｜｜DSML｜｜invoke name=\"echo\"><｜｜DSML｜｜parameter name=\"n\" string=\"false\">{坏}</｜｜DSML｜｜parameter></｜｜DSML｜｜invoke></｜｜DSML｜｜tool_calls>"
            ),
            None
        );
    }

    /// QA 276 DSML 流式过滤：块被任意切口切碎逐片喂入，最终必须
    /// 提取成功且外发文本不含任何标记残留；假标记逐片喂入则原样外发。
    #[test]
    fn dsml流式过滤跨片切分() {
        let full = format!("先说明。{DSML块}后说明。");
        let bytes = full.as_bytes();
        // 在每个字节切口处分两片喂入（切口可落在多字节字符中间——
        // 用 char 边界切：按字符逐个喂是更严苛的等价场景）
        let mut f = DsmlStreamFilter::new();
        let mut out = String::new();
        for ch in full.chars() {
            out.push_str(&f.push(&ch.to_string()));
        }
        let (rest, calls) = f.finish(false);
        out.push_str(&rest);
        assert_eq!(out, "先说明。后说明。");
        let calls = calls.expect("跨片应提取成功");
        assert_eq!(calls[0]["function"]["name"], "echo");
        // 两片切分（切点落在块中间）
        let mid = full.char_indices().nth(20).map(|(i, _)| i).unwrap_or(0);
        let _ = bytes;
        let mut f = DsmlStreamFilter::new();
        let mut out = f.push(&full[..mid]);
        out.push_str(&f.push(&full[mid..]));
        let (rest, calls) = f.finish(false);
        out.push_str(&rest);
        assert_eq!(out, "先说明。后说明。");
        assert!(calls.is_some());
        // 假标记：半截块直到流结束也不成立 → 原样外发、一字不吞
        let fake = "看这段 <｜｜DSML｜｜tool_calls><｜｜DSML｜｜invoke name=\"x\"> 没下文了";
        let mut f = DsmlStreamFilter::new();
        let mut out = String::new();
        for ch in fake.chars() {
            out.push_str(&f.push(&ch.to_string()));
        }
        let (rest, calls) = f.finish(false);
        out.push_str(&rest);
        assert_eq!(out, fake);
        assert_eq!(calls, None);
    }

    /// 评审 QA 276 #1 回归：tool_calls 关键词后夹了任意文本再到 '>'
    /// 不算合法开标签——不许把夹的文本连同后面的块一起误吞。
    #[test]
    fn dsml开标签后夹文本不算块() {
        let t = format!("<｜｜DSML｜｜tool_calls 任意文本 >{DSML块}");
        // 前一个假起始不成立；后面紧跟的真块仍可被找到并提取，
        // 假起始与「任意文本」作为正文保留
        let (clean, calls) = parse_dsml_tool_calls(&t).expect("后面的真块应可解析");
        assert!(clean.contains("任意文本"), "夹的文本应保留：{clean}");
        assert_eq!(calls[0]["function"]["name"], "echo");
        // 只有假起始、没有真块时：不命中、正文原样
        let only_fake = "<｜｜DSML｜｜tool_calls foo > 一些话";
        assert_eq!(parse_dsml_tool_calls(only_fake), None);
    }

    /// 评审 QA 276 #2 回归：流式里结构化调用随后到达时，先前扣住的
    /// DSML 形正文必须原样放行（release / finish(true) 两条路都不丢字）。
    #[test]
    fn dsml过滤结构化到达时放行正文() {
        // release 路径：块被扣住后放行，放行内容与原文逐字一致、其后直通
        let mut f = DsmlStreamFilter::new();
        let mut out = f.push(&format!("前文。{DSML块}"));
        assert_eq!(out, "前文。");
        let released = f.release();
        assert_eq!(released, DSML块);
        out.push_str(&released);
        out.push_str(&f.push("后文。"));
        let (rest, calls) = f.finish(true);
        out.push_str(&rest);
        assert_eq!(out, format!("前文。{DSML块}后文。"));
        assert_eq!(calls, None);
        // finish(true) 路径（未及 release 直接收尾）：扣住段原样放行
        let mut f = DsmlStreamFilter::new();
        let _ = f.push(DSML块);
        let (rest, calls) = f.finish(true);
        assert_eq!(rest, DSML块);
        assert_eq!(calls, None);
    }

    /// QA 276 DSML 门控：没带 tools 时绝不启用（正文原样）；已有
    /// 结构化 tool_calls 时不重复提取。
    #[test]
    fn dsml兜底门控() {
        let (text, calls, fr) = apply_dsml_fallback(DSML块.to_string(), None, None, false);
        assert_eq!(text, DSML块);
        assert_eq!(calls, None);
        assert_eq!(fr, None);
        let existing = serde_json::json!([{"id": "c"}]);
        let (text, calls, _) =
            apply_dsml_fallback(DSML块.to_string(), Some(existing.clone()), None, true);
        assert_eq!(text, DSML块);
        assert_eq!(calls, Some(existing));
        // 启用且命中：结束原因由 stop 修正为 tool_calls
        let (_, calls, fr) =
            apply_dsml_fallback(DSML块.to_string(), None, Some("stop".to_string()), true);
        assert!(calls.is_some());
        assert_eq!(fr.as_deref(), Some("tool_calls"));
    }

    /// 真 DeepSeek 验活（QA 276，默认忽略、手动跑）：经新管线带 echo
    /// 工具调真 API——非流式/流式都须带回结构化 tool_calls，再把工具
    /// 结果回喂、须得到正文续答（完整闭环）。密钥从环境变量
    /// DEEPSEEK_API_KEY 读（可以是保险库 hsurr 令牌，代理侧换真钥），
    /// 本测试不打印任何凭据。
    #[test]
    #[ignore]
    fn 真deepseek工具调用闭环() {
        let key = std::env::var("DEEPSEEK_API_KEY").expect("需 DEEPSEEK_API_KEY 环境变量");
        // 沙箱出口须走代理而 reqwest 不读环境代理时，可经 DEEPSEEK_BASE_URL
        // 指向本机中继（中继再走代理调真 API）；缺省即官方地址。
        let base_url = std::env::var("DEEPSEEK_BASE_URL")
            .unwrap_or_else(|_| "https://api.deepseek.com".into());
        let client = AiClient::new(AiConfig {
            base_url,
            api_key: key,
            model: "deepseek-chat".into(),
            ..Default::default()
        });
        let opts = echo工具声明();
        let msgs = vec![RichMessage::text(
            "user",
            "请调用 echo 工具，参数 text 设为 验活成功",
        )];
        let rt = tokio::runtime::Runtime::new().unwrap();
        // 非流式
        let out = rt
            .block_on(client.chat_rich_once_opts(&msgs, &opts, None))
            .expect("真 API 非流式调用应成功");
        let calls = out.tool_calls.expect("真 API 应返回结构化 tool_calls");
        assert_eq!(calls[0]["function"]["name"], "echo");
        assert_eq!(out.finish_reason.as_deref(), Some("tool_calls"));
        let call_id = calls[0]["id"].as_str().unwrap().to_string();
        assert!(
            calls[0]["function"]["arguments"]
                .as_str()
                .unwrap()
                .contains("验活成功"),
            "arguments 应含指定文本"
        );
        // 流式
        let out = rt
            .block_on(client.chat_rich_stream_opts(&msgs, &opts, None, |_| {}))
            .expect("真 API 流式调用应成功");
        let scalls = out.tool_calls.expect("真 API 流式应返回结构化 tool_calls");
        assert_eq!(scalls[0]["function"]["name"], "echo");
        assert_eq!(out.finish_reason.as_deref(), Some("tool_calls"));
        // 回喂工具结果 → 续答（#13 下半场 + 本轮上半场闭环）
        let mut history = msgs.clone();
        history.push(RichMessage {
            role: "assistant".into(),
            content: None,
            tool_calls: Some(calls),
            tool_call_id: None,
            reasoning_content: None,
            extra: serde_json::Map::new(),
        });
        history.push(RichMessage {
            role: "tool".into(),
            content: Some(serde_json::json!("验活成功")),
            tool_calls: None,
            tool_call_id: Some(call_id),
            reasoning_content: None,
            extra: serde_json::Map::new(),
        });
        let out = rt
            .block_on(client.chat_rich_once_opts(&history, &opts, None))
            .expect("回喂续答应成功");
        assert!(!out.text.is_empty(), "续答正文不应为空");
    }

    /// QA 276 DSML 端到端（非流式）：桩上游只回纯文本 DSML，
    /// 带 tools 的请求经客户端兜底翻成结构化 tool_calls。
    #[test]
    fn 非流式dsml文本翻成结构化调用() {
        let resp_body = serde_json::json!({
            "choices": [{
                "message": {"role": "assistant", "content": DSML块},
                "finish_reason": "stop"
            }]
        });
        let (addr, _) = 桩上游(resp_body.to_string(), "application/json");
        let client = 桩客户端(addr);
        let msgs = vec![RichMessage::text("user", "回声 hi")];
        let rt = tokio::runtime::Runtime::new().unwrap();
        let out = rt
            .block_on(client.chat_rich_once_opts(&msgs, &echo工具声明(), None))
            .expect("调用应成功");
        assert_eq!(out.text.trim(), "");
        assert_eq!(out.finish_reason.as_deref(), Some("tool_calls"));
        let calls = out.tool_calls.expect("DSML 应被翻成 tool_calls");
        assert_eq!(calls[0]["function"]["name"], "echo");
        // 不带 tools 的同一回复：兜底不启用、原文原样
        let (addr, _) = 桩上游(resp_body.to_string(), "application/json");
        let client = 桩客户端(addr);
        let out = rt
            .block_on(client.chat_rich_once_opts(&msgs, &AiRequestOptions::default(), None))
            .expect("调用应成功");
        assert_eq!(out.text, DSML块);
        assert_eq!(out.tool_calls, None);
    }

    /// QA 276 DSML 端到端（流式）：DSML 块被切成多条 SSE 增量
    /// （切点落在标记中间），出口正文不得漏半截标记、调用须完整。
    #[test]
    fn 流式dsml分片不漏标记() {
        fn sse行(delta: serde_json::Value) -> String {
            format!(
                "data: {}\n\n",
                serde_json::json!({"choices": [{"delta": delta, "finish_reason": null}]})
            )
        }
        let mut body = String::new();
        body.push_str(&sse行(serde_json::json!({"content": "好的，"})));
        body.push_str(&sse行(serde_json::json!({"content": "<｜｜DS"})));
        body.push_str(&sse行(serde_json::json!({"content": "ML｜｜tool_calls>\n<｜｜DSML｜｜invoke name=\"echo\">\n<｜｜DSML｜｜parameter name=\"text\" string=\"true\">h"})));
        body.push_str(&sse行(serde_json::json!({"content": "i</｜｜DSML｜｜parameter>\n</｜｜DSML｜｜invoke>\n</｜｜DSML｜｜tool_calls>"})));
        body.push_str(&sse行(serde_json::json!({"content": "完成。"})));
        body.push_str("data: {\"choices\":[{\"delta\":{},\"finish_reason\":\"stop\"}]}\n\n");
        body.push_str("data: [DONE]\n\n");
        let (addr, _) = 桩上游(body, "text/event-stream");
        let client = 桩客户端(addr);
        let msgs = vec![RichMessage::text("user", "回声 hi")];
        let rt = tokio::runtime::Runtime::new().unwrap();
        let mut deltas: Vec<String> = Vec::new();
        let out = rt
            .block_on(
                client.chat_rich_stream_opts(&msgs, &echo工具声明(), None, |d| {
                    deltas.push(d.to_string())
                }),
            )
            .expect("调用应成功");
        assert_eq!(out.text, "好的，完成。");
        assert!(
            !deltas.join("").contains("DSML"),
            "外发增量不得含标记残留：{deltas:?}"
        );
        assert_eq!(out.finish_reason.as_deref(), Some("tool_calls"));
        let calls = out.tool_calls.expect("DSML 应被翻成 tool_calls");
        assert_eq!(calls[0]["function"]["name"], "echo");
        let args: serde_json::Value =
            serde_json::from_str(calls[0]["function"]["arguments"].as_str().unwrap()).unwrap();
        assert_eq!(args["text"], "hi");
    }

    #[test]
    fn 请求体带可选参数与系统提示词() {
        let cfg = AiConfig {
            base_url: "http://x/v1".into(),
            api_key: "k".into(),
            model: "m".into(),
            temperature: Some(0.7),
            max_tokens: Some(512),
            system_prompt: "你是助手".into(),
            ..Default::default()
        };
        let msgs = vec![ChatMessage {
            role: "user".into(),
            content: "hi".into(),
        }];
        let body = cfg.build_body(&msgs, true);
        assert!((body["temperature"].as_f64().unwrap() - 0.7).abs() < 0.001);
        assert_eq!(body["max_tokens"], 512);
        assert_eq!(body["messages"][0]["role"], "system");
        assert_eq!(body["messages"][1]["content"], "hi");
        // 未设置的可选参数不出现在请求体里
        let plain = AiConfig::default().build_body(&msgs, false);
        assert!(plain.get("temperature").is_none());
        assert!(plain.get("max_tokens").is_none());
        assert_eq!(plain["messages"].as_array().unwrap().len(), 1);
    }

    #[test]
    fn 思考开关只给deepseek接口带参数() {
        let msgs = vec![ChatMessage {
            role: "user".into(),
            content: "hi".into(),
        }];
        let opts = AiRequestOptions {
            thinking: Some(true),
            ..Default::default()
        };
        // DeepSeek 地址：带 thinking enabled，且如实报告已生效
        let ds = AiConfig {
            base_url: "https://api.deepseek.com".into(),
            api_key: "k".into(),
            model: "deepseek-chat".into(),
            ..Default::default()
        };
        let (body, applied) = ds.build_body_opts(&msgs, true, &opts);
        assert!(applied);
        assert_eq!(body["thinking"]["type"], "enabled");
        // 关：disabled
        let off = AiRequestOptions {
            thinking: Some(false),
            ..Default::default()
        };
        let (body, applied) = ds.build_body_opts(&msgs, true, &off);
        assert!(applied);
        assert_eq!(body["thinking"]["type"], "disabled");
        // 其他接口：不带参数、如实报告未生效
        let other = AiConfig {
            base_url: "https://api.openai.com/v1".into(),
            api_key: "k".into(),
            model: "gpt-4o-mini".into(),
            ..Default::default()
        };
        let (body, applied) = other.build_body_opts(&msgs, true, &opts);
        assert!(!applied);
        assert!(body.get("thinking").is_none());
        // 不指定（None）：谁都不带
        let (body, applied) = ds.build_body_opts(&msgs, true, &AiRequestOptions::default());
        assert!(!applied);
        assert!(body.get("thinking").is_none());
    }

    #[test]
    fn 请求级参数覆盖配置级() {
        let cfg = AiConfig {
            base_url: "http://x/v1".into(),
            api_key: "k".into(),
            model: "m".into(),
            temperature: Some(0.7),
            max_tokens: Some(512),
            ..Default::default()
        };
        let msgs = vec![ChatMessage {
            role: "user".into(),
            content: "hi".into(),
        }];
        let opts = AiRequestOptions {
            temperature: Some(0.2),
            top_p: Some(0.9),
            ..Default::default()
        };
        let (body, _) = cfg.build_body_opts(&msgs, false, &opts);
        assert!((body["temperature"].as_f64().unwrap() - 0.2).abs() < 0.001);
        assert_eq!(body["max_tokens"], 512); // 没覆盖的仍用配置
        assert!((body["top_p"].as_f64().unwrap() - 0.9).abs() < 0.001);
    }

    #[test]
    fn 未配置时报错文案() {
        let c = AiClient::new(AiConfig {
            base_url: String::new(),
            api_key: String::new(),
            model: String::new(),
            ..Default::default()
        });
        let rt = tokio::runtime::Runtime::new().unwrap();
        let err = rt.block_on(c.chat_once(&[])).unwrap_err();
        assert!(matches!(err, AiError::NotConfigured));
        assert!(err.to_string().contains("尚未配置"));
    }

    #[test]
    fn 规范化修掉上游硬拒的消息形态() {
        // #13 真接口实测的拒收形态：assistant content=null 无 tool_calls、
        // tool 失去前置 tool_calls——规范化后都必须变成可达形态。
        let msgs = vec![
            RichMessage::text("user", "看代码"),
            RichMessage {
                role: "assistant".into(),
                content: None,
                tool_calls: None,
                tool_call_id: None,
                reasoning_content: None,
                extra: serde_json::Map::new(),
            },
            RichMessage {
                role: "tool".into(),
                content: Some(serde_json::json!("文件内容")),
                tool_calls: None,
                tool_call_id: Some("call_9".into()),
                reasoning_content: None,
                extra: serde_json::Map::new(),
            },
            RichMessage::text("user", "继续"),
        ];
        let out = normalize_messages(&msgs);
        assert_eq!(out[1]["content"], ""); // null → 空串（实测可过）
        assert_eq!(out[2]["role"], "user"); // 孤儿 tool 降级
        assert_eq!(out[2]["content"], "文件内容");
    }

    #[test]
    fn 规范化保留合法tool配对() {
        let msgs = vec![
            RichMessage {
                role: "assistant".into(),
                content: None,
                tool_calls: Some(serde_json::json!([{
                    "id": "call_1", "type": "function",
                    "function": {"name": "read", "arguments": "{}"}
                }])),
                tool_call_id: None,
                reasoning_content: None,
                extra: serde_json::Map::new(),
            },
            RichMessage {
                role: "tool".into(),
                content: Some(serde_json::json!("内容")),
                tool_calls: None,
                tool_call_id: Some("call_1".into()),
                reasoning_content: None,
                extra: serde_json::Map::new(),
            },
        ];
        let out = normalize_messages(&msgs);
        assert!(out[0]["content"].is_null()); // 带 tool_calls 时 null 合法、原样
        assert!(out[0].get("tool_calls").is_some());
        assert_eq!(out[1]["role"], "tool");
        assert_eq!(out[1]["tool_call_id"], "call_1");
    }

    /// QA 282（A8）：分段数组 content 原样透传——旧版在此压平为
    /// 纯文本、图片段被静默丢弃；新口径下数组逐段保留，上游若拒
    /// 图片段会以错误原文回调用方（A3），不许网关私自吞段。
    #[test]
    fn 规范化分段数组原样透传() {
        let parts = serde_json::json!([
            {"type": "text", "text": "前"},
            {"type": "image_url", "image_url": {"url": "data:..."}},
            {"type": "text", "text": "后"}
        ]);
        let msgs = vec![RichMessage {
            role: "user".into(),
            content: Some(parts.clone()),
            tool_calls: None,
            tool_call_id: None,
            reasoning_content: None,
            extra: serde_json::Map::new(),
        }];
        let out = normalize_messages(&msgs);
        assert_eq!(out[0]["content"], parts);
    }

    /// QA 282（A8）：扩展字段与未知 role 原样透传——name 等字段经
    /// extra 底稿带出，未知 role 不再被压成 user；孤儿 tool 降级时
    /// tool_call_id 被摘除（对 user 无意义、可能触发上游校验）。
    #[test]
    fn 规范化保留扩展字段与未知role() {
        let mut extra = serde_json::Map::new();
        extra.insert("name".to_string(), serde_json::json!("worker-1"));
        let msgs = vec![
            RichMessage {
                role: "user".into(),
                content: Some(serde_json::json!("在吗")),
                tool_calls: None,
                tool_call_id: None,
                reasoning_content: None,
                extra,
            },
            RichMessage {
                role: "developer".into(),
                content: Some(serde_json::json!("内部指令")),
                tool_calls: None,
                tool_call_id: None,
                reasoning_content: None,
                extra: serde_json::Map::new(),
            },
            RichMessage {
                role: "tool".into(),
                content: Some(serde_json::json!("孤儿结果")),
                tool_calls: None,
                tool_call_id: Some("call_x".into()),
                reasoning_content: None,
                extra: serde_json::Map::new(),
            },
        ];
        let out = normalize_messages(&msgs);
        assert_eq!(out[0]["name"], "worker-1");
        assert_eq!(out[1]["role"], "developer");
        assert_eq!(out[2]["role"], "user");
        assert!(out[2].get("tool_call_id").is_none());
        assert_eq!(out[2]["content"], "孤儿结果");
    }

    /// QA 282（A5）：usage 出口以底稿为底——DeepSeek 的 miss、
    /// OpenAI 的 reasoning_tokens 等 details 子字段随底稿原样
    /// 透传，标准三项与 cached_tokens 标准出口字段覆写补齐，
    /// 底稿没有的字段绝不出现。
    #[test]
    fn 用量底稿全透传() {
        let raw = serde_json::json!({
            "prompt_tokens": 100, "completion_tokens": 30, "total_tokens": 130,
            "prompt_cache_hit_tokens": 88, "prompt_cache_miss_tokens": 12,
            "completion_tokens_details": {"reasoning_tokens": 25, "accepted_prediction_tokens": 3},
            "prompt_tokens_details": {"audio_tokens": 2}
        });
        let u = AiUsage::parse(&raw).expect("应解析");
        let j = u.to_json();
        assert_eq!(j["prompt_cache_hit_tokens"], 88);
        assert_eq!(j["prompt_cache_miss_tokens"], 12);
        assert_eq!(j["completion_tokens_details"]["reasoning_tokens"], 25);
        assert_eq!(
            j["completion_tokens_details"]["accepted_prediction_tokens"],
            3
        );
        assert_eq!(j["prompt_tokens_details"]["audio_tokens"], 2);
        // 缓存命中补齐 OpenAI 标准出口字段（与底稿子字段共存）
        assert_eq!(j["prompt_tokens_details"]["cached_tokens"], 88);
        // 无底稿的手工值：退回标准形态，不合成 details
        let u = AiUsage {
            prompt_tokens: 1,
            completion_tokens: 2,
            total_tokens: 3,
            cached_tokens: None,
            raw: None,
        };
        let j = u.to_json();
        assert!(j.get("prompt_tokens_details").is_none());
        assert!(j.get("completion_tokens_details").is_none());
    }

    /// QA 282（A1/A6）：请求体以调用方底稿为底——长尾参数全透传、
    /// max_completion_tokens 在场时不按配置另补（DeepSeek 接口镜像
    /// 为 max_tokens 才真生效、非 DeepSeek 接口不镜像）、
    /// stream_options 只合并 include_usage、底稿 thinking 原样带上。
    #[test]
    fn 请求体底稿全透传() {
        let cfg = AiConfig {
            base_url: "https://api.deepseek.com".into(),
            api_key: "k".into(),
            model: "deepseek-chat".into(),
            max_tokens: Some(999),
            ..Default::default()
        };
        let msgs = vec![RichMessage::text("user", "在吗")];
        let passthrough = serde_json::json!({
            "stop": ["。"], "response_format": {"type": "json_object"},
            "seed": 42, "logit_bias": {"123": -5}, "frequency_penalty": 0.5,
            "presence_penalty": 0.25, "logprobs": true, "n": 1, "user": "u-1",
            "max_completion_tokens": 777,
            "stream_options": {"custom_flag": true},
            "thinking": {"type": "enabled"}
        });
        let opts = AiRequestOptions {
            passthrough: Some(passthrough),
            ..Default::default()
        };
        let (body, applied) = cfg.build_body_rich(&msgs, true, &opts);
        assert_eq!(body["stop"], serde_json::json!(["。"]));
        assert_eq!(body["response_format"]["type"], "json_object");
        assert_eq!(body["seed"], 42);
        assert_eq!(body["logit_bias"]["123"], -5);
        assert_eq!(body["frequency_penalty"], 0.5);
        assert_eq!(body["presence_penalty"], 0.25);
        assert_eq!(body["logprobs"], true);
        assert_eq!(body["n"], 1);
        assert_eq!(body["user"], "u-1");
        // max_completion_tokens 在场：配置的 999 不许硬塞进来；但本
        // 配置是 DeepSeek 接口，要把 777 镜像到 max_tokens 才真生效
        assert_eq!(body["max_completion_tokens"], 777);
        assert_eq!(body["max_tokens"], 777);
        // stream_options：调用方子字段保留、include_usage 被合并覆写
        assert_eq!(body["stream_options"]["custom_flag"], true);
        assert_eq!(body["stream_options"]["include_usage"], true);
        // 底稿 thinking 原样透传且如实回报已生效（A6）
        assert_eq!(body["thinking"]["type"], "enabled");
        assert!(applied);
        // 非 DeepSeek 接口不镜像：原生认 max_completion_tokens
        let cfg_oai = AiConfig {
            base_url: "https://api.openai.com/v1".into(),
            model: "gpt-x".into(),
            ..Default::default()
        };
        let (body, _) = cfg_oai.build_body_rich(&msgs, false, &opts);
        assert_eq!(body["max_completion_tokens"], 777);
        assert!(body.get("max_tokens").is_none());
        // 底稿没给长度上限时才按配置补 max_tokens
        let opts = AiRequestOptions {
            passthrough: Some(serde_json::json!({"seed": 1})),
            ..Default::default()
        };
        let (body, _) = cfg.build_body_rich(&msgs, false, &opts);
        assert_eq!(body["max_tokens"], 999);
        assert_eq!(body["seed"], 1);
    }

    /// QA 282（A2/A7）：富解析要同时拿出思考增量与响应元信息。
    #[test]
    fn sse富解析提取思考与元信息() {
        let line = r#"data: {"id":"chatcmpl-9","model":"deepseek-chat","system_fingerprint":"fp_1","choices":[{"delta":{"reasoning_content":"想一想","content":"答"},"finish_reason":null}]}"#;
        let d = parse_sse_rich_delta(line).unwrap();
        assert_eq!(d.reasoning.as_deref(), Some("想一想"));
        assert_eq!(d.content.as_deref(), Some("答"));
        assert_eq!(d.id.as_deref(), Some("chatcmpl-9"));
        assert_eq!(d.model.as_deref(), Some("deepseek-chat"));
        assert_eq!(d.system_fingerprint.as_deref(), Some("fp_1"));
    }

    /// 带状态码的桩上游（QA 282 错误透传测试用）：可附额外响应头。
    fn 桩上游状态(
        状态行: &str,
        响应正文: String,
        额外头: &str,
    ) -> (String, std::sync::Arc<std::sync::Mutex<String>>) {
        use std::io::{Read, Write};
        let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let port = listener.local_addr().unwrap().port();
        let captured = std::sync::Arc::new(std::sync::Mutex::new(String::new()));
        let status = 状态行.to_string();
        let extra = 额外头.to_string();
        std::thread::spawn(move || {
            let Ok((mut sock, _)) = listener.accept() else {
                return;
            };
            let mut buf: Vec<u8> = Vec::new();
            let mut tmp = [0u8; 4096];
            loop {
                let n = sock.read(&mut tmp).unwrap_or(0);
                if n == 0 {
                    break;
                }
                buf.extend_from_slice(&tmp[..n]);
                if buf.windows(4).any(|w| w == b"\r\n\r\n") && n < tmp.len() {
                    break;
                }
            }
            let resp = format!(
                "HTTP/1.1 {status}\r\ncontent-type: application/json\r\ncontent-length: {}\r\n{extra}connection: close\r\n\r\n{响应正文}",
                响应正文.len()
            );
            let _ = sock.write_all(resp.as_bytes());
            let _ = sock.flush();
        });
        (format!("http://127.0.0.1:{port}"), captured)
    }

    /// QA 282（A3）：401 的状态码与错误正文（含 code）必须原样
    /// 到达错误值里，不许只剩分类文案；429 的 Retry-After 同理。
    #[test]
    fn 上游错误原样带回() {
        let body = r#"{"error":{"message":"Authentication Fails, Your api key is invalid","type":"authentication_error","param":null,"code":"invalid_request_error"}}"#;
        let (addr, _) = 桩上游状态("401 Unauthorized", body.to_string(), "");
        let client = 桩客户端(addr);
        let msgs = vec![RichMessage::text("user", "在吗")];
        let rt = tokio::runtime::Runtime::new().unwrap();
        let err = rt
            .block_on(client.chat_rich_once_opts(&msgs, &AiRequestOptions::default(), None))
            .expect_err("401 应以错误收尾");
        match err {
            AiError::UpstreamRaw {
                status,
                body: b,
                retry_after,
            } => {
                assert_eq!(status, 401);
                assert_eq!(b, body);
                assert_eq!(retry_after, None);
            }
            other => panic!("应为 UpstreamRaw，实际：{other}"),
        }
        // 429 + Retry-After
        let body = r#"{"error":{"message":"Rate limit reached","type":"rate_limit_error","code":"rate_limited"}}"#;
        let (addr, _) = 桩上游状态(
            "429 Too Many Requests",
            body.to_string(),
            "retry-after: 17\r\n",
        );
        let client = 桩客户端(addr);
        let err = rt
            .block_on(client.chat_rich_once_opts(&msgs, &AiRequestOptions::default(), None))
            .expect_err("429 应以错误收尾");
        match err {
            AiError::UpstreamRaw {
                status,
                body: b,
                retry_after,
            } => {
                assert_eq!(status, 429);
                assert_eq!(b, body);
                assert_eq!(retry_after.as_deref(), Some("17"));
            }
            other => panic!("应为 UpstreamRaw，实际：{other}"),
        }
    }

    /// QA 282（A2/A7）：非流式响应里的思考正文与元信息必须带回。
    #[test]
    fn 非流式带回思考与元信息() {
        let resp = r#"{"id":"chatcmpl-x1","model":"deepseek-reasoner","system_fingerprint":"fp_9","choices":[{"message":{"role":"assistant","content":"答案","reasoning_content":"推导过程"},"finish_reason":"stop"}],"usage":{"prompt_tokens":10,"completion_tokens":5,"total_tokens":15}}"#;
        let (addr, _) = 桩上游(resp.to_string(), "application/json");
        let client = 桩客户端(addr);
        let msgs = vec![RichMessage::text("user", "1+1")];
        let rt = tokio::runtime::Runtime::new().unwrap();
        let out = rt
            .block_on(client.chat_rich_once_opts(&msgs, &AiRequestOptions::default(), None))
            .expect("调用应成功");
        assert_eq!(out.text, "答案");
        assert_eq!(out.reasoning, "推导过程");
        assert_eq!(out.id.as_deref(), Some("chatcmpl-x1"));
        assert_eq!(out.model.as_deref(), Some("deepseek-reasoner"));
        assert_eq!(out.system_fingerprint.as_deref(), Some("fp_9"));
    }

    /// QA 282（A2/A7）：流式事件版——思考增量、工具分片逐片外发、
    /// Meta 先于内容到达；结果里的思考全文与拼装调用与旧口径一致。
    #[test]
    fn 流式事件版逐片外发() {
        let sse = concat!(
            "data: {\"id\":\"chatcmpl-e1\",\"model\":\"m-x\",\"choices\":[{\"delta\":{\"reasoning_content\":\"思\"},\"finish_reason\":null}]}\n\n",
            "data: {\"id\":\"chatcmpl-e1\",\"model\":\"m-x\",\"choices\":[{\"delta\":{\"reasoning_content\":\"考\",\"tool_calls\":[{\"index\":0,\"id\":\"call_1\",\"type\":\"function\",\"function\":{\"name\":\"echo\",\"arguments\":\"\"}}]},\"finish_reason\":null}]}\n\n",
            "data: {\"id\":\"chatcmpl-e1\",\"model\":\"m-x\",\"choices\":[{\"delta\":{\"tool_calls\":[{\"index\":0,\"function\":{\"arguments\":\"{}\"}}]},\"finish_reason\":null}]}\n\n",
            "data: {\"id\":\"chatcmpl-e1\",\"model\":\"m-x\",\"choices\":[{\"delta\":{},\"finish_reason\":\"tool_calls\"}]}\n\n",
            "data: [DONE]\n\n"
        );
        let (addr, _) = 桩上游(sse.to_string(), "text/event-stream");
        let client = 桩客户端(addr);
        let msgs = vec![RichMessage::text("user", "回声")];
        let rt = tokio::runtime::Runtime::new().unwrap();
        let mut events: Vec<RichStreamEvent> = Vec::new();
        let out = rt
            .block_on(
                client
                    .chat_rich_stream_events(&msgs, &echo工具声明(), None, |e| events.push(e)),
            )
            .expect("调用应成功");
        // Meta 先于一切内容事件
        assert!(matches!(events.first(), Some(RichStreamEvent::Meta { .. })));
        let reasoning: String = events
            .iter()
            .filter_map(|e| match e {
                RichStreamEvent::Reasoning(r) => Some(r.clone()),
                _ => None,
            })
            .collect();
        assert_eq!(reasoning, "思考");
        let frags = events
            .iter()
            .filter(|e| matches!(e, RichStreamEvent::ToolCallFragment(_)))
            .count();
        assert_eq!(frags, 2, "工具分片应逐片外发（两片）");
        assert_eq!(out.reasoning, "思考");
        assert_eq!(out.id.as_deref(), Some("chatcmpl-e1"));
        assert_eq!(out.model.as_deref(), Some("m-x"));
        let calls = out.tool_calls.expect("应拼装出工具调用");
        assert_eq!(calls[0]["function"]["name"], "echo");
        assert_eq!(calls[0]["function"]["arguments"], "{}");
        assert_eq!(out.finish_reason.as_deref(), Some("tool_calls"));
    }

    /// #4 回归：多字节汉字在任意字节切口被劈开时，增量解码必须拼回
    /// 原文，全文不许出现替换符（旧 lossy 逐块解码在此必出 □□）。
    #[test]
    fn 增量解码任意切口不丢字() {
        let text = "一句话总结：蓝牙直连，不需要网络，也能聊天传文件。";
        let bytes = text.as_bytes();
        for cut in 0..=bytes.len() {
            let mut dec = Utf8StreamDecoder::new();
            let mut out = dec.push(&bytes[..cut]);
            out.push_str(&dec.push(&bytes[cut..]));
            out.push_str(&dec.finish());
            assert_eq!(out, text, "切口 {cut} 处解码不一致");
            assert!(!out.contains('\u{FFFD}'), "切口 {cut} 出现替换符");
        }
        // 逐字节喂入（最坏切法）
        let mut dec = Utf8StreamDecoder::new();
        let mut out = String::new();
        for b in bytes {
            out.push_str(&dec.push(&[*b]));
        }
        out.push_str(&dec.finish());
        assert_eq!(out, text);
    }

    /// 增量解码：真非法字节只替换它自己，不连累后续合法文本。
    #[test]
    fn 增量解码非法字节只替换自身() {
        let mut dec = Utf8StreamDecoder::new();
        let mut out = dec.push(&[0xE4, 0xB8, 0x80, 0xFF, 0x61]);
        out.push_str(&dec.finish());
        assert_eq!(out, "一\u{FFFD}a");
    }

    /// P2-3 回归：替换 unsafe 解码后，合法前缀 + 尾部未完
    /// 序列、合法前缀 + 中间非法字节、多非法字节夹合法文本三种
    /// 情形必须与替换前逐字节一致，且不 panic、不丢字。
    #[test]
    fn p2_3_解码器合法前缀与非法字节组合() {
        // 合法前缀（多字节汉字）+ 尾部未完序列：首块只出前缀，
        // 补齐后拼回原文（走 valid > 0 + error_len None 分支）。
        let mut dec = Utf8StreamDecoder::new();
        let mut out = dec.push("你好".as_bytes());
        out.push_str(&dec.push(&[0xE4, 0xB8]));
        assert_eq!(out, "你好");
        out.push_str(&dec.push(&[0x96]));
        out.push_str(&dec.push("！".as_bytes()));
        out.push_str(&dec.finish());
        assert_eq!(out, "你好世！");

        // 合法前缀 + 中间非法字节 + 后续合法文本（走 valid > 0 +
        // error_len Some 分支，循环内再进一次同一分支）。
        let mut dec = Utf8StreamDecoder::new();
        let mut out = dec.push("你好".as_bytes());
        out.push_str(&dec.push(&[0xFF]));
        out.push_str(&dec.push("世界".as_bytes()));
        out.push_str(&dec.finish());
        assert_eq!(out, "你好\u{FFFD}世界");

        // 多非法字节夹合法文本：每个非法字节各得一个替换符，
        // 合法文本一段不少（同一 push 内多次进 valid > 0 分支）。
        let mut dec = Utf8StreamDecoder::new();
        let out = dec.push(b"a\xFFb\xFE\x80c");
        assert_eq!(out, "a\u{FFFD}b\u{FFFD}\u{FFFD}c");
    }

    // ---- QA 283 编码/边界专项：多字节文本在任意字节切口不许出乱码 ----

    /// QA 283 切分桩上游：收一次请求后，把响应正文在指定字节切口
    /// 分两段写出（段间停 2ms，逼网络层按两片交付）。逐偏移循环
    /// 调用即等价于「上游字节流在每一个字节偏移处被切成两片」。
    fn qa283切分桩(正文: Vec<u8>, 内容类型: &str, 切口: usize) -> String {
        use std::io::{Read, Write};
        let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let port = listener.local_addr().unwrap().port();
        let ctype = 内容类型.to_string();
        std::thread::spawn(move || {
            let Ok((mut sock, _)) = listener.accept() else {
                return;
            };
            let _ = sock.set_nodelay(true);
            // 读全请求（头 + 按 content-length 的体），免得关连接时 RST 吞响应
            let mut buf: Vec<u8> = Vec::new();
            let mut tmp = [0u8; 4096];
            let mut header_end: Option<usize> = None;
            let mut content_length = 0usize;
            loop {
                let n = sock.read(&mut tmp).unwrap_or(0);
                if n == 0 {
                    break;
                }
                buf.extend_from_slice(&tmp[..n]);
                if header_end.is_none() {
                    if let Some(pos) = buf.windows(4).position(|w| w == b"\r\n\r\n") {
                        header_end = Some(pos + 4);
                        let head = String::from_utf8_lossy(&buf[..pos]).to_string();
                        for line in head.lines() {
                            if let Some((k, v)) = line.split_once(':') {
                                if k.trim().eq_ignore_ascii_case("content-length") {
                                    content_length = v.trim().parse().unwrap_or(0);
                                }
                            }
                        }
                    }
                }
                if let Some(he) = header_end {
                    if buf.len() >= he + content_length {
                        break;
                    }
                }
            }
            let head = format!(
                "HTTP/1.1 200 OK\r\ncontent-type: {ctype}\r\ncontent-length: {}\r\nconnection: close\r\n\r\n",
                正文.len()
            );
            if sock.write_all(head.as_bytes()).is_err() {
                return;
            }
            if sock.write_all(&正文[..切口]).is_err() {
                return;
            }
            let _ = sock.flush();
            std::thread::sleep(std::time::Duration::from_millis(2));
            let _ = sock.write_all(&正文[切口..]);
            let _ = sock.flush();
        });
        format!("http://127.0.0.1:{port}")
    }

    fn qa283断言干净(s: &str, 场景: &str) {
        assert!(!s.contains('\u{FFFD}'), "{场景} 出现替换符 U+FFFD：{s}");
    }

    /// QA 283 解码器层：五组文本（纯 3 字节汉字、纯 4 字节 emoji、
    /// 混合、长思考文本、全角标点）在每一个字节偏移切成两片喂入，
    /// 以及逐字节喂入，拼接必须逐字节等于原文、U+FFFD 计数为 0。
    #[test]
    fn qa283_解码器多文本每字节偏移切分() {
        let texts: Vec<String> = vec![
            "汉字三字节文本测试边界".to_string(),
            "🙂🚀🧠✨🎉".to_string(),
            "混合abc汉🙂123字🚀def".to_string(),
            format!("长思考：{}完", "推导🙂汉字🚀abc；".repeat(24)),
            "标点，。！？；：「」【】—…·".to_string(),
        ];
        let mut 切分数 = 0usize;
        for text in &texts {
            let bytes = text.as_bytes();
            for cut in 0..=bytes.len() {
                切分数 += 1;
                let mut dec = Utf8StreamDecoder::new();
                let mut out = dec.push(&bytes[..cut]);
                out.push_str(&dec.push(&bytes[cut..]));
                out.push_str(&dec.finish());
                assert_eq!(&out, text, "切口 {cut} 解码不一致");
                qa283断言干净(&out, "解码器两片切分");
            }
            // 逐字节喂入（每个偏移同时是切口的最坏切法）
            let mut dec = Utf8StreamDecoder::new();
            let mut out = String::new();
            for b in bytes {
                out.push_str(&dec.push(&[*b]));
            }
            out.push_str(&dec.finish());
            assert_eq!(&out, text, "逐字节喂入解码不一致");
            qa283断言干净(&out, "解码器逐字节");
        }
        assert!(切分数 > 400, "逐偏移切分应覆盖足够切口，实际 {切分数}");
    }

    /// QA 283 流式端到端：桩上游 SSE（正文/思考/工具参数同载多字节
    /// 与转义）在每一个字节偏移切成两片交付，客户端经
    /// chat_rich_stream_events 收到的正文、思考全文与拼装后的工具
    /// 参数必须逐字节等于原文、U+FFFD 为 0。
    #[test]
    fn qa283_流式每字节偏移切分不乱码() {
        let 正文 = "汉🙂a字";
        let 思考 = "思考🧠汉长";
        let 参数 = "{\"text\":\"汉🙂\\\"引\\\"\\\\径\\n行\"}";
        // 工具参数先在 SSE 分片层切一刀（切点落在多字节区间内侧的字符边界）
        let 参数切口 = 参数
            .char_indices()
            .nth(11)
            .map(|(i, _)| i)
            .expect("参数应有足够字符");
        let line = |delta: serde_json::Value, finish: serde_json::Value| serde_json::json!({"choices":[{"delta":delta,"finish_reason":finish}]});
        let mut sse = String::new();
        for v in [
            line(
                serde_json::json!({"reasoning_content":思考,"content":正文,"tool_calls":[{"index":0,"id":"call_1","type":"function","function":{"name":"echo","arguments":&参数[..参数切口]}}]}),
                serde_json::Value::Null,
            ),
            line(
                serde_json::json!({"tool_calls":[{"index":0,"function":{"arguments":&参数[参数切口..]}}]}),
                serde_json::Value::Null,
            ),
            line(serde_json::json!({}), serde_json::json!("tool_calls")),
        ] {
            sse.push_str(&format!("data: {v}\n\n"));
        }
        sse.push_str("data: [DONE]\n\n");
        let bytes = sse.into_bytes();
        let msgs = vec![RichMessage::text("user", "回声")];
        let rt = tokio::runtime::Runtime::new().unwrap();
        for cut in 0..=bytes.len() {
            let addr = qa283切分桩(bytes.clone(), "text/event-stream", cut);
            let client = 桩客户端(addr);
            let out = rt
                .block_on(client.chat_rich_stream_events(&msgs, &echo工具声明(), None, |_| {}))
                .unwrap_or_else(|e| panic!("切口 {cut} 流式调用应成功：{e:?}"));
            assert_eq!(out.text, 正文, "切口 {cut} 正文不一致");
            assert_eq!(out.reasoning, 思考, "切口 {cut} 思考不一致");
            let calls = out
                .tool_calls
                .unwrap_or_else(|| panic!("切口 {cut} 应拼装出工具调用"));
            let got_args = calls[0]["function"]["arguments"]
                .as_str()
                .expect("arguments 应为字符串");
            assert_eq!(got_args, 参数, "切口 {cut} 工具参数不一致");
            qa283断言干净(&out.text, "流式正文");
            qa283断言干净(&out.reasoning, "流式思考");
            qa283断言干净(got_args, "流式工具参数");
        }
    }

    /// QA 283 非流式端到端：同一组文本走完整 JSON 响应，桩上游仍在
    /// 每一个字节偏移切两片交付，解析结果逐字节一致、U+FFFD 为 0。
    #[test]
    fn qa283_非流式每字节偏移切分不乱码() {
        let 正文 = "汉🙂a字🚀";
        let 思考 = "思考🧠汉长推导";
        let 参数 = "{\"text\":\"汉🙂\\\"引\\\"\\\\径\\n行\"}";
        let body = serde_json::json!({
            "id": "chatcmpl-qa283",
            "choices": [{
                "message": {
                    "role": "assistant",
                    "content": 正文,
                    "reasoning_content": 思考,
                    "tool_calls": [{
                        "id": "call_1",
                        "type": "function",
                        "function": {"name": "echo", "arguments": 参数}
                    }]
                },
                "finish_reason": "tool_calls"
            }]
        })
        .to_string();
        let bytes = body.into_bytes();
        let msgs = vec![RichMessage::text("user", "回声")];
        let rt = tokio::runtime::Runtime::new().unwrap();
        for cut in 0..=bytes.len() {
            let addr = qa283切分桩(bytes.clone(), "application/json", cut);
            let client = 桩客户端(addr);
            let out = rt
                .block_on(client.chat_rich_once_opts(&msgs, &echo工具声明(), None))
                .unwrap_or_else(|e| panic!("切口 {cut} 非流式调用应成功：{e:?}"));
            assert_eq!(out.text, 正文, "切口 {cut} 正文不一致");
            assert_eq!(out.reasoning, 思考, "切口 {cut} 思考不一致");
            let calls = out
                .tool_calls
                .unwrap_or_else(|| panic!("切口 {cut} 应带回工具调用"));
            let got_args = calls[0]["function"]["arguments"]
                .as_str()
                .expect("arguments 应为字符串");
            assert_eq!(got_args, 参数, "切口 {cut} 工具参数不一致");
            qa283断言干净(&out.text, "非流式正文");
            qa283断言干净(&out.reasoning, "非流式思考");
            qa283断言干净(got_args, "非流式工具参数");
        }
    }

    /// QA 283 工具参数拼装：arguments 含多字节与 JSON 转义字符，
    /// 在每一个字符边界切成两片喂 ToolCallAssembler，拼装结果与
    /// 原文逐字节一致、U+FFFD 为 0（分片是 &str，只能落在字符边界；
    /// 字节级切分由 qa283_流式每字节偏移切分不乱码 在其上游覆盖）。
    #[test]
    fn qa283_工具参数每字符边界拼装() {
        let 参数 = "{\"text\":\"汉🙂\\\"引\\\"\\\\径\\n行\",\"n\":3}";
        let mut bounds: Vec<usize> = 参数.char_indices().map(|(i, _)| i).collect();
        bounds.push(参数.len());
        for cut in bounds {
            let mut a = ToolCallAssembler::new();
            a.push(&serde_json::json!({"index":0,"id":"call_1","type":"function","function":{"name":"echo","arguments":&参数[..cut]}}));
            a.push(&serde_json::json!({"index":0,"function":{"arguments":&参数[cut..]}}));
            let calls = a.finish().expect("应拼装出工具调用");
            let got = calls[0]["function"]["arguments"]
                .as_str()
                .expect("arguments 应为字符串");
            assert_eq!(got, 参数, "切口 {cut} 拼装不一致");
            qa283断言干净(got, "工具参数拼装");
        }
    }

    /// QA 283 DSML 边界：参数值含多字节与引号/反斜杠/换行的 DSML
    /// 块混在多字节正文里，经 DsmlStreamFilter 在每一个字符边界
    /// 切成两片喂入——提取出的参数值逐字等于原文、外发正文只剩
    /// 前后文、U+FFFD 为 0。
    #[test]
    fn qa283_dsml流式每字符边界切分() {
        let 值 = "汉🙂\"引\\径\n行";
        let 块 = format!(
            "<｜｜DSML｜｜tool_calls>\n<｜｜DSML｜｜invoke name=\"echo\">\n<｜｜DSML｜｜parameter name=\"text\" string=\"true\">{值}</｜｜DSML｜｜parameter>\n</｜｜DSML｜｜invoke>\n</｜｜DSML｜｜tool_calls>"
        );
        let full = format!("前🙂文{块}后🚀文");
        let mut bounds: Vec<usize> = full.char_indices().map(|(i, _)| i).collect();
        bounds.push(full.len());
        for cut in bounds {
            let mut f = DsmlStreamFilter::new();
            let mut out = f.push(&full[..cut]);
            out.push_str(&f.push(&full[cut..]));
            let (rest, calls) = f.finish(false);
            out.push_str(&rest);
            assert_eq!(out, "前🙂文后🚀文", "切口 {cut} 外发正文不一致");
            qa283断言干净(&out, "DSML 外发正文");
            let calls = calls.unwrap_or_else(|| panic!("切口 {cut} 应提取出 DSML 调用"));
            assert_eq!(calls[0]["function"]["name"], "echo");
            let args: serde_json::Value = serde_json::from_str(
                calls[0]["function"]["arguments"]
                    .as_str()
                    .expect("arguments 应为字符串"),
            )
            .expect("arguments 应为合法 JSON");
            assert_eq!(args["text"], 值, "切口 {cut} DSML 参数值不一致");
        }
    }

    /// QA 277 慢桩状态：首片是否已发出、客户端连接是否已被其关闭。
    #[derive(Default)]
    struct 慢桩状态 {
        首片已发: bool,
        客户端已断开: bool,
    }

    /// QA 277 慢桩上游：收下请求后只回第一片 SSE 就停住，之后盯着
    /// 套接字等客户端关闭（读到 EOF）——用来证明取消真把上游连接
    /// 掐断了，而不是客户端自己不再读。
    fn 慢桩上游() -> (String, std::sync::Arc<std::sync::Mutex<慢桩状态>>) {
        use std::io::{Read, Write};
        let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let port = listener.local_addr().unwrap().port();
        let state = std::sync::Arc::new(std::sync::Mutex::new(慢桩状态::default()));
        let st = state.clone();
        std::thread::spawn(move || {
            let Ok((mut sock, _)) = listener.accept() else {
                return;
            };
            // 读完请求（头 + 按 content-length 的体）
            let mut buf: Vec<u8> = Vec::new();
            let mut tmp = [0u8; 4096];
            let mut header_end: Option<usize> = None;
            let mut content_length = 0usize;
            loop {
                let n = sock.read(&mut tmp).unwrap_or(0);
                if n == 0 {
                    break;
                }
                buf.extend_from_slice(&tmp[..n]);
                if header_end.is_none() {
                    if let Some(pos) = buf.windows(4).position(|w| w == b"\r\n\r\n") {
                        header_end = Some(pos + 4);
                        let head = String::from_utf8_lossy(&buf[..pos]).to_string();
                        for line in head.lines() {
                            if let Some((k, v)) = line.split_once(':') {
                                if k.trim().eq_ignore_ascii_case("content-length") {
                                    content_length = v.trim().parse().unwrap_or(0);
                                }
                            }
                        }
                    }
                }
                if let Some(he) = header_end {
                    if buf.len() >= he + content_length {
                        break;
                    }
                }
            }
            let chunk1 = "data: {\"choices\":[{\"delta\":{\"content\":\"第一\"},\"finish_reason\":null}]}\n\n";
            let head = format!(
                "HTTP/1.1 200 OK\r\ncontent-type: text/event-stream\r\ncontent-length: {}\r\nconnection: close\r\n\r\n",
                chunk1.len() + 4096
            );
            if sock.write_all(head.as_bytes()).is_err() {
                return;
            }
            if sock.write_all(chunk1.as_bytes()).is_err() {
                return;
            }
            let _ = sock.flush();
            st.lock().unwrap().首片已发 = true;
            // 停住不发后续：等客户端关闭连接（EOF）或 10 秒兜底退出
            let _ = sock.set_read_timeout(Some(std::time::Duration::from_secs(10)));
            let mut byte = [0u8; 1];
            match sock.read(&mut byte) {
                Ok(0) => {
                    st.lock().unwrap().客户端已断开 = true;
                }
                Ok(_) => {
                    // 客户端又发了字节（不该发生）：继续等一次 EOF
                    if sock.read(&mut byte).unwrap_or(0) == 0 {
                        st.lock().unwrap().客户端已断开 = true;
                    }
                }
                Err(_) => {}
            }
        });
        (format!("http://127.0.0.1:{port}"), state)
    }

    /// QA 277：流式读到一半触发取消令牌——调用必须立即以 Cancelled
    /// 收尾（不等上游后续），且上游侧的连接被真关闭（桩读到 EOF）。
    #[test]
    fn 流式取消中途生效() {
        let (addr, state) = 慢桩上游();
        let client = 桩客户端(addr);
        let token = CancelToken::new();
        let rt = tokio::runtime::Runtime::new().unwrap();
        let (first_delta_tx, first_delta_rx) = std::sync::mpsc::channel::<()>();
        let token2 = token.clone();
        let handle = rt.spawn(async move {
            let mut signalled = false;
            client
                .chat_rich_stream_opts(
                    &[RichMessage::text("user", "讲个长故事")],
                    &AiRequestOptions::default(),
                    Some(&token2),
                    |_| {
                        if !signalled {
                            signalled = true;
                            let _ = first_delta_tx.send(());
                        }
                    },
                )
                .await
        });
        // 等首片到达后才取消（模拟用户看着输出点停止）
        first_delta_rx
            .recv_timeout(std::time::Duration::from_secs(5))
            .expect("5 秒内应收到第一片增量");
        token.cancel();
        let out = rt
            .block_on(async {
                tokio::time::timeout(std::time::Duration::from_secs(5), handle).await
            })
            .expect("取消后 5 秒内调用必须收尾")
            .expect("任务不应 panic");
        assert!(
            matches!(out, Err(AiError::Cancelled)),
            "应以 Cancelled 收尾，实际：{out:?}"
        );
        // 上游连接必须被真关闭：桩在 5 秒内读到 EOF
        let deadline = std::time::Instant::now() + std::time::Duration::from_secs(5);
        loop {
            if state.lock().unwrap().客户端已断开 {
                break;
            }
            assert!(
                std::time::Instant::now() < deadline,
                "取消后上游连接应被关闭（桩未读到 EOF）"
            );
            std::thread::sleep(std::time::Duration::from_millis(50));
        }
    }

    /// QA 277 延迟桩：收下请求后先睡 30 秒再回正常 JSON——非流式
    /// 调用的生成全程压在等响应头上，取消必须能把这个等待打断。
    /// 返回值带一条到达回执通道（FF05-1）：桩读到请求即发回执，
    /// 测试等回执到手再 cancel，不靠固定 sleep 猜请求已发出。
    fn 延迟桩上游() -> (String, std::sync::mpsc::Receiver<()>) {
        use std::io::{Read, Write};
        let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let port = listener.local_addr().unwrap().port();
        let (arrived_tx, arrived_rx) = std::sync::mpsc::channel::<()>();
        std::thread::spawn(move || {
            let Ok((mut sock, _)) = listener.accept() else {
                return;
            };
            let mut tmp = [0u8; 4096];
            let _ = sock.read(&mut tmp);
            let _ = arrived_tx.send(());
            std::thread::sleep(std::time::Duration::from_secs(30));
            let body = r#"{"choices":[{"message":{"role":"assistant","content":"迟到"},"finish_reason":"stop"}]}"#;
            let resp = format!(
                "HTTP/1.1 200 OK\r\ncontent-type: application/json\r\ncontent-length: {}\r\nconnection: close\r\n\r\n{body}",
                body.len()
            );
            let _ = sock.write_all(resp.as_bytes());
            let _ = sock.flush();
        });
        (format!("http://127.0.0.1:{port}"), arrived_rx)
    }

    /// QA 277：非流式调用在等响应头期间取消——立即以 Cancelled
    /// 收尾，不许等上游 30 秒后才返回。
    #[test]
    fn 非流式取消中途生效() {
        let (addr, arrived_rx) = 延迟桩上游();
        let client = 桩客户端(addr);
        let token = CancelToken::new();
        let rt = tokio::runtime::Runtime::new().unwrap();
        let token2 = token.clone();
        let handle = rt.spawn(async move {
            client
                .chat_rich_once_opts(
                    &[RichMessage::text("user", "在吗")],
                    &AiRequestOptions::default(),
                    Some(&token2),
                )
                .await
        });
        // 等桩侧回执确认请求已发出再 cancel（FF05-1）：旧版固定
        // sleep 300ms 猜时序，慢机器上 cancel 可能抢在请求之前。
        arrived_rx
            .recv_timeout(std::time::Duration::from_secs(5))
            .expect("5 秒内桩应收到请求");
        token.cancel();
        let started = std::time::Instant::now();
        let out = rt
            .block_on(async {
                tokio::time::timeout(std::time::Duration::from_secs(5), handle).await
            })
            .expect("取消后 5 秒内调用必须收尾")
            .expect("任务不应 panic");
        assert!(
            matches!(out, Err(AiError::Cancelled)),
            "应以 Cancelled 收尾，实际：{out:?}"
        );
        assert!(
            started.elapsed() < std::time::Duration::from_secs(5),
            "取消收尾不应等上游延迟"
        );
    }

    /// P04-2 桩：回 500 状态、把错误体挂住——声明 100000 长度、
    /// 只发一小截就停住，等客户端关连接。带到达回执（同 FF05-1
    /// 口径）：测试等桩确认请求已到再 cancel，不靠猜时序。
    fn 错误体挂住桩上游() -> (String, std::sync::mpsc::Receiver<()>) {
        use std::io::{Read, Write};
        let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let port = listener.local_addr().unwrap().port();
        let (arrived_tx, arrived_rx) = std::sync::mpsc::channel::<()>();
        std::thread::spawn(move || {
            let Ok((mut sock, _)) = listener.accept() else {
                return;
            };
            // 读完请求（头 + 按 content-length 的体）
            let mut buf: Vec<u8> = Vec::new();
            let mut tmp = [0u8; 4096];
            let mut header_end: Option<usize> = None;
            let mut content_length = 0usize;
            loop {
                let n = sock.read(&mut tmp).unwrap_or(0);
                if n == 0 {
                    break;
                }
                buf.extend_from_slice(&tmp[..n]);
                if header_end.is_none() {
                    if let Some(pos) = buf.windows(4).position(|w| w == b"\r\n\r\n") {
                        header_end = Some(pos + 4);
                        let head = String::from_utf8_lossy(&buf[..pos]).to_string();
                        for line in head.lines() {
                            if let Some((k, v)) = line.split_once(':') {
                                if k.trim().eq_ignore_ascii_case("content-length") {
                                    content_length = v.trim().parse().unwrap_or(0);
                                }
                            }
                        }
                    }
                }
                if let Some(he) = header_end {
                    if buf.len() >= he + content_length {
                        break;
                    }
                }
            }
            let _ = arrived_tx.send(());
            let head = "HTTP/1.1 500 Internal Server Error\r\ncontent-type: application/json\r\ncontent-length: 100000\r\nconnection: close\r\n\r\n";
            if sock.write_all(head.as_bytes()).is_err() {
                return;
            }
            if sock.write_all(b"{\"error\":\"half").is_err() {
                return;
            }
            let _ = sock.flush();
            // 挂住余下错误体：等客户端关连接或 10 秒兜底退出
            let _ = sock.set_read_timeout(Some(std::time::Duration::from_secs(10)));
            let mut byte = [0u8; 1];
            let _ = sock.read(&mut byte);
        });
        (format!("http://127.0.0.1:{port}"), arrived_rx)
    }

    /// P04-2 回归：上游回错误状态后挂住错误体时，取消必须立刻以
    /// Cancelled 收尾——旧版 status_error 读体不与取消赛跑，点
    /// 停止要陪挂到 read_timeout（300 秒）兜底才结束。
    #[test]
    fn 错误体挂住时取消生效() {
        let (addr, arrived_rx) = 错误体挂住桩上游();
        let client = 桩客户端(addr);
        let token = CancelToken::new();
        let rt = tokio::runtime::Runtime::new().unwrap();
        let token2 = token.clone();
        let handle = rt.spawn(async move {
            client
                .chat_rich_once_opts(
                    &[RichMessage::text("user", "在吗")],
                    &AiRequestOptions::default(),
                    Some(&token2),
                )
                .await
        });
        arrived_rx
            .recv_timeout(std::time::Duration::from_secs(5))
            .expect("5 秒内桩应收到请求");
        // 留出响应头到达、进入读错误体阶段的时间再取消
        std::thread::sleep(std::time::Duration::from_millis(300));
        token.cancel();
        let out = rt
            .block_on(async {
                tokio::time::timeout(std::time::Duration::from_secs(5), handle).await
            })
            .expect("取消后 5 秒内调用必须收尾（旧版要等 300 秒兜底）")
            .expect("任务不应 panic");
        assert!(
            matches!(out, Err(AiError::Cancelled)),
            "应以 Cancelled 收尾，实际：{out:?}"
        );
    }

    /// FF04-1 回归：取消发生在任何一次等待开始之前也不能丢——
    /// 旧实现 cancel() 用 watch::send，无订阅者时值不写入、这次
    /// 取消彻底蒸发，cancelled() 之后订阅只会永久死等。
    #[test]
    fn 取消先于等待不丢失() {
        let token = CancelToken::new();
        token.cancel();
        assert!(token.is_cancelled(), "取消后 is_cancelled 应立即为 true");
        let rt = tokio::runtime::Runtime::new().unwrap();
        rt.block_on(async {
            tokio::time::timeout(std::time::Duration::from_secs(1), token.cancelled())
                .await
                .expect("先行取消后 cancelled() 必须立即返回");
        });
    }

    /// FF04-1 回归：第一轮等待已收场（订阅随之撤销）后到达的
    /// 取消，第二轮等待必须立刻可见——旧实现这个间隙窗口同样
    /// 丢取消（命令刚装令牌、服务层首次轮询前的连点停止即此景）。
    #[test]
    fn 两次等待之间取消不丢失() {
        let token = CancelToken::new();
        let rt = tokio::runtime::Runtime::new().unwrap();
        rt.block_on(async {
            // 第一轮等待以短超时收场，订阅随 future 一起撤销
            let _ =
                tokio::time::timeout(std::time::Duration::from_millis(50), token.cancelled()).await;
            assert!(!token.is_cancelled(), "未取消时不应误报");
            token.cancel();
            tokio::time::timeout(std::time::Duration::from_secs(1), token.cancelled())
                .await
                .expect("等待间隙到达的取消不应丢失");
            assert!(token.is_cancelled());
        });
    }

    /// 令牌语义钉死（FF02-2）：克隆共享同一状态，任一克隆
    /// cancel 后全部等待者都醒；重复 cancel 幂等无副作用。
    #[test]
    fn 取消令牌克隆共享与幂等() {
        let token = CancelToken::new();
        let t2 = token.clone();
        let rt = tokio::runtime::Runtime::new().unwrap();
        rt.block_on(async {
            let w1 = token.cancelled();
            let w2 = t2.cancelled();
            t2.cancel();
            token.cancel();
            tokio::time::timeout(std::time::Duration::from_secs(1), async {
                w1.await;
                w2.await;
            })
            .await
            .expect("全部等待者应在取消后醒来");
            assert!(token.is_cancelled() && t2.is_cancelled());
            assert!(token.is_same(&t2), "克隆应共享同一状态");
            assert!(!token.is_same(&CancelToken::new()), "独立令牌不应同体");
        });
    }

    /// P05-1 补强：两个等待者都真正在 poll 中挂起订阅后，同一个
    /// cancel 必须把两个都唤醒。旧「克隆共享」测试里的两个
    /// future 在 cancel 前从未被 poll（Rust future 惰性），测的
    /// 其实是先取消后轮询——并发 poll 中的多等待者这一格在此
    /// 钉死：等待者各自 spawn 成任务、先挂起，确认未取消后再
    /// cancel，两个唤醒信号都必须到。
    #[test]
    fn 取消令牌多等待者并发唤醒() {
        let token = CancelToken::new();
        let rt = tokio::runtime::Runtime::new().unwrap();
        rt.block_on(async {
            let (woke1_tx, woke1_rx) = tokio::sync::oneshot::channel::<()>();
            let (woke2_tx, woke2_rx) = tokio::sync::oneshot::channel::<()>();
            let t1 = token.clone();
            let h1 = tokio::spawn(async move {
                t1.cancelled().await;
                let _ = woke1_tx.send(());
            });
            let t2 = token.clone();
            let h2 = tokio::spawn(async move {
                t2.cancelled().await;
                let _ = woke2_tx.send(());
            });
            // 给两个等待者留出真正进入 poll 订阅的时间再取消
            tokio::time::sleep(std::time::Duration::from_millis(100)).await;
            assert!(!token.is_cancelled(), "取消前不应误报");
            token.cancel();
            tokio::time::timeout(std::time::Duration::from_secs(1), woke1_rx)
                .await
                .expect("等待者一应在取消后 1 秒内被唤醒")
                .expect("等待者一应发出唤醒信号");
            tokio::time::timeout(std::time::Duration::from_secs(1), woke2_rx)
                .await
                .expect("等待者二应在取消后 1 秒内被唤醒")
                .expect("等待者二应发出唤醒信号");
            let _ = h1.await;
            let _ = h2.await;
        });
    }
}
