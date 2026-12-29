//! 本地 API 服务：在 127.0.0.1:8321 开放 OpenAI 兼容接口，供本机其他软件调用。
//! 请求经 Node 网关出去（本机直连上游，或经已连接设备转发到对方配置的 AI），
//! 上游密钥只存在真正调用上游的一侧，永远不过蓝牙、也不经过本接口回传。
//! 只绑回环地址、不对外监听；设置里可另加本机访问密钥（Authorization: Bearer <密钥>）。

use bluelink_ai::{CancelToken, RichMessage};
use bluelink_services::Node;
use std::sync::Arc;
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::{TcpListener, TcpStream};

/// 本地接口端口（原型定版：http://127.0.0.1:8321/v1）。
pub const PORT: u16 = 8321;

/// 服务是否真正在监听（绑定成功后置位、任务结束清除）。
/// Tauri 的 JoinHandle 没有 is_finished，运行状态靠这个标志如实反映。
static RUNNING: std::sync::atomic::AtomicBool = std::sync::atomic::AtomicBool::new(false);

pub fn is_running() -> bool {
    RUNNING.load(std::sync::atomic::Ordering::Relaxed)
}

/// 上层 abort 任务时调用：被取消的任务来不及自己清标志，这里补上。
pub fn mark_stopped() {
    RUNNING.store(false, std::sync::atomic::Ordering::Relaxed);
}

/// 请求头读取上限（与既有口径一致）。
const MAX_HEADER_BYTES: usize = 64 * 1024;
/// 请求体上限（与既有口径一致）。
const MAX_BODY_BYTES: usize = 4 * 1024 * 1024;
/// 请求头读取总超时（P1-1）：回环本机客户端毫秒级即到，10 秒
/// 只防慢速占连接的 slowloris；按整段计时、不按单次读，滴灌也逃不掉。
const HEADER_READ_TIMEOUT: std::time::Duration = std::time::Duration::from_secs(10);
/// 请求体读取总超时（P1-1）：同上。
const BODY_READ_TIMEOUT: std::time::Duration = std::time::Duration::from_secs(30);
/// 最大并发连接数（P1-1）：放宽至 32 以覆盖多并发 AI 编程工具，
/// 超限回标准 503 + Retry-After，防止失控并发把槽位占满饿死正常调用。
const MAX_CONCURRENT_CONNECTIONS: usize = 32;

/// 启动服务（返回任务句柄，上层持有以便按设置开关启停）。
/// 必须走 Tauri 的异步运行时：setup 阶段主线程上没有 Tokio 上下文，
/// 直接 tokio::spawn 会 panic（开启本地 API 后重启应用必崩，已实测）。
pub fn spawn(node: Arc<Node>) -> tauri::async_runtime::JoinHandle<()> {
    tauri::async_runtime::spawn(async move {
        let listener = match TcpListener::bind(("127.0.0.1", PORT)).await {
            Ok(l) => l,
            Err(e) => {
                bluelink_services::log_line(
                    "api",
                    &format!("本地 API 服务启动失败（端口 {PORT} 可能被占用）：{e}"),
                );
                return;
            }
        };
        RUNNING.store(true, std::sync::atomic::Ordering::Relaxed);
        serve(
            listener,
            node,
            Arc::new(tokio::sync::Semaphore::new(MAX_CONCURRENT_CONNECTIONS)),
        )
        .await;
        RUNNING.store(false, std::sync::atomic::Ordering::Relaxed);
    })
}

/// 接受循环（P1-1：从 spawn() 抽出，供测试用临时端口与小信号量
/// 驱动）。每个连接先抢一个许可，抢不到直接 503 + Retry-After；许可由处理
/// 任务持有、连接结束释放。
async fn serve(listener: TcpListener, node: Arc<Node>, semaphore: Arc<tokio::sync::Semaphore>) {
    while let Ok((sock, _)) = listener.accept().await {
        let permit = match semaphore.clone().try_acquire_owned() {
            Ok(p) => p,
            Err(_) => {
                let mut sock = sock;
                let body = serde_json::json!({
                    "error": {
                        "message": "本地接口繁忙，请稍后重试",
                        "type": "bluelink_error",
                        "param": null,
                        "code": "service_unavailable"
                    }
                })
                .to_string();
                let _ = respond_raw(&mut sock, 503, &body, Some("2")).await;
                // 优雅关写端再丢弃：此分支未读请求，接收缓冲里留有
                // 客户端已发的请求字节；直接 drop 会让 Windows 发
                // RST，客户端可能收不到刚写的 503。先 shutdown
                // 发 FIN，保证 503 先到对方再断。
                let _ = tokio::io::AsyncWriteExt::shutdown(&mut sock).await;
                continue;
            }
        };
        let n = node.clone();
        tokio::spawn(async move {
            let _permit = permit;
            let _ = handle(n, sock).await;
        });
    }
}

fn find(hay: &[u8], needle: &[u8]) -> Option<usize> {
    hay.windows(needle.len()).position(|w| w == needle)
}

fn secs_now() -> u64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_secs())
        .unwrap_or(0)
}

fn status_text(code: u16) -> String {
    // QA 282（A3）：上游状态码原样回调用方，状态行短语按常见码表；
    // 表外码用通用短语，状态码本身如实
    let phrase = match code {
        200 => "OK",
        400 => "Bad Request",
        401 => "Unauthorized",
        403 => "Forbidden",
        404 => "Not Found",
        408 => "Request Timeout",
        409 => "Conflict",
        413 => "Payload Too Large",
        422 => "Unprocessable Entity",
        429 => "Too Many Requests",
        500 => "Internal Server Error",
        502 => "Bad Gateway",
        503 => "Service Unavailable",
        504 => "Gateway Timeout",
        _ => "Error",
    };
    format!("{code} {phrase}")
}

async fn respond_json(
    sock: &mut TcpStream,
    code: u16,
    v: &serde_json::Value,
) -> std::io::Result<()> {
    let body = v.to_string();
    let head = format!(
        "HTTP/1.1 {}\r\ncontent-type: application/json\r\ncontent-length: {}\r\nconnection: close\r\n\r\n",
        status_text(code),
        body.len()
    );
    sock.write_all(head.as_bytes()).await?;
    sock.write_all(body.as_bytes()).await?;
    sock.flush().await
}

/// 网关自身错误体（QA 282，A3）：只用于网关自己的问题（请求不
/// 合法、未配置等）；上游错误不走这里——原样回（respond_raw）。
/// 形状按 OpenAI 惯例带 code 字段，调用方能按 code 分支处理。
async fn respond_error(
    sock: &mut TcpStream,
    code: u16,
    msg: &str,
    err_code: &str,
) -> std::io::Result<()> {
    respond_json(
        sock,
        code,
        &serde_json::json!({"error": {"message": msg, "type": "bluelink_error", "param": null, "code": err_code}}),
    )
    .await
}

/// 上游错误原样回（QA 282，A3）：状态码与错误正文一个字节不改，
/// 429 的 Retry-After 有就透传——调用方拿到的是上游的真实错误，
/// 不是网关转述的 502。
async fn respond_raw(
    sock: &mut TcpStream,
    code: u16,
    body: &str,
    retry_after: Option<&str>,
) -> std::io::Result<()> {
    let retry = retry_after
        .map(|r| format!("retry-after: {r}\r\n"))
        .unwrap_or_default();
    let head = format!(
        "HTTP/1.1 {}\r\ncontent-type: application/json\r\ncontent-length: {}\r\n{retry}connection: close\r\n\r\n",
        status_text(code),
        body.len()
    );
    sock.write_all(head.as_bytes()).await?;
    sock.write_all(body.as_bytes()).await?;
    sock.flush().await
}

/// 网关错误分型（QA 282，A3/A4）：上游错误（带状态码与正文原样）
/// 与网关自身错误（只有文案）分开——出口据此决定原样回还是
/// 用网关信封，流式中途失败亦按此型发送 error 事件。
#[derive(Debug, Clone)]
enum GatewayError {
    Upstream {
        status: u16,
        body: String,
        retry_after: Option<String>,
    },
    Message(String),
}

impl GatewayError {
    /// 非流式出口：按型写出响应。
    async fn respond(&self, sock: &mut TcpStream) -> std::io::Result<()> {
        match self {
            GatewayError::Upstream {
                status,
                body,
                retry_after,
            } => respond_raw(sock, *status, body, retry_after.as_deref()).await,
            GatewayError::Message(m) => respond_error(sock, 502, m, "gateway_error").await,
        }
    }

    /// 流式中途失败的 error 事件正文（A4）：上游错误体若是合法
    /// JSON 就原样作事件数据（已是 OpenAI 错误形态）；否则合成
    /// 标准错误对象。绝不伪装成正常结束分片。
    fn sse_payload(&self) -> String {
        match self {
            GatewayError::Upstream { body, .. } => {
                if serde_json::from_str::<serde_json::Value>(body).is_ok() {
                    body.clone()
                } else {
                    serde_json::json!({"error": {"message": body, "type": "upstream_error", "param": null, "code": "upstream_error"}})
                        .to_string()
                }
            }
            GatewayError::Message(m) => {
                serde_json::json!({"error": {"message": m, "type": "bluelink_error", "param": null, "code": "gateway_error"}})
                    .to_string()
            }
        }
    }
}

/// 服务层错误 → 网关错误分型：只有 AiError::UpstreamRaw 带上游
/// 原样（直连与蓝牙转发两条路径都收敛到这个变体）；其余皆为
/// 网关侧文案（未配置、未连接、取消、传输问题等）。
fn map_gateway_error(e: bluelink_services::ServiceError) -> GatewayError {
    match e {
        bluelink_services::ServiceError::Ai(bluelink_ai::AiError::UpstreamRaw {
            status,
            body,
            retry_after,
        }) => GatewayError::Upstream {
            status,
            body,
            retry_after,
        },
        other => GatewayError::Message(other.to_string()),
    }
}

/// 写一个 chunked 分块（SSE 的一条 data 事件）。data 含换行时
/// 按 SSE 规范逐行加 data: 前缀（评审 QA 282：多行 JSON 错误体
/// 原样拼会让第二行起脱离 data 字段、事件解析失效）。
async fn write_sse(sock: &mut TcpStream, data: &str) -> std::io::Result<()> {
    let payload = if data.contains('\n') {
        let mut p = String::with_capacity(data.len() + 16);
        for line in data.split('\n') {
            p.push_str("data: ");
            p.push_str(line);
            p.push('\n');
        }
        p.push('\n');
        p
    } else {
        format!("data: {data}\n\n")
    };
    sock.write_all(format!("{:x}\r\n", payload.len()).as_bytes())
        .await?;
    sock.write_all(payload.as_bytes()).await?;
    sock.write_all(b"\r\n").await?;
    sock.flush().await
}

/// 常量时间字节比较（P1-1）：按较长一方的长度全程异或累加，
/// 不因某字节不同提前返回；长度不同也比完再判不等。防 API key
/// 比较的时序侧信道。不引 subtle crate——一个比较单独加依赖
/// 不合算，本地接口本就是纵深防御层。
fn constant_time_eq(a: &[u8], b: &[u8]) -> bool {
    let len = a.len().max(b.len());
    let mut diff: u8 = if a.len() == b.len() { 0 } else { 1 };
    for i in 0..len {
        let x = a.get(i).copied().unwrap_or(0);
        let y = b.get(i).copied().unwrap_or(0);
        diff |= x ^ y;
    }
    diff == 0
}

/// 只接受回环 Host（P1-1）：防 DNS 重绑定——外网页面诱使浏览器
/// 向 127.0.0.1:8321 发请求时 Host 是攻击者域名。接受 127.0.0.1 /
/// localhost，带不带 :8321 都可；其余一律拒绝。
fn is_allowed_host(host: &str) -> bool {
    let h = host.trim().to_ascii_lowercase();
    matches!(
        h.as_str(),
        "127.0.0.1" | "127.0.0.1:8321" | "localhost" | "localhost:8321"
    )
}

/// 解析出的请求头（P1-1：鉴权、Host、Content-Length 校验全部
/// 在读 body 之前完成）。
#[derive(Debug)]
struct RequestHead {
    method: String,
    path: String,
    /// None = 未给；由调用方按方法决定是否要求。
    content_length: Option<usize>,
    chunked: bool,
    authorization: String,
    host: Option<String>,
}

/// 请求头校验失败（P1-1）：携带要回的状态码与错误体。
#[derive(Debug)]
struct HeadError {
    code: u16,
    message: &'static str,
    err_code: &'static str,
}

/// 解析请求头（P1-1：从 handle() 抽出，供单测直接覆盖校验口径）。
/// Content-Length 非法（非数字/负数/溢出/空值/重复不一致）→ Err；
/// 缺失记为 None。重复 CL 值相同容忍、不同拒绝（请求走私）。
fn parse_request_head(head: &str) -> Result<RequestHead, HeadError> {
    let mut lines = head.lines();
    let first = lines.next().unwrap_or("");
    let mut parts = first.split_whitespace();
    let method = parts.next().unwrap_or("").to_string();
    let path = parts.next().unwrap_or("").to_string();
    let mut content_length: Option<usize> = None;
    let mut chunked = false;
    let mut authorization = String::new();
    let mut host: Option<String> = None;
    for line in lines {
        let Some((k, v)) = line.split_once(':') else {
            continue;
        };
        match k.trim().to_ascii_lowercase().as_str() {
            "content-length" => {
                // 旧版 unwrap_or(0) 把非法值静默当 0；现直接拒绝
                let n: usize = match v.trim().parse() {
                    Ok(n) => n,
                    Err(_) => {
                        return Err(HeadError {
                            code: 400,
                            message: "Content-Length 不合法",
                            err_code: "invalid_content_length",
                        });
                    }
                };
                if let Some(prev) = content_length {
                    if prev != n {
                        return Err(HeadError {
                            code: 400,
                            message: "Content-Length 不一致",
                            err_code: "invalid_content_length",
                        });
                    }
                }
                content_length = Some(n);
            }
            // QA 282（A10）：chunked 请求体必须认——只认 Content-Length
            // 时 chunked 客户端的请求体被当空体（messages 为空 400）
            "transfer-encoding" => {
                // 多个 TE 头逐个合并判定，不许后一个覆盖前一个
                // （评审 QA 282）
                chunked = chunked || v.to_ascii_lowercase().contains("chunked");
            }
            "authorization" => authorization = v.trim().to_string(),
            "host" => host = Some(v.trim().to_string()),
            _ => {}
        }
    }
    Ok(RequestHead {
        method,
        path,
        content_length,
        chunked,
        authorization,
        host,
    })
}

/// 读请求头结果。
enum HeadRead {
    Ok { head: Vec<u8>, rest: Vec<u8> },
    Closed,
    TooLarge,
}

/// 读请求头到 \r\n\r\n（头上限 64 KB）；返回头字节与已缓冲的
/// 体前导字节。超时由调用方包 tokio::time::timeout。
async fn read_head_bytes(sock: &mut TcpStream) -> std::io::Result<HeadRead> {
    let mut buf: Vec<u8> = Vec::with_capacity(8192);
    let mut tmp = [0u8; 8192];
    loop {
        let n = sock.read(&mut tmp).await?;
        if n == 0 {
            return Ok(HeadRead::Closed);
        }
        buf.extend_from_slice(&tmp[..n]);
        if let Some(pos) = find(&buf, b"\r\n\r\n") {
            let rest = buf.split_off(pos + 4);
            return Ok(HeadRead::Ok { head: buf, rest });
        }
        if buf.len() > MAX_HEADER_BYTES {
            return Ok(HeadRead::TooLarge);
        }
    }
}

async fn handle(node: Arc<Node>, sock: TcpStream) -> std::io::Result<()> {
    handle_with_timeouts(node, sock, HEADER_READ_TIMEOUT, BODY_READ_TIMEOUT).await
}

/// 单个连接处理（P1-1：校验顺序——读头 → 解析头 → Host 校验 →
/// Content-Length 校验 → 鉴权 → 读 body → 路由；鉴权在读 body
/// 之前，未鉴权直接 401、不读 body）。
async fn handle_with_timeouts(
    node: Arc<Node>,
    mut sock: TcpStream,
    header_timeout: std::time::Duration,
    body_timeout: std::time::Duration,
) -> std::io::Result<()> {
    // 读请求头（总超时，防 slowloris 滴灌占连接）
    let (head_bytes, rest) =
        match tokio::time::timeout(header_timeout, read_head_bytes(&mut sock)).await {
            Ok(Ok(HeadRead::Ok { head, rest })) => (head, rest),
            Ok(Ok(HeadRead::Closed)) | Ok(Ok(HeadRead::TooLarge)) | Ok(Err(_)) => {
                return Ok(());
            }
            Err(_) => {
                let _ = respond_error(&mut sock, 408, "请求头读取超时", "request_timeout").await;
                return Ok(());
            }
        };
    let head_text = String::from_utf8_lossy(&head_bytes).to_string();
    let head = match parse_request_head(&head_text) {
        Ok(h) => h,
        Err(e) => {
            return respond_error(&mut sock, e.code, e.message, e.err_code).await;
        }
    };
    // Host 校验：只接受回环 Host（防 DNS 重绑定）
    match head.host.as_deref() {
        Some(h) if is_allowed_host(h) => {}
        _ => {
            return respond_error(&mut sock, 400, "请求 Host 不合法", "invalid_host").await;
        }
    }
    // Content-Length 校验：POST 必须带长度或 chunked；超大仍 413
    //（既有口径，413 语义比 400 更准，不改）。
    if head.method == "POST" && head.content_length.is_none() && !head.chunked {
        return respond_error(
            &mut sock,
            400,
            "缺少 Content-Length",
            "missing_content_length",
        )
        .await;
    }
    if !head.chunked {
        if let Some(cl) = head.content_length {
            if cl > MAX_BODY_BYTES {
                return respond_error(&mut sock, 413, "请求体过大", "request_too_large").await;
            }
        }
    }
    // 本机访问密钥：设置了才校验（留空 = 本机任何软件可调）。
    // P1-1：校验移到读 body 之前，未鉴权直接 401、不读 body；
    // 比较用常量时间（防时序侧信道）。
    let expect_key = node
        .storage
        .get_setting("local_api_key")
        .ok()
        .flatten()
        .unwrap_or_default();
    if !expect_key.is_empty() {
        let expected = format!("Bearer {expect_key}");
        if !constant_time_eq(head.authorization.as_bytes(), expected.as_bytes()) {
            return respond_error(&mut sock, 401, "本地接口访问密钥不正确", "invalid_api_key")
                .await;
        }
    }
    // 读请求体（总超时，防 slowloris 滴灌占连接）
    let body = match tokio::time::timeout(
        body_timeout,
        read_request_body(
            &mut sock,
            rest,
            head.content_length.unwrap_or(0),
            head.chunked,
        ),
    )
    .await
    {
        Ok(BodyRead::Ok(b)) => b,
        Ok(BodyRead::TooLarge) => {
            return respond_error(&mut sock, 413, "请求体过大", "request_too_large").await;
        }
        Ok(BodyRead::Closed) => return Ok(()),
        Err(_) => {
            return respond_error(&mut sock, 408, "请求体读取超时", "request_timeout").await;
        }
    };

    match (head.method.as_str(), head.path.as_str()) {
        ("GET", "/v1/models") => {
            let model = node.gateway_model().await;
            respond_json(
                &mut sock,
                200,
                &serde_json::json!({
                    "object": "list",
                    "data": [{"id": model, "object": "model", "owned_by": "bluelink"}]
                }),
            )
            .await
        }
        ("POST", "/v1/chat/completions") => chat_completions(node, &mut sock, &body).await,
        _ => respond_error(&mut sock, 404, "接口不存在", "not_found").await,
    }
}

/// 请求体读取结果（QA 282，A10）。
enum BodyRead {
    Ok(Vec<u8>),
    TooLarge,
    Closed,
}

/// 顺序字节读取器：在已缓冲字节之上按需从套接字补读，供
/// Content-Length 与 chunked 两种定界共用一套实现。
struct BodyReader<'a> {
    sock: &'a mut TcpStream,
    buf: Vec<u8>,
    pos: usize,
}

impl<'a> BodyReader<'a> {
    /// 缓冲耗尽时补读一块；返回 false = 对端已关闭。
    async fn fill(&mut self) -> std::io::Result<bool> {
        if self.pos > 0 {
            self.buf.drain(..self.pos);
            self.pos = 0;
        }
        let mut tmp = [0u8; 8192];
        let n = self.sock.read(&mut tmp).await?;
        if n == 0 {
            return Ok(false);
        }
        self.buf.extend_from_slice(&tmp[..n]);
        Ok(true)
    }

    async fn read_exact_n(&mut self, n: usize) -> std::io::Result<Option<Vec<u8>>> {
        let mut out: Vec<u8> = Vec::with_capacity(n.min(64 * 1024));
        while out.len() < n {
            let avail = self.buf.len() - self.pos;
            if avail == 0 {
                if !self.fill().await? {
                    return Ok(None);
                }
                continue;
            }
            let take = avail.min(n - out.len());
            out.extend_from_slice(&self.buf[self.pos..self.pos + take]);
            self.pos += take;
        }
        Ok(Some(out))
    }

    /// 读到 CRLF 为止的一行（不含 CRLF）；None = 对端关闭。
    async fn read_line(&mut self) -> std::io::Result<Option<Vec<u8>>> {
        let mut out: Vec<u8> = Vec::new();
        loop {
            let avail = &self.buf[self.pos..];
            if let Some(p) = find(avail, b"\r\n") {
                out.extend_from_slice(&avail[..p]);
                self.pos += p + 2;
                return Ok(Some(out));
            }
            // 无 CRLF 时整段可用字节都属本行（末尾单个 \r 可能是
            // CRLF 被切开的前半，留一个字节不吞）
            let keep = if avail.last() == Some(&b'\r') { 1 } else { 0 };
            let take = avail.len() - keep;
            out.extend_from_slice(&avail[..take]);
            self.pos += take;
            if out.len() > 64 * 1024 {
                return Ok(Some(out));
            }
            if !self.fill().await? {
                return Ok(None);
            }
        }
    }
}

/// 读完整请求体（QA 282，A10）：Content-Length 定界与 chunked
/// 分块传输都支持，总量上限 4 MB 与既有口径一致。
async fn read_request_body(
    sock: &mut TcpStream,
    rest: Vec<u8>,
    content_length: usize,
    chunked: bool,
) -> BodyRead {
    let mut reader = BodyReader {
        sock,
        buf: rest,
        pos: 0,
    };
    if !chunked {
        return match reader.read_exact_n(content_length).await {
            Ok(Some(b)) => BodyRead::Ok(b),
            _ => BodyRead::Closed,
        };
    }
    let mut out: Vec<u8> = Vec::new();
    loop {
        let line = match reader.read_line().await {
            Ok(Some(l)) => l,
            _ => return BodyRead::Closed,
        };
        let size_str = String::from_utf8_lossy(&line);
        // 块大小可带 ; 扩展参数，取分号前十六进制数
        let size_hex = size_str.split(';').next().unwrap_or("").trim();
        let Ok(size) = usize::from_str_radix(size_hex, 16) else {
            return BodyRead::Closed;
        };
        if size == 0 {
            // 尾部头字段读到空行为止（通常紧跟一个 CRLF）；累计
            // 字节设上限，防无结尾 trailer 让连接无限读（评审
            // QA 282）
            let mut trailer_bytes = 0usize;
            loop {
                match reader.read_line().await {
                    Ok(Some(l)) if !l.is_empty() => {
                        trailer_bytes += l.len();
                        if trailer_bytes > 64 * 1024 {
                            return BodyRead::Closed;
                        }
                        continue;
                    }
                    _ => break,
                }
            }
            return BodyRead::Ok(out);
        }
        // 减法形态防溢出：size 是客户端可控的十六进制数，可达
        // usize::MAX，`out.len() + size` 在 release 下回绕绕过
        // 上限（评审 QA 282）
        if size > MAX_BODY_BYTES - out.len() {
            return BodyRead::TooLarge;
        }
        match reader.read_exact_n(size).await {
            Ok(Some(part)) => out.extend_from_slice(&part),
            _ => return BodyRead::Closed,
        }
        // 每块正文后固定跟一个 CRLF
        match reader.read_exact_n(2).await {
            Ok(Some(_)) => {}
            _ => return BodyRead::Closed,
        }
    }
}

/// 取一条消息的文本内容：兼容 OpenAI 的两种形态——纯字符串，或分段数组
/// （[{type:"text",text:"…"},…]，TRAE 等编程工具发的是后者）。
/// 数组时拼接全部 text 段，非文本段（图片等）跳过；v2.6.1 前只认纯字符串，
/// 数组内容被解析成空字符串、空消息发到上游被 422 拒（真机实证）。
/// QA 280 起本地 API 不再按字符数编用量（此前的唯一生产调用点），
/// 本函数仅余单测守护解析口径，网关侧消息规范化在 ai 层。
#[allow(dead_code)]
fn message_content_text(content: Option<&serde_json::Value>) -> String {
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

/// 从请求体组装透传选项（QA 282，A1：底稿姿势）：托管键
/// （messages / model / stream / tools / tool_choice 与三个数值
/// 参数）由网关结构化处理、不进底稿；其余全部顶层字段（stop /
/// response_format / seed / logprobs / max_completion_tokens /
/// stream_options / thinking 等长尾参数）原样进 passthrough 底稿，
/// ai 层组装上游请求体时以底稿为底。数值三项保留既有合法性校验
/// （QA 276 前口径）：合法值走结构化字段、非法值直接丢弃（底稿
/// 也不留，避免同一个键双写打架）。工具声明口径同 QA 276：
/// tools 只收非空数组，tool_choice 与 tools 绑定（无 tools 时
/// 一并丢弃，防上游收到畸形请求体）。
fn gateway_options(v: &serde_json::Value) -> bluelink_services::AiCallOptions {
    let tools = v
        .get("tools")
        .cloned()
        .filter(|t| t.as_array().map(|a| !a.is_empty()).unwrap_or(false));
    // tool_choice 与 tools 绑定（评审 QA 276 二轮 #1）：没有工具声明时
    // 单独的 tool_choice 会让上游收到「无 tools 却有 tool_choice」的
    // 畸形请求体，必须一并丢弃
    let tool_choice = if tools.is_some() {
        v.get("tool_choice").cloned().filter(|t| !t.is_null())
    } else {
        None
    };
    let temperature = v
        .get("temperature")
        .and_then(|t| t.as_f64())
        .map(|t| t as f32)
        .filter(|t| (0.0..=2.0).contains(t));
    let max_tokens = v
        .get("max_tokens")
        .and_then(|t| t.as_u64())
        .and_then(|t| u32::try_from(t).ok())
        .filter(|t| *t > 0);
    let top_p = v
        .get("top_p")
        .and_then(|t| t.as_f64())
        .map(|t| t as f32)
        .filter(|t| (0.0..=1.0).contains(t));
    // 底稿：对象顶层除托管键外全保留；托管键统一摘除（数值三项
    // 无论合法与否都不进底稿——合法值走结构化字段、非法值丢弃）
    const MANAGED: [&str; 8] = [
        "messages",
        "model",
        "stream",
        "tools",
        "tool_choice",
        "temperature",
        "max_tokens",
        "top_p",
    ];
    let mut base = v.as_object().cloned().unwrap_or_default();
    for k in MANAGED {
        base.remove(k);
    }
    // thinking（A6）：对象原样留在底稿里透传上游（assemble 见底稿
    // 有 thinking 就原样保留、不覆写）；这里只按其 type 派生一个
    // 布尔给 opts.thinking，供执行侧的「是否生效」如实回报口径
    // （applied_of）。非对象形态不派生、同样留在底稿透传。
    let thinking = match v.get("thinking") {
        Some(serde_json::Value::Object(o)) => match o.get("type").and_then(|t| t.as_str()) {
            Some("enabled") => Some(true),
            Some("disabled") => Some(false),
            _ => None,
        },
        _ => None,
    };
    bluelink_services::AiCallOptions {
        thinking,
        temperature,
        max_tokens,
        top_p,
        tools,
        tool_choice,
        passthrough: if base.is_empty() {
            None
        } else {
            Some(serde_json::Value::Object(base))
        },
    }
}

/// 出口的结束原因：优先用上游原值（QA 276 起透传上游真值）。
/// 上游确实没给时按流结束实况映射（QA 282，A7 依据）：流能正常
/// 结束而上游未报原因时，实况只有两种——带回了结构化工具调用
/// （客户端必须据此执行工具，只能是 "tool_calls"）或纯文本说完
/// （OpenAI 语义即自然停止 "stop"）；除此之外不许合成其他值。
fn final_finish_reason(upstream: Option<&str>, tool_calls: Option<&serde_json::Value>) -> String {
    if let Some(f) = upstream {
        return f.to_string();
    }
    if tool_calls.is_some() {
        "tool_calls".to_string()
    } else {
        "stop".to_string()
    }
}

/// 组装非流式响应体（纯函数，供单测断言）：有工具调用时按 OpenAI 规范
/// 在 message 里回写结构化 tool_calls；纯聊天时输出与旧版逐字段一致。
/// usage 只回上游真实值（QA 280）：上游没给时整个字段省略——旧版
/// 拿字符数现编（几个字算几个 token），调用方用量显示全错，不许再编。
/// QA 282（A2/A7/A9）：id 与 model 用上游自报真值（没有才退回网关
/// 生成 id 与网关模型名，不冒充）；思考正文以 reasoning_content
/// 回写 message；system_fingerprint 上游给了才带。
fn completion_body(
    model: &str,
    created: u64,
    outcome: &bluelink_services::AiOutcome,
) -> serde_json::Value {
    let mut message = serde_json::json!({"role": "assistant", "content": outcome.text});
    if !outcome.reasoning.is_empty() {
        message["reasoning_content"] = serde_json::json!(outcome.reasoning);
    }
    if let Some(tc) = &outcome.tool_calls {
        message["tool_calls"] = tc.clone();
    }
    let mut body = serde_json::json!({
        "id": outcome.id.as_deref().unwrap_or("chatcmpl-bluelink"),
        "object": "chat.completion",
        "created": created,
        "model": outcome.model.as_deref().unwrap_or(model),
        "choices": [{
            "index": 0,
            "message": message,
            "finish_reason": final_finish_reason(outcome.finish_reason.as_deref(), outcome.tool_calls.as_ref())
        }]
    });
    if let Some(fp) = &outcome.system_fingerprint {
        body["system_fingerprint"] = serde_json::json!(fp);
    }
    if let Some(u) = &outcome.usage {
        body["usage"] = u.to_json();
    }
    body
}

/// 流式通道消息（QA 282）：与服务层 AiStreamEvent 一一对应的事件
/// 流（正文/思考/工具分片/元信息随到随发，出口逐片写出）；Done
/// 带收尾全量（结束原因、用量与元信息权威值）；失败单独一类且
/// 带分型——响应头未发时按上游原样/网关信封回错误，已发头时按
/// A4 口径发 error 事件后直接关流。
enum StreamItem {
    Text(String),
    Reasoning(String),
    ToolFragment(serde_json::Value),
    Meta {
        id: Option<String>,
        model: Option<String>,
        system_fingerprint: Option<String>,
    },
    Done {
        tool_calls: Option<serde_json::Value>,
        finish_reason: Option<String>,
        /// 上游真实用量（QA 280）：出口按客户端 include_usage 决定
        /// 是否补发用量分片；没拿到真值时恒 None、不补发。
        usage: Option<bluelink_ai::AiUsage>,
        id: Option<String>,
        model: Option<String>,
        system_fingerprint: Option<String>,
    },
    Failed(GatewayError),
}

/// 单条消息解析（QA 282，A8）：整条 serde 直解优先——RichMessage
/// 的 extra 底稿会把 name 等未建模字段全数保留；直解失败（缺
/// role、类型不符）才回退手工宽容形态（role 缺省 user、已知字段
/// 逐个取），不因一条坏消息拒整段请求。
fn parse_rich_message(m: &serde_json::Value) -> RichMessage {
    if let Ok(r) = serde_json::from_value::<RichMessage>(m.clone()) {
        return r;
    }
    RichMessage {
        role: m
            .get("role")
            .and_then(|r| r.as_str())
            .unwrap_or("user")
            .to_string(),
        content: m.get("content").cloned(),
        tool_calls: m.get("tool_calls").cloned(),
        tool_call_id: m
            .get("tool_call_id")
            .and_then(|t| t.as_str())
            .map(|t| t.to_string()),
        reasoning_content: m
            .get("reasoning_content")
            .and_then(|t| t.as_str())
            .map(|t| t.to_string()),
        extra: serde_json::Map::new(),
    }
}

async fn chat_completions(
    node: Arc<Node>,
    sock: &mut TcpStream,
    body: &[u8],
) -> std::io::Result<()> {
    let v: serde_json::Value = match serde_json::from_slice(body) {
        Ok(v) => v,
        Err(_) => return respond_error(sock, 400, "请求不是有效 JSON", "invalid_request").await,
    };
    let stream = v.get("stream").and_then(|s| s.as_bool()).unwrap_or(false);
    // 富消息解析（v2.6.2，#13）：content 原样、tool_calls/tool_call_id
    // 完整保留——旧版在这里就压平成纯文本，对端组装时工具调用历史
    // 必然残缺、被上游拒收（TRAE 长历史必 422 的第一现场）。
    // QA 282（A8）：改为整条消息 serde 直解——name 等全部字段经
    // RichMessage.extra 底稿保留，未知 role 原样；直解失败（缺
    // role 等）才回退手工宽容形态。
    let mut msgs: Vec<RichMessage> = Vec::new();
    if let Some(arr) = v.get("messages").and_then(|m| m.as_array()) {
        for m in arr {
            msgs.push(parse_rich_message(m));
        }
    }
    if msgs.is_empty() {
        return respond_error(sock, 400, "messages 为空", "invalid_request").await;
    }
    let opts = gateway_options(&v);
    bluelink_services::log_line(
        "api",
        &format!(
            "本地 API 请求：chat/completions（{} 条消息，流式={}）",
            msgs.len(),
            stream
        ),
    );
    let model = node.gateway_model().await;
    let created = secs_now();

    if !stream {
        let mut sink = |_: &str| {};
        // 断开哨兵（QA 277）：等待上游期间与「客户端是否还在」赛跑。
        // harness 点停止就是断开连接——没有哨兵时网关要等上游整段
        // 生成完才发现人已走了，生成白烧。断开后先触发取消让上游/
        // 宿主立刻停，再给在飞调用一个短窗口优雅收尾（转发路径靠
        // 它发取消帧、摘等待者），超时则随 future 丢弃强行结束。
        let cancel = CancelToken::new();
        let call = node.gateway_chat(&msgs, &opts, &mut sink, Some(cancel.clone()));
        tokio::pin!(call);
        tokio::select! {
            r = &mut call => {
                return match r {
                    Ok(outcome) => {
                        respond_json(sock, 200, &completion_body(&model, created, &outcome))
                            .await
                    }
                    // QA 282（A3）：上游错误原样回（状态码+正文+
                    // Retry-After），网关自身错误才用 502 信封
                    Err(e) => map_gateway_error(e).respond(sock).await,
                };
            }
            _ = wait_disconnect(sock) => {
                cancel.cancel();
                let _ = tokio::time::timeout(std::time::Duration::from_secs(2), &mut call).await;
                return Ok(());
            }
        }
    }

    // 流式：网关增量经无界通道转出（try_send 不丢片），逐条写成 SSE 分块；
    // 完成时工具调用与真实结束原因经 Done 一并带回（QA 276）。
    // 生产任务句柄必须保留（QA 277）：写循环因断连退出后要能立刻
    // 中止它——旧版 spawn 完就撒手，客户端走了它还把上游读完。
    let (tx, mut rx) = tokio::sync::mpsc::unbounded_channel::<StreamItem>();
    let n2 = node.clone();
    let msgs2 = msgs.clone();
    let cancel = CancelToken::new();
    let cancel2 = cancel.clone();
    let mut producer = tokio::spawn(async move {
        let tx2 = tx.clone();
        // 事件版网关（QA 282）：正文/思考/工具分片/元信息随到随转，
        // 出口逐片写出；工具分片已带 index（服务层拼装口径）
        let mut cb = move |ev: bluelink_services::AiStreamEvent| {
            let item = match ev {
                bluelink_services::AiStreamEvent::Text(t) => StreamItem::Text(t),
                bluelink_services::AiStreamEvent::Reasoning(r) => StreamItem::Reasoning(r),
                bluelink_services::AiStreamEvent::ToolCallFragment(f) => {
                    StreamItem::ToolFragment(f)
                }
                bluelink_services::AiStreamEvent::Meta {
                    id,
                    model,
                    system_fingerprint,
                } => StreamItem::Meta {
                    id,
                    model,
                    system_fingerprint,
                },
            };
            let _ = tx2.send(item);
        };
        match n2
            .gateway_chat_events(&msgs2, &opts, &mut cb, Some(cancel2))
            .await
        {
            Ok(outcome) => {
                let _ = tx.send(StreamItem::Done {
                    tool_calls: outcome.tool_calls,
                    finish_reason: outcome.finish_reason,
                    usage: outcome.usage,
                    id: outcome.id,
                    model: outcome.model,
                    system_fingerprint: outcome.system_fingerprint,
                });
            }
            Err(e) => {
                let _ = tx.send(StreamItem::Failed(map_gateway_error(e)));
            }
        }
    });
    // 客户端是否要求流式用量（QA 280）：OpenAI 规范是请求带
    // stream_options.include_usage 才在收尾补发用量分片；没要求
    // 就不发（网关内部仍向上游拿真值，只是不往外发）。
    let want_usage = v
        .pointer("/stream_options/include_usage")
        .and_then(|u| u.as_bool())
        .unwrap_or(false);
    let result = write_stream_response(sock, &mut rx, &model, created, want_usage).await;
    // 无论正常收尾还是写失败：协作取消 + 优雅期收尾（见
    // 收尾生产任务）——绝不许它在客户端离开后把上游生成读完。
    收尾生产任务(&mut producer, &mut rx, &cancel).await;
    result
}

/// 流式生产任务收尾（QA 277 + P01-4）：先协作取消（直连关上游
/// 连接、转发发取消帧），再在 2 秒优雅期内边等边排空通道——
/// 生产任务在令牌生效前还会惯性产出，无界通道没人收就会把这
/// 段增量全堆在内存里；生产任务结束后把通道残余一并排空，
/// 优雅期内仍不退则 abort 兜底。
async fn 收尾生产任务(
    producer: &mut tokio::task::JoinHandle<()>,
    rx: &mut tokio::sync::mpsc::UnboundedReceiver<StreamItem>,
    cancel: &CancelToken,
) {
    cancel.cancel();
    let 收尾 = async {
        loop {
            tokio::select! {
                _ = &mut *producer => break,
                item = rx.recv() => {
                    if item.is_none() {
                        // 发送端全关 = 生产任务已产完，直接等它结束
                        let _ = (&mut *producer).await;
                        break;
                    }
                }
            }
        }
    };
    if tokio::time::timeout(std::time::Duration::from_secs(2), 收尾)
        .await
        .is_err()
    {
        producer.abort();
    }
    // 发送端随生产任务结束全部关闭，try_recv 排到空为止、
    // 不会再有新数据。
    while rx.try_recv().is_ok() {}
}

/// 断开哨兵：盯着客户端套接字，对端关闭（读到 EOF）或出错即
/// 返回。用真读不用 peek（FF01-2）：peek 不消费数据，接收缓冲
/// 里只要躺着未读字节就永远挡住其后的 EOF——对端在请求后多发
/// 过任何字节再正常关闭，peek 哨兵会盯着那几个字节永久失明。
/// 请求体在此之前已读完、响应是 connection: close，后续字节
/// 无主，读掉排空无害；排空后 EOF 自然可见。
/// 已知口径（P01-3/FF01-3，留档）：对端半关闭（SHUT_WR、还留
/// 着读）同样呈现为 EOF、会被判为断开——读侧无法区分半关闭与
/// 全关闭，而全关闭正是哨兵必须抓的情形（上游静默期没有写、
/// 写失败兜底也无从触发），主流 HTTP 客户端亦不在请求后半
/// 关闭，维持 EOF 即断开的判定。
async fn wait_disconnect(sock: &TcpStream) {
    let mut buf = [0u8; 8192];
    loop {
        // 等可读（对端发数据或关闭都会醒来），再 try_read 排空
        if sock.readable().await.is_err() {
            return;
        }
        match sock.try_read(&mut buf) {
            Ok(0) => return,
            Ok(_) => {
                // 每轮排空后必须让步（P01-1）：对端持续灌数据时
                // readable/try_read 永远即时就绪，不让步的话本
                // future 在单次 poll 里无限自转，饿死同一 select
                // 里的网关调用——生成停不下来、取消也轮不到。
                tokio::task::yield_now().await;
            }
            Err(ref e) if e.kind() == std::io::ErrorKind::WouldBlock => {
                tokio::time::sleep(std::time::Duration::from_millis(50)).await;
            }
            Err(_) => return,
        }
    }
}

/// 同步探测单次排空上限（P01-1）：这是同步函数、无从让步，
/// 对端持续灌数据时无界排空会直接占死调用线程。超过上限即
/// 返回「未确认断开」——灌数据的对端本身还活着，未确认是
/// 诚实口径；残余字节留待下一轮探测继续排（断开后的 FIN
/// 终会被排到），真断开另有写失败兜底。
const 探测排空上限: usize = 64 * 1024;

/// 非阻塞探一次客户端是否已断开（FF01-2）：真读排空已到字节——
/// 读到 EOF 或出错即断开；排空后暂无数据（WouldBlock）说明对端
/// 还在。同样不用 peek（不消费、未读字节会永久挡住 EOF）。
/// 半关闭（SHUT_WR）的口径同 wait_disconnect 的留档说明。
fn 客户端已断开(sock: &TcpStream) -> bool {
    let mut buf = [0u8; 8192];
    let mut drained = 0usize;
    loop {
        match sock.try_read(&mut buf) {
            Ok(0) => return true,
            Ok(n) => {
                drained += n;
                if drained >= 探测排空上限 {
                    return false;
                }
            }
            Err(ref e) if e.kind() == std::io::ErrorKind::WouldBlock => return false,
            Err(_) => return true,
        }
    }
}

/// 收一条流式消息的结果：Item 是通道原样结果（None = 生产任务
/// 已结束、通道关闭）；Disconnected 是客户端已经断开。
enum RecvOutcome {
    Item(Option<StreamItem>),
    Disconnected,
}

/// 断开探测的节律（QA 277 + P01-2）。
const 探测间隔: std::time::Duration = std::time::Duration::from_millis(200);

/// 带断开盯哨地收一条（QA 277）：按节律探客户端是否还在（真读
/// 排空探 EOF/出错，见 客户端已断开）。只靠写失败发现断开会
/// 迟到——上游推理期可以长时间没有正文增量，写循环干等期间
/// 客户端走了也无从察觉，harness 点的停止就传不到生产任务
/// 手里。探测必须按时间节律穿插（P01-2）：只在 recv 超时分支
/// 里探的话，上游高频吐增量时 recv 每次即时返回、探测永远轮
/// 不到，断开只剩写失败兜底（滞后一到两次写）。上次探测时刻
/// 由调用方持有、跨多次收消息共享。
async fn recv_or_disconnect(
    sock: &TcpStream,
    rx: &mut tokio::sync::mpsc::UnboundedReceiver<StreamItem>,
    上次探测: &mut std::time::Instant,
) -> RecvOutcome {
    loop {
        if 上次探测.elapsed() >= 探测间隔 {
            *上次探测 = std::time::Instant::now();
            if 客户端已断开(sock) {
                return RecvOutcome::Disconnected;
            }
        }
        // 等到下一个探测时点为止：增量先到就先返回，时点先到
        // 就回环探测——两条路都不会漏掉节律。
        let 等待 = 探测间隔.saturating_sub(上次探测.elapsed());
        if let Ok(item) = tokio::time::timeout(等待, rx.recv()).await {
            return RecvOutcome::Item(item);
        }
    }
}

/// 流式响应写出（从 chat_completions 拆出，QA 277；QA 282 事件版）：
/// 探第一条 → 发响应头 → 逐事件写 SSE（首片带 role、思考走
/// reasoning_content、工具分片逐片、id/model 用上游真值）→ Done
/// 后按 finish → usage → [DONE] 顺序收尾。中途失败（A4）：已发头
/// 时发一条 error 事件后直接关流——不发 finish 分片、不发 [DONE]，
/// 客户端能明确区分出错与说完。任一写失败或客户端断开即返回，
/// 调用方据此中止生产任务。
async fn write_stream_response(
    sock: &mut TcpStream,
    rx: &mut tokio::sync::mpsc::UnboundedReceiver<StreamItem>,
    model: &str,
    created: u64,
    want_usage: bool,
) -> std::io::Result<()> {
    // 先探第一条：若立刻失败且还没发响应头，按错误分型原样回
    // （上游错误回状态码与正文、网关错误回 502 信封，A3）
    let mut 上次探测 = std::time::Instant::now();
    let mut item = match recv_or_disconnect(sock, rx, &mut 上次探测).await {
        RecvOutcome::Item(i) => i,
        RecvOutcome::Disconnected => return Ok(()),
    };
    if let Some(StreamItem::Failed(ge)) = &item {
        let ge = ge.clone();
        return ge.respond(sock).await;
    }
    if item.is_none() {
        // 生产方未发任何条目就关闭通道（异常退出）：还没发响应头，
        // 按网关错误回 502，不许空流冒充 200（评审 QA 282）
        return GatewayError::Message("本地网关内部错误：生成未产生任何输出".into())
            .respond(sock)
            .await;
    }
    sock.write_all(
        b"HTTP/1.1 200 OK\r\ncontent-type: text/event-stream\r\ncache-control: no-cache\r\ntransfer-encoding: chunked\r\nconnection: close\r\n\r\n",
    )
    .await?;
    // 出口身份：Meta/Done 到达前用网关生成 id 与网关模型名占位，
    // 真值到达即换上（同一响应的全部分片同 id 同 model）
    let mut resp_id = "chatcmpl-bluelink".to_string();
    let mut resp_model = model.to_string();
    let mut resp_fp: Option<String> = None;
    let mut started = false; // 首个内容分片是否已发（决定 delta 带不带 role）
    let mut done: Option<(
        Option<serde_json::Value>,
        Option<String>,
        Option<bluelink_ai::AiUsage>,
    )> = None;
    let mut failed: Option<GatewayError> = None;
    // 单个分片的组装：id/model/指纹取当前出口身份
    macro_rules! chunk_json {
        ($delta:expr, $finish:expr) => {{
            let mut c = serde_json::json!({
                "id": resp_id,
                "object": "chat.completion.chunk",
                "created": created,
                "model": resp_model,
                "choices": [{"index": 0, "delta": $delta, "finish_reason": $finish}]
            });
            if let Some(fp) = &resp_fp {
                c["system_fingerprint"] = serde_json::json!(fp);
            }
            c
        }};
    }
    loop {
        match item {
            Some(StreamItem::Meta {
                id,
                model: m,
                system_fingerprint,
            }) => {
                if let Some(i) = id {
                    resp_id = i;
                }
                if let Some(m) = m {
                    resp_model = m;
                }
                if system_fingerprint.is_some() {
                    resp_fp = system_fingerprint;
                }
            }
            Some(StreamItem::Text(delta)) => {
                let delta_json = if started {
                    serde_json::json!({"content": delta})
                } else {
                    started = true;
                    serde_json::json!({"role": "assistant", "content": delta})
                };
                let chunk = chunk_json!(delta_json, serde_json::Value::Null);
                write_sse(sock, &chunk.to_string()).await?;
            }
            Some(StreamItem::Reasoning(r)) => {
                let delta_json = if started {
                    serde_json::json!({"reasoning_content": r})
                } else {
                    started = true;
                    serde_json::json!({"role": "assistant", "reasoning_content": r})
                };
                let chunk = chunk_json!(delta_json, serde_json::Value::Null);
                write_sse(sock, &chunk.to_string()).await?;
            }
            Some(StreamItem::ToolFragment(frag)) => {
                let delta_json = if started {
                    serde_json::json!({"tool_calls": [frag]})
                } else {
                    started = true;
                    serde_json::json!({"role": "assistant", "tool_calls": [frag]})
                };
                let chunk = chunk_json!(delta_json, serde_json::Value::Null);
                write_sse(sock, &chunk.to_string()).await?;
            }
            Some(StreamItem::Done {
                tool_calls,
                finish_reason,
                usage,
                id,
                model: m,
                system_fingerprint,
            }) => {
                if let Some(i) = id {
                    resp_id = i;
                }
                if let Some(m) = m {
                    resp_model = m;
                }
                if system_fingerprint.is_some() {
                    resp_fp = system_fingerprint;
                }
                done = Some((tool_calls, finish_reason, usage));
                break;
            }
            Some(StreamItem::Failed(ge)) => {
                failed = Some(ge);
                break;
            }
            None => {
                // 通道关闭却没等到 Done/Failed：生产方异常退出，
                // 按流中失败发 error 事件，不许补 finish 分片冒充
                // 正常完成（评审 QA 282）
                if done.is_none() && failed.is_none() {
                    failed = Some(GatewayError::Message(
                        "上游流式响应中断：未收到结束标记".into(),
                    ));
                }
                break;
            }
        }
        item = match recv_or_disconnect(sock, rx, &mut 上次探测).await {
            RecvOutcome::Item(i) => i,
            // 客户端已断开：不必再写收尾分块（写了也是失败），
            // 直接返回，调用方随即取消并中止生产任务
            RecvOutcome::Disconnected => return Ok(()),
        };
    }
    if let Some(ge) = failed {
        // A4：流中失败——发 error 事件后直接关流（终止分块），
        // 绝不补 finish 分片与 [DONE] 冒充正常结束
        let _ = write_sse(sock, &ge.sse_payload()).await;
        let _ = sock.write_all(b"0\r\n\r\n").await;
        let _ = sock.flush().await;
        return Ok(());
    }
    let (tool_calls, upstream_finish, usage) = done.unwrap_or((None, None, None));
    // 全程无内容分片（空流正常结束）时结束分片的 delta 也带
    // role，与首片口径一致（评审 QA 282）
    let fin_delta = if started {
        serde_json::json!({})
    } else {
        serde_json::json!({"role": "assistant"})
    };
    let fin = chunk_json!(
        fin_delta,
        serde_json::json!(final_finish_reason(
            upstream_finish.as_deref(),
            tool_calls.as_ref()
        ))
    );
    write_sse(sock, &fin.to_string()).await?;
    // 用量分片（QA 280）：客户端要求了 include_usage 且真值在手时，
    // 按 OpenAI 规范在结束分片之后、[DONE] 之前补一个 choices 为空、
    // 只带 usage 的分片；没要求或没真值都不发（不编数）。
    if want_usage {
        if let Some(u) = &usage {
            let mut uchunk = serde_json::json!({
                "id": resp_id,
                "object": "chat.completion.chunk",
                "created": created,
                "model": resp_model,
                "choices": [],
                "usage": u.to_json()
            });
            if let Some(fp) = &resp_fp {
                uchunk["system_fingerprint"] = serde_json::json!(fp);
            }
            write_sse(sock, &uchunk.to_string()).await?;
        }
    }
    write_sse(sock, "[DONE]").await?;
    sock.write_all(b"0\r\n\r\n").await?;
    sock.flush().await
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn 内容解析兼容数组分段() {
        // 纯字符串（旧形态）
        let v = serde_json::json!("你好");
        assert_eq!(message_content_text(Some(&v)), "你好");
        // 数组分段（TRAE 等编程工具的形态）：text 段拼接、非文本段跳过
        let v = serde_json::json!([
            {"type": "text", "text": "帮我看看"},
            {"type": "image_url", "image_url": {"url": "data:..."}},
            {"type": "text", "text": "这段代码"}
        ]);
        assert_eq!(message_content_text(Some(&v)), "帮我看看这段代码");
        // 缺失/ null / 其它类型：空字符串（不 panic）
        assert_eq!(message_content_text(None), "");
        assert_eq!(message_content_text(Some(&serde_json::Value::Null)), "");
    }

    #[test]
    fn 网关参数只收合法数值() {
        let v = serde_json::json!({"temperature": 0.5, "max_tokens": 256, "top_p": 0.9});
        let o = gateway_options(&v);
        assert_eq!(o.temperature, Some(0.5));
        assert_eq!(o.max_tokens, Some(256));
        assert_eq!(o.top_p, Some(0.9));
        // 越界/缺失一律忽略，不把非法值带给上游
        let v = serde_json::json!({"temperature": 9.9, "max_tokens": 0, "top_p": "x"});
        let o = gateway_options(&v);
        assert_eq!(o.temperature, None);
        assert_eq!(o.max_tokens, None);
        assert_eq!(o.top_p, None);
    }

    #[test]
    fn 工具声明透传与过滤() {
        // 非空 tools 数组 + tool_choice 原样透传（QA 276）
        let tools = serde_json::json!([{"type": "function", "function": {"name": "echo"}}]);
        let v = serde_json::json!({"tools": tools, "tool_choice": "auto"});
        let o = gateway_options(&v);
        assert_eq!(o.tools, Some(tools));
        assert_eq!(o.tool_choice, Some(serde_json::json!("auto")));
        // 空数组 / null / 缺失一律不带（纯聊天请求与旧版一致）
        let v = serde_json::json!({"tools": [], "tool_choice": null});
        let o = gateway_options(&v);
        assert_eq!(o.tools, None);
        assert_eq!(o.tool_choice, None);
        // 评审二轮 #1：tools 为空/缺失时 tool_choice 必须一并丢弃
        let v = serde_json::json!({"tools": [], "tool_choice": "auto"});
        let o = gateway_options(&v);
        assert_eq!(o.tools, None);
        assert_eq!(o.tool_choice, None);
        let v = serde_json::json!({"tool_choice": "auto"});
        let o = gateway_options(&v);
        assert_eq!(o.tool_choice, None);
        let o = gateway_options(&serde_json::json!({}));
        assert_eq!(o.tools, None);
        assert_eq!(o.tool_choice, None);
    }

    fn 样本结果(
        text: &str,
        tool_calls: Option<serde_json::Value>,
        finish_reason: Option<&str>,
    ) -> bluelink_services::AiOutcome {
        bluelink_services::AiOutcome {
            text: text.to_string(),
            thinking_applied: None,
            tool_calls,
            finish_reason: finish_reason.map(|s| s.to_string()),
            usage: None,
            reasoning: String::new(),
            id: None,
            model: None,
            system_fingerprint: None,
        }
    }

    #[test]
    fn 非流式出口回写结构化工具调用() {
        let calls = serde_json::json!([{
            "id": "call_1", "type": "function",
            "function": {"name": "echo", "arguments": "{\"text\":\"hi\"}"}
        }]);
        let out = 样本结果("", Some(calls.clone()), Some("tool_calls"));
        let body = completion_body("m", 1, &out);
        let choice = &body["choices"][0];
        assert_eq!(choice["message"]["tool_calls"], calls);
        assert_eq!(choice["message"]["content"], "");
        assert_eq!(choice["finish_reason"], "tool_calls");
        // 上游没给结束原因时，有工具调用也兜底为 tool_calls（不许写 stop）
        let out = 样本结果("", Some(calls), None);
        let body = completion_body("m", 1, &out);
        assert_eq!(body["choices"][0]["finish_reason"], "tool_calls");
    }

    #[test]
    fn 非流式纯聊天出口与旧版一致() {
        let out = 样本结果("你好", None, None);
        let body = completion_body("m", 1, &out);
        let choice = &body["choices"][0];
        assert_eq!(choice["message"]["content"], "你好");
        assert!(choice["message"].get("tool_calls").is_none());
        assert_eq!(choice["finish_reason"], "stop");
        // 没拿到上游真值时 usage 整个省略（QA 280）：旧版在此按
        // 字符数现编 total=4，正是 harness 用量显示全错的根源
        assert!(body.get("usage").is_none());
    }

    /// QA 280：非流式出口的 usage 必须是上游真值逐项原样，不是字符数。
    #[test]
    fn 非流式出口回上游真实用量() {
        let mut out = 样本结果("你好世界", None, Some("stop"));
        out.usage = Some(bluelink_ai::AiUsage {
            prompt_tokens: 123,
            completion_tokens: 45,
            total_tokens: 168,
            cached_tokens: None,
            raw: None,
        });
        let body = completion_body("m", 1, &out);
        assert_eq!(body["usage"]["prompt_tokens"], 123);
        assert_eq!(body["usage"]["completion_tokens"], 45);
        assert_eq!(body["usage"]["total_tokens"], 168);
        assert!(body["usage"].get("prompt_tokens_details").is_none());
    }

    /// QA 281：非流式出口的 usage 带缓存命中时，必须以 OpenAI
    /// 标准形态 prompt_tokens_details.cached_tokens 原样带出，
    /// 调用方（harness 类）才算得出缓存命中率。
    #[test]
    fn 非流式出口回缓存命中() {
        let mut out = 样本结果("你好世界", None, Some("stop"));
        out.usage = Some(bluelink_ai::AiUsage {
            prompt_tokens: 123,
            completion_tokens: 45,
            total_tokens: 168,
            cached_tokens: Some(96),
            raw: None,
        });
        let body = completion_body("m", 1, &out);
        assert_eq!(body["usage"]["prompt_tokens_details"]["cached_tokens"], 96);
    }

    #[test]
    fn 结束原因透传与兜底口径() {
        let calls = serde_json::json!([
            {"id": "call_1", "type": "function", "function": {"name": "echo", "arguments": "{}"}}
        ]);
        // 上游给了真值就透传真值（QA 282，A7）
        assert_eq!(final_finish_reason(Some("length"), Some(&calls)), "length");
        assert_eq!(
            final_finish_reason(Some("content_filter"), None),
            "content_filter"
        );
        // 上游没给时才按流结束实况映射：有工具调用 → tool_calls，
        // 纯文本说完 → stop（依据见 final_finish_reason 注释）
        assert_eq!(final_finish_reason(None, Some(&calls)), "tool_calls");
        assert_eq!(final_finish_reason(None, None), "stop");
    }

    /// QA 282（A1）：gateway_options 底稿口径——长尾参数全进
    /// passthrough、托管键不进底稿、非法数值三项丢弃不留底稿。
    #[test]
    fn 网关参数底稿全透传() {
        let v = serde_json::json!({
            "messages": [], "model": "x", "stream": true,
            "temperature": 0.5, "max_tokens": 256, "top_p": 0.9,
            "stop": ["。"], "seed": 42, "response_format": {"type": "json_object"},
            "max_completion_tokens": 777, "logprobs": true, "user": "u-1",
            "stream_options": {"include_usage": true, "custom_flag": 1},
            "thinking": {"type": "enabled", "budget_tokens": 1024}
        });
        let o = gateway_options(&v);
        assert_eq!(o.temperature, Some(0.5));
        assert_eq!(o.max_tokens, Some(256));
        assert_eq!(o.top_p, Some(0.9));
        // thinking 对象派生布尔供生效回报，对象本体留在底稿
        assert_eq!(o.thinking, Some(true));
        let p = o.passthrough.expect("应有底稿");
        assert_eq!(p["stop"], serde_json::json!(["。"]));
        assert_eq!(p["seed"], 42);
        assert_eq!(p["response_format"]["type"], "json_object");
        assert_eq!(p["max_completion_tokens"], 777);
        assert_eq!(p["logprobs"], true);
        assert_eq!(p["user"], "u-1");
        assert_eq!(p["stream_options"]["custom_flag"], 1);
        assert_eq!(p["thinking"]["budget_tokens"], 1024);
        // 托管键不进底稿
        for k in [
            "messages",
            "model",
            "stream",
            "temperature",
            "max_tokens",
            "top_p",
        ] {
            assert!(p.get(k).is_none(), "托管键 {k} 不许进底稿");
        }
        // 非法数值：结构化字段不收、底稿也不留（不许双写给上游）
        let v = serde_json::json!({"temperature": 9.9, "max_tokens": 0, "top_p": "x"});
        let o = gateway_options(&v);
        assert_eq!(o.temperature, None);
        assert_eq!(o.max_tokens, None);
        assert_eq!(o.top_p, None);
        assert!(o.passthrough.is_none());
    }

    /// QA 282（A8）：消息解析保留全部字段——name 经 extra 底稿、
    /// 分段数组原样、未知 role 不压平；缺 role 才回退宽容形态。
    #[test]
    fn 消息解析保留全部字段() {
        let m = serde_json::json!({
            "role": "user", "name": "worker-1",
            "content": [{"type": "text", "text": "前"}, {"type": "image_url", "image_url": {"url": "data:..."}}]
        });
        let r = parse_rich_message(&m);
        assert_eq!(r.role, "user");
        assert_eq!(r.extra.get("name"), Some(&serde_json::json!("worker-1")));
        assert!(r.content.as_ref().unwrap().is_array());
        let m = serde_json::json!({"role": "developer", "content": "内部指令"});
        assert_eq!(parse_rich_message(&m).role, "developer");
        // 缺 role：回退形态 role 缺省 user、content 保留
        let m = serde_json::json!({"content": "无角色"});
        let r = parse_rich_message(&m);
        assert_eq!(r.role, "user");
        assert_eq!(r.content, Some(serde_json::json!("无角色")));
    }

    /// QA 282（A2/A7/A9）：非流式出口带思考正文、上游 id/model/
    /// 指纹真值；没给真值时退回网关占位（不冒充）。
    #[test]
    fn 非流式出口带思考与真值元信息() {
        let mut out = 样本结果("答案", None, Some("stop"));
        out.reasoning = "推导过程".to_string();
        out.id = Some("chatcmpl-real".to_string());
        out.model = Some("deepseek-reasoner".to_string());
        out.system_fingerprint = Some("fp_9".to_string());
        let body = completion_body("gateway-model", 1, &out);
        assert_eq!(body["id"], "chatcmpl-real");
        assert_eq!(body["model"], "deepseek-reasoner");
        assert_eq!(body["system_fingerprint"], "fp_9");
        assert_eq!(
            body["choices"][0]["message"]["reasoning_content"],
            "推导过程"
        );
        // 无真值：id 退回占位、model 用网关名、指纹不出现
        let out = 样本结果("答案", None, Some("stop"));
        let body = completion_body("gateway-model", 1, &out);
        assert_eq!(body["id"], "chatcmpl-bluelink");
        assert_eq!(body["model"], "gateway-model");
        assert!(body.get("system_fingerprint").is_none());
        assert!(body["choices"][0]["message"]
            .get("reasoning_content")
            .is_none());
    }

    // ---- QA 277：本地 API 客户端断开必须真中止上游生成 ----

    #[derive(Default)]
    struct 慢桩状态 {
        首片已发: bool,
        客户端已断开: bool,
    }

    /// 慢桩上游：回第一片 SSE 后停住，等客户端（AiClient）关闭连接。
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
            let chunk1 =
                "data: {\"choices\":[{\"delta\":{\"content\":\"第一\"},\"finish_reason\":null}]}\n\n";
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
            let _ = sock.set_read_timeout(Some(std::time::Duration::from_secs(10)));
            let mut byte = [0u8; 1];
            // 只认真 EOF（P02-3）：读超时等错误不是断开证据，
            // unwrap_or(0) 会把错误也当成 0 字节误置位。
            if matches!(sock.read(&mut byte), Ok(0)) {
                st.lock().unwrap().客户端已断开 = true;
            }
        });
        (format!("http://127.0.0.1:{port}"), state)
    }

    /// 延迟桩状态：网关把上游连接关掉（取消并丢弃 AiClient
    /// future）时，桩在等响应期间读到 EOF 即置位（FF02-1：非流式
    /// 断开测试也要有与流式同等的「上游真被关闭」证据）。
    #[derive(Default)]
    struct 延迟桩状态 {
        客户端已断开: bool,
    }

    /// 延迟桩：收下请求后迟迟不回（非流式哨兵测试用）。先以
    /// 10 秒读超时等上游连接关闭——等到 EOF 就记一笔收尾；没
    /// 等到才睡满 30 秒回正常 JSON，保持原延迟语义。
    fn 延迟桩上游() -> (String, Arc<std::sync::Mutex<延迟桩状态>>) {
        use std::io::{Read, Write};
        let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let port = listener.local_addr().unwrap().port();
        let state = Arc::new(std::sync::Mutex::new(延迟桩状态::default()));
        let st = state.clone();
        std::thread::spawn(move || {
            let Ok((mut sock, _)) = listener.accept() else {
                return;
            };
            // 先把请求读全（P02-1）：只读一次时 TCP 分段的残留
            // 字节会留在缓冲里，后面的 1 字节 EOF 探测会读到残
            // 留、误判未断开而白睡满 20 秒，测试假失败。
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
            let _ = sock.set_read_timeout(Some(std::time::Duration::from_secs(10)));
            let mut byte = [0u8; 1];
            if matches!(sock.read(&mut byte), Ok(0)) {
                st.lock().unwrap().客户端已断开 = true;
                return;
            }
            std::thread::sleep(std::time::Duration::from_secs(20));
            let body = r#"{"choices":[{"message":{"role":"assistant","content":"迟到"},"finish_reason":"stop"}]}"#;
            let resp = format!(
                "HTTP/1.1 200 OK\r\ncontent-type: application/json\r\ncontent-length: {}\r\nconnection: close\r\n\r\n{body}",
                body.len()
            );
            let _ = sock.write_all(resp.as_bytes());
            let _ = sock.flush();
        });
        (format!("http://127.0.0.1:{port}"), state)
    }

    async fn 桩节点(地址: String, 流式: bool, 区分: &str) -> Arc<Node> {
        let base =
            std::env::temp_dir().join(format!("bl-qa277-api-{}-{}", 区分, std::process::id()));
        let _ = std::fs::remove_dir_all(&base);
        let node = Node::new(&base, "测试机").expect("建节点");
        node.set_ai_config(Some(bluelink_ai::AiConfig {
            base_url: 地址,
            api_key: "k".into(),
            model: "m".into(),
            stream: 流式,
            ..Default::default()
        }))
        .await;
        node
    }

    async fn 套接字对() -> (TcpStream, TcpStream) {
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let client = TcpStream::connect(addr).await.unwrap();
        let (server, _) = listener.accept().await.unwrap();
        (client, server)
    }

    /// 流式：客户端收到第一块后断开——处理必须迅速收尾，且桩上游
    /// 观察到 AiClient 连接被关闭（生成真被中止，不再白烧）。
    /// 旧版此处生产任务与断开脱钩，要等桩 10 秒超时才散场。
    #[tokio::test]
    async fn 流式断开后中止上游生成() {
        let (addr, stub) = 慢桩上游();
        let node = 桩节点(addr, true, "流式断开").await;
        let (mut client, mut server) = 套接字对().await;
        let body: Vec<u8> =
            r#"{"stream":true,"messages":[{"role":"user","content":"讲个长故事"}]}"#
                .as_bytes()
                .to_vec();
        let task = tokio::spawn(async move { chat_completions(node, &mut server, &body).await });
        // 读到第一条 SSE 数据为止
        let mut got: Vec<u8> = Vec::new();
        let mut buf = [0u8; 4096];
        let deadline = std::time::Instant::now() + std::time::Duration::from_secs(5);
        while !got.windows(5).any(|w| w == b"data:") {
            assert!(std::time::Instant::now() < deadline, "5 秒内应收到首块 SSE");
            let n = tokio::time::timeout(std::time::Duration::from_secs(5), client.read(&mut buf))
                .await
                .expect("读应及时")
                .expect("读不应失败");
            assert!(n > 0, "连接不应提前关闭");
            got.extend_from_slice(&buf[..n]);
        }
        drop(client);
        let _ = tokio::time::timeout(std::time::Duration::from_secs(5), task)
            .await
            .expect("断开后 5 秒内处理必须收尾")
            .expect("任务不应 panic");
        // 上游连接必须被真关闭：桩在 5 秒内读到 EOF
        let deadline = std::time::Instant::now() + std::time::Duration::from_secs(5);
        while !stub.lock().unwrap().客户端已断开 {
            assert!(
                std::time::Instant::now() < deadline,
                "断开后上游连接应被关闭（桩未读到 EOF）"
            );
            tokio::time::sleep(std::time::Duration::from_millis(50)).await;
        }
    }

    /// 非流式：上游 30 秒才回，客户端 300ms 后断开——哨兵必须让
    /// 处理在数秒内收尾，不许等上游整段生成完；且上游连接必须
    /// 被真关闭（FF02-1：与流式测试同等证据力，不只看本地快返）。
    #[tokio::test]
    async fn 非流式断开后立即收尾() {
        let (addr, stub) = 延迟桩上游();
        let node = 桩节点(addr, false, "非流式断开").await;
        let (client, mut server) = 套接字对().await;
        let body: Vec<u8> = r#"{"messages":[{"role":"user","content":"在吗"}]}"#
            .as_bytes()
            .to_vec();
        let task = tokio::spawn(async move { chat_completions(node, &mut server, &body).await });
        tokio::time::sleep(std::time::Duration::from_millis(300)).await;
        drop(client);
        let started = std::time::Instant::now();
        let _ = tokio::time::timeout(std::time::Duration::from_secs(6), task)
            .await
            .expect("哨兵应在 6 秒内收尾（不许等上游 30 秒）")
            .expect("任务不应 panic");
        assert!(started.elapsed() < std::time::Duration::from_secs(6));
        // 上游连接必须被真关闭：桩在 5 秒内读到 EOF
        let deadline = std::time::Instant::now() + std::time::Duration::from_secs(5);
        while !stub.lock().unwrap().客户端已断开 {
            assert!(
                std::time::Instant::now() < deadline,
                "断开后上游连接应被关闭（桩未读到 EOF）"
            );
            tokio::time::sleep(std::time::Duration::from_millis(50)).await;
        }
    }

    /// FF01-2 回归：客户端在请求之后又多发了字节（落在服务端
    /// 接收缓冲、无人消费）再关闭连接——FIN 跟在这几个字节后面。
    /// 旧 peek 哨兵不消费数据、会被这几个字节永久挡住 EOF；真读
    /// 排空的哨兵必须照常收尾，上游连接同样被关闭。
    #[tokio::test]
    async fn 非流式带未读字节断开也能收尾() {
        let (addr, stub) = 延迟桩上游();
        let node = 桩节点(addr, false, "非流式未读字节").await;
        let (mut client, mut server) = 套接字对().await;
        let body: Vec<u8> = r#"{"messages":[{"role":"user","content":"在吗"}]}"#
            .as_bytes()
            .to_vec();
        let task = tokio::spawn(async move { chat_completions(node, &mut server, &body).await });
        tokio::time::sleep(std::time::Duration::from_millis(300)).await;
        client.write_all(b"junk").await.expect("塞字节应成功");
        drop(client);
        let _ = tokio::time::timeout(std::time::Duration::from_secs(6), task)
            .await
            .expect("带未读字节断开也应在 6 秒内收尾")
            .expect("任务不应 panic");
        let deadline = std::time::Instant::now() + std::time::Duration::from_secs(5);
        while !stub.lock().unwrap().客户端已断开 {
            assert!(
                std::time::Instant::now() < deadline,
                "断开后上游连接应被关闭（桩未读到 EOF）"
            );
            tokio::time::sleep(std::time::Duration::from_millis(50)).await;
        }
    }

    /// P01-1 回归：客户端在请求后持续灌数据（协议外行为，如失控
    /// 的 harness）。旧哨兵的排空循环在单次 poll 内无界自旋，
    /// 饿死同一 select 里的网关调用——处理永不收尾、上游永不
    /// 中止（本测试在旧版上会超时失败而非挂死：多线程运行时
    /// 保证测试本体还能跑到断言）。修复后哨兵每轮排空都让步，
    /// 客户端真关闭后照常收尾、上游连接被真关闭。
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn 非流式灌数据不饿死网关调用() {
        let (addr, stub) = 延迟桩上游();
        let node = 桩节点(addr, false, "灌数据").await;
        // 套接字对用 std 搭：客户端要留在测试手里持续灌数据
        let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let 本地 = listener.local_addr().unwrap();
        let client_std = std::net::TcpStream::connect(本地).unwrap();
        let (server_std, _) = listener.accept().unwrap();
        server_std.set_nonblocking(true).unwrap();
        let mut server = TcpStream::from_std(server_std).unwrap();
        let body: Vec<u8> = r#"{"messages":[{"role":"user","content":"在吗"}]}"#
            .as_bytes()
            .to_vec();
        let task = tokio::spawn(async move { chat_completions(node, &mut server, &body).await });
        // 灌数据线程：以最快速度往服务端接收缓冲里塞字节
        let stop = std::sync::Arc::new(std::sync::atomic::AtomicBool::new(false));
        let stop2 = stop.clone();
        let mut flood_sock = client_std.try_clone().unwrap();
        let flood = std::thread::spawn(move || {
            use std::io::Write;
            while !stop2.load(std::sync::atomic::Ordering::Relaxed) {
                if flood_sock.write_all(b"junk").is_err() {
                    break;
                }
            }
        });
        tokio::time::sleep(std::time::Duration::from_millis(800)).await;
        stop.store(true, std::sync::atomic::Ordering::Relaxed);
        let _ = flood.join();
        drop(client_std);
        let _ = tokio::time::timeout(std::time::Duration::from_secs(6), task)
            .await
            .expect("灌数据停止并断开后 6 秒内必须收尾（旧版自旋饿死、永不收尾）")
            .expect("任务不应 panic");
        let deadline = std::time::Instant::now() + std::time::Duration::from_secs(5);
        while !stub.lock().unwrap().客户端已断开 {
            assert!(
                std::time::Instant::now() < deadline,
                "断开后上游连接应被关闭（桩未读到 EOF）"
            );
            tokio::time::sleep(std::time::Duration::from_millis(50)).await;
        }
    }

    /// P01-1 回归（同步版）：客户端已断开是同步函数，旧版在对端
    /// 持续灌数据时无界自转、直接占死调用线程。修复后单次排空
    /// 有上限：灌再多也只排一段就返回「未确认断开」。
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn 同步探测灌数据有界() {
        let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let 本地 = listener.local_addr().unwrap();
        let client_std = std::net::TcpStream::connect(本地).unwrap();
        let (server_std, _) = listener.accept().unwrap();
        server_std.set_nonblocking(true).unwrap();
        let server = TcpStream::from_std(server_std).unwrap();
        let stop = std::sync::Arc::new(std::sync::atomic::AtomicBool::new(false));
        let stop2 = stop.clone();
        let mut flood_sock = client_std.try_clone().unwrap();
        let flood = std::thread::spawn(move || {
            use std::io::Write;
            while !stop2.load(std::sync::atomic::Ordering::Relaxed) {
                if flood_sock.write_all(b"junk").is_err() {
                    break;
                }
            }
        });
        let probe = tokio::spawn(async move { 客户端已断开(&server) });
        let r = tokio::time::timeout(std::time::Duration::from_secs(3), probe).await;
        stop.store(true, std::sync::atomic::Ordering::Relaxed);
        let _ = flood.join();
        drop(client_std);
        let probed = r
            .expect("灌数据时同步探测必须在 3 秒内返回（旧版无界自旋）")
            .expect("探测任务不应 panic");
        assert!(!probed, "灌数据中（对端还活着）不应误判断开");
    }

    /// P01-2 回归：上游高频吐增量时 recv 每次即时返回，旧版只在
    /// 200ms 超时分支做的断开探测永远轮不到——客户端已断开也
    /// 只能等写失败才发现。修复后探测按节律穿插：增量再密，
    /// 断开也应在一个节律量级内被判出（本测试不写套接字，
    /// 写失败兜底无从触发，判出只能来自探测本身）。
    #[tokio::test]
    async fn 高频增量下断开探测照常触发() {
        let (tx, mut rx) = tokio::sync::mpsc::unbounded_channel::<StreamItem>();
        let (client, server) = 套接字对().await;
        let producer = tokio::spawn(async move {
            loop {
                if tx.send(StreamItem::Text("片".into())).is_err() {
                    break;
                }
                tokio::time::sleep(std::time::Duration::from_millis(10)).await;
            }
        });
        drop(client);
        let mut 上次探测 = std::time::Instant::now();
        let started = std::time::Instant::now();
        loop {
            match recv_or_disconnect(&server, &mut rx, &mut 上次探测).await {
                RecvOutcome::Disconnected => break,
                RecvOutcome::Item(_) => {
                    assert!(
                        started.elapsed() < std::time::Duration::from_secs(2),
                        "高频增量下断开应在 2 秒内被探测到，而不是只等写失败"
                    );
                }
            }
        }
        producer.abort();
    }

    /// P01-4 回归：收尾优雅期内生产任务惯性产出的增量必须被
    /// 边等边排空，收尾结束时通道里不许留积压。
    #[tokio::test]
    async fn 流式收尾排空通道() {
        let (tx, mut rx) = tokio::sync::mpsc::unbounded_channel::<StreamItem>();
        let cancel = CancelToken::new();
        let 令牌 = cancel.clone();
        let mut producer = tokio::spawn(async move {
            // 取消后仍惯性产出一批才停（模拟令牌生效延迟）
            let mut sent = 0usize;
            loop {
                if tx.send(StreamItem::Text("x".into())).is_err() {
                    break;
                }
                sent += 1;
                if 令牌.is_cancelled() && sent > 200 {
                    break;
                }
                if sent > 1_000_000 {
                    break;
                }
                tokio::task::yield_now().await;
            }
        });
        // 先收一条，模拟写循环已经开工
        assert!(rx.recv().await.is_some());
        let started = std::time::Instant::now();
        收尾生产任务(&mut producer, &mut rx, &cancel).await;
        assert!(
            started.elapsed() < std::time::Duration::from_secs(3),
            "收尾应在优雅期内完成"
        );
        assert!(rx.try_recv().is_err(), "收尾后通道必须排空，不留积压");
    }

    /// QA 280 用量桩：读全请求后回带已知 usage 的固定 SSE
    /// （内容分片 + 结束分片 + choices 为空的 usage 分片）。
    fn 用量桩上游() -> String {
        use std::io::{Read, Write};
        let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let port = listener.local_addr().unwrap().port();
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
            let sse = concat!(
                "data: {\"choices\":[{\"delta\":{\"content\":\"你好\"},\"finish_reason\":null}]}\n\n",
                "data: {\"choices\":[{\"delta\":{},\"finish_reason\":\"stop\"}]}\n\n",
                "data: {\"choices\":[],\"usage\":{\"prompt_tokens\":432,\"completion_tokens\":21,\"total_tokens\":453}}\n\n",
                "data: [DONE]\n\n"
            );
            let resp = format!(
                "HTTP/1.1 200 OK\r\ncontent-type: text/event-stream\r\ncontent-length: {}\r\nconnection: close\r\n\r\n{sse}",
                sse.len()
            );
            let _ = sock.write_all(resp.as_bytes());
            let _ = sock.flush();
        });
        format!("http://127.0.0.1:{port}")
    }

    /// 跑一轮流式请求并收全响应原文（连接关闭即收完）。
    async fn 跑流式请求(请求体: &str, 区分: &str) -> String {
        let node = 桩节点(用量桩上游(), true, 区分).await;
        let (mut client, mut server) = 套接字对().await;
        let body: Vec<u8> = 请求体.as_bytes().to_vec();
        let task = tokio::spawn(async move { chat_completions(node, &mut server, &body).await });
        let mut got: Vec<u8> = Vec::new();
        let mut buf = [0u8; 4096];
        loop {
            match tokio::time::timeout(std::time::Duration::from_secs(5), client.read(&mut buf))
                .await
            {
                Ok(Ok(0)) => break,
                Ok(Ok(n)) => got.extend_from_slice(&buf[..n]),
                Ok(Err(_)) => break,
                Err(_) => panic!("5 秒内应收完流式响应"),
            }
        }
        let _ = tokio::time::timeout(std::time::Duration::from_secs(5), task)
            .await
            .expect("处理应收尾")
            .expect("任务不应 panic");
        String::from_utf8_lossy(&got).to_string()
    }

    /// QA 280：客户端带 include_usage 时，收尾必须补发 choices
    /// 为空、带真实 usage 的分片，且排在收尾 finish 分片之后、
    /// [DONE] 之前，数值逐项与上游一致（harness 的用量显示就
    /// 读这一片）。
    #[tokio::test]
    async fn 流式带include_usage补发真实用量分片() {
        let resp = 跑流式请求(
            r#"{"stream":true,"stream_options":{"include_usage":true},"messages":[{"role":"user","content":"在吗"}]}"#,
            "用量开",
        )
        .await;
        let upos = resp.find("\"usage\"").expect("应补发用量分片");
        let dpos = resp.find("[DONE]").expect("应有 [DONE]");
        let fpos = resp
            .find("\"finish_reason\":\"stop\"")
            .expect("应有收尾 finish 分片");
        assert!(fpos < upos, "用量分片必须在收尾 finish 分片之后");
        assert!(upos < dpos, "用量分片必须在 [DONE] 之前");
        assert!(resp.contains("\"choices\":[]"), "用量分片 choices 应为空");
        assert!(resp.contains("\"prompt_tokens\":432"));
        assert!(resp.contains("\"completion_tokens\":21"));
        assert!(resp.contains("\"total_tokens\":453"));
    }

    /// QA 280：客户端没要求 include_usage 时不许补发用量分片
    /// （OpenAI 规范口径；网关内部照常向上游拿真值，只是不外发）。
    #[tokio::test]
    async fn 流式未要求include_usage不发用量分片() {
        let resp = 跑流式请求(
            r#"{"stream":true,"messages":[{"role":"user","content":"在吗"}]}"#,
            "用量关",
        )
        .await;
        assert!(resp.contains("[DONE]"));
        assert!(!resp.contains("\"usage\""), "未要求时不应出现 usage");
    }

    /// QA 282（A10）：chunked 请求体必须被完整解出——分块大小行、
    /// 块间 CRLF、0 块与尾部都按规范处理；Content-Length 口径
    /// 不受影响。旧版只认 Content-Length，chunked 体被当空体。
    #[tokio::test]
    async fn chunked请求体完整解出() {
        let (mut client, mut server) = 套接字对().await;
        let writer = tokio::spawn(async move {
            // 两块正文（第一块带 ; 扩展参数），拆两次写模拟分片到达
            client
                .write_all(b"5;ext=1\r\nhello\r\n6\r\n wor")
                .await
                .unwrap();
            client.write_all(b"ld\r\n0\r\n\r\n").await.unwrap();
            client.flush().await.unwrap();
        });
        let body = match read_request_body(&mut server, Vec::new(), 0, true).await {
            BodyRead::Ok(b) => b,
            _ => panic!("chunked 体应完整解出"),
        };
        assert_eq!(body, b"hello world");
        let _ = writer.await;
        // Content-Length 口径照旧（已缓冲字节 + 后续补读拼齐）
        let (mut client, mut server) = 套接字对().await;
        let writer = tokio::spawn(async move {
            client.write_all(b" world").await.unwrap();
            client.flush().await.unwrap();
        });
        let body = match read_request_body(&mut server, b"hello".to_vec(), 11, false).await {
            BodyRead::Ok(b) => b,
            _ => panic!("Content-Length 体应完整读出"),
        };
        assert_eq!(body, b"hello world");
        let _ = writer.await;
    }

    /// QA 282（A10）端到端：经 handle() 发 chunked 编码的完整
    /// 请求，必须正常走到上游并收齐流式响应（旧版在此 400）。
    #[tokio::test]
    async fn chunked请求端到端可用() {
        let node = 桩节点(用量桩上游(), true, "chunked端到端").await;
        let (mut client, server) = 套接字对().await;
        let task = tokio::spawn(async move { handle(node, server).await });
        let payload = r#"{"stream":true,"messages":[{"role":"user","content":"在吗"}]}"#;
        let req = format!(
            "POST /v1/chat/completions HTTP/1.1\r\nhost: 127.0.0.1\r\ncontent-type: application/json\r\ntransfer-encoding: chunked\r\n\r\n{:x}\r\n{}\r\n0\r\n\r\n",
            payload.len(),
            payload
        );
        client.write_all(req.as_bytes()).await.unwrap();
        client.flush().await.unwrap();
        let mut got: Vec<u8> = Vec::new();
        let mut buf = [0u8; 4096];
        loop {
            match tokio::time::timeout(std::time::Duration::from_secs(5), client.read(&mut buf))
                .await
            {
                Ok(Ok(0)) => break,
                Ok(Ok(n)) => got.extend_from_slice(&buf[..n]),
                Ok(Err(_)) => break,
                Err(_) => panic!("5 秒内应收完响应"),
            }
        }
        let _ = tokio::time::timeout(std::time::Duration::from_secs(5), task).await;
        let resp = String::from_utf8_lossy(&got).to_string();
        assert!(resp.contains("200 OK"), "chunked 请求应成功，实际：{resp}");
        assert!(resp.contains("[DONE]"));
    }

    /// 中途断流桩上游（QA 282，A4）：声明一个大 content-length，
    /// 只发一片 SSE 就关连接——客户端读流必然中途出错。
    fn 断流桩上游() -> String {
        use std::io::{Read, Write};
        let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let port = listener.local_addr().unwrap().port();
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
            let piece = "data: {\"choices\":[{\"delta\":{\"content\":\"第一片\"},\"finish_reason\":null}]}\n\n";
            let resp = format!(
                "HTTP/1.1 200 OK\r\ncontent-type: text/event-stream\r\ncontent-length: 99999\r\n\r\n{piece}"
            );
            let _ = sock.write_all(resp.as_bytes());
            let _ = sock.flush();
            // 直接关连接：声明的长度永远到不齐，读流中途失败
            drop(sock);
        });
        format!("http://127.0.0.1:{port}")
    }

    /// QA 282（A4）：流式中途上游断流——客户端必须收到 error
    /// 事件并见流关闭，绝不许出现 finish_reason=stop 与 [DONE]
    /// 冒充正常说完。
    #[tokio::test]
    async fn 流式中途断流发错误事件不冒充完成() {
        let node = 桩节点(断流桩上游(), true, "断流").await;
        let (mut client, mut server) = 套接字对().await;
        let body: Vec<u8> = r#"{"stream":true,"messages":[{"role":"user","content":"在吗"}]}"#
            .as_bytes()
            .to_vec();
        let task = tokio::spawn(async move { chat_completions(node, &mut server, &body).await });
        let mut got: Vec<u8> = Vec::new();
        let mut buf = [0u8; 4096];
        loop {
            match tokio::time::timeout(std::time::Duration::from_secs(5), client.read(&mut buf))
                .await
            {
                Ok(Ok(0)) => break,
                Ok(Ok(n)) => got.extend_from_slice(&buf[..n]),
                Ok(Err(_)) => break,
                Err(_) => panic!("5 秒内应收完（错误收尾也算收完）"),
            }
        }
        let _ = tokio::time::timeout(std::time::Duration::from_secs(5), task)
            .await
            .expect("处理应收尾");
        let resp = String::from_utf8_lossy(&got).to_string();
        assert!(resp.contains("第一片"), "断流前的正文应已送达：{resp}");
        assert!(resp.contains("\"error\""), "必须有 error 事件：{resp}");
        assert!(!resp.contains("[DONE]"), "失败不许发 [DONE]：{resp}");
        assert!(
            !resp.contains("\"finish_reason\":\"stop\""),
            "失败不许伪装 finish stop：{resp}"
        );
    }

    /// QA 282（A2/A7/A9）流式出口形态：首片带 role、思考走
    /// reasoning_content 分片、id/model 用上游真值、指纹透传。
    #[tokio::test]
    async fn 流式出口带思考与真值元信息() {
        let (tx, mut rx) = tokio::sync::mpsc::unbounded_channel::<StreamItem>();
        let (mut client, mut server) = 套接字对().await;
        let producer = tokio::spawn(async move {
            let _ = tx.send(StreamItem::Meta {
                id: Some("chatcmpl-s1".into()),
                model: Some("deepseek-reasoner".into()),
                system_fingerprint: Some("fp_s".into()),
            });
            let _ = tx.send(StreamItem::Reasoning("想一想".into()));
            let _ = tx.send(StreamItem::Text("答案".into()));
            let _ = tx.send(StreamItem::Done {
                tool_calls: None,
                finish_reason: Some("stop".into()),
                usage: None,
                id: Some("chatcmpl-s1".into()),
                model: Some("deepseek-reasoner".into()),
                system_fingerprint: Some("fp_s".into()),
            });
        });
        let task = tokio::spawn(async move {
            write_stream_response(&mut server, &mut rx, "gateway-model", 1, false).await
        });
        let mut got: Vec<u8> = Vec::new();
        let mut buf = [0u8; 4096];
        loop {
            match tokio::time::timeout(std::time::Duration::from_secs(5), client.read(&mut buf))
                .await
            {
                Ok(Ok(0)) => break,
                Ok(Ok(n)) => got.extend_from_slice(&buf[..n]),
                Ok(Err(_)) => break,
                Err(_) => panic!("5 秒内应收完流式响应"),
            }
        }
        let _ = producer.await;
        let _ = task.await;
        let resp = String::from_utf8_lossy(&got).to_string();
        assert!(
            resp.contains("\"id\":\"chatcmpl-s1\""),
            "id 用上游真值：{resp}"
        );
        assert!(
            resp.contains("\"model\":\"deepseek-reasoner\""),
            "model 用实际执行模型：{resp}"
        );
        assert!(resp.contains("\"system_fingerprint\":\"fp_s\""));
        assert!(
            resp.contains("\"role\":\"assistant\""),
            "首片应带 role：{resp}"
        );
        assert!(
            resp.contains("\"reasoning_content\":\"想一想\""),
            "思考应走 reasoning_content 分片：{resp}"
        );
        assert!(resp.contains("\"content\":\"答案\""));
        assert!(resp.contains("[DONE]"));
    }

    /// 评审 QA 282 补强：工具分片逐片到达出口、首片带 role、
    /// 结束原因按实况为 tool_calls、全分片 id 一致。
    #[tokio::test]
    async fn 流式工具分片逐片转发形态() {
        let (tx, mut rx) = tokio::sync::mpsc::unbounded_channel::<StreamItem>();
        let (mut client, mut server) = 套接字对().await;
        let producer = tokio::spawn(async move {
            let _ = tx.send(StreamItem::Meta {
                id: Some("chatcmpl-t1".into()),
                model: Some("deepseek-chat".into()),
                system_fingerprint: None,
            });
            let _ = tx.send(StreamItem::ToolFragment(serde_json::json!({
                "index": 0,
                "id": "call_1",
                "type": "function",
                "function": {"name": "bash", "arguments": ""}
            })));
            let _ = tx.send(StreamItem::ToolFragment(serde_json::json!({
                "index": 0,
                "function": {"arguments": "echo-hi"}
            })));
            let _ = tx.send(StreamItem::Done {
                tool_calls: Some(serde_json::json!([{
                    "index": 0,
                    "id": "call_1",
                    "type": "function",
                    "function": {"name": "bash", "arguments": "echo-hi"}
                }])),
                finish_reason: None,
                usage: None,
                id: Some("chatcmpl-t1".into()),
                model: Some("deepseek-chat".into()),
                system_fingerprint: None,
            });
        });
        let task = tokio::spawn(async move {
            write_stream_response(&mut server, &mut rx, "gateway-model", 1, false).await
        });
        let mut got: Vec<u8> = Vec::new();
        let mut buf = [0u8; 4096];
        loop {
            match tokio::time::timeout(std::time::Duration::from_secs(5), client.read(&mut buf))
                .await
            {
                Ok(Ok(0)) => break,
                Ok(Ok(n)) => got.extend_from_slice(&buf[..n]),
                Ok(Err(_)) => break,
                Err(_) => panic!("5 秒内应收完流式响应"),
            }
        }
        let _ = producer.await;
        let _ = task.await;
        let resp = String::from_utf8_lossy(&got).to_string();
        assert!(resp.contains("bash"), "工具名分片应到达");
        assert!(resp.contains("echo-hi"), "工具参数分片应逐片到达");
        assert!(resp.contains("assistant"), "首片应带 role");
        assert!(
            resp.contains("\"finish_reason\":\"tool_calls\""),
            "结束原因应按实况为 tool_calls"
        );
        assert!(
            resp.matches("chatcmpl-t1").count() >= 3,
            "全分片 id 应一致用上游真值"
        );
        assert!(resp.contains("[DONE]"));
    }

    /// 评审 QA 282：生产方发了一片正文后异常退出（通道关闭、无
    /// Done/Failed）——出口发 error 事件收尾，不许补 finish 冒充
    /// 正常完成。
    #[tokio::test]
    async fn 流式无收尾关闭发错误不冒充完成() {
        let (tx, mut rx) = tokio::sync::mpsc::unbounded_channel::<StreamItem>();
        let (mut client, mut server) = 套接字对().await;
        let producer = tokio::spawn(async move {
            let _ = tx.send(StreamItem::Text("半截".into()));
            // tx 随任务结束被 drop：无 Done 无 Failed
        });
        let task = tokio::spawn(async move {
            write_stream_response(&mut server, &mut rx, "gateway-model", 1, false).await
        });
        let mut got: Vec<u8> = Vec::new();
        let mut buf = [0u8; 4096];
        loop {
            match tokio::time::timeout(std::time::Duration::from_secs(5), client.read(&mut buf))
                .await
            {
                Ok(Ok(0)) => break,
                Ok(Ok(n)) => got.extend_from_slice(&buf[..n]),
                Ok(Err(_)) => break,
                Err(_) => panic!("5 秒内应收完流式响应"),
            }
        }
        let _ = producer.await;
        let _ = task.await;
        let resp = String::from_utf8_lossy(&got).to_string();
        assert!(resp.contains("半截"), "已发正文应送达");
        assert!(resp.contains("error"), "必须有 error 事件");
        assert!(!resp.contains("[DONE]"), "失败不许发 [DONE]");
        assert!(
            !resp.contains("\"finish_reason\":\"stop\""),
            "失败不许伪装 finish stop"
        );
    }

    /// 评审 QA 282：生产方未发任何条目就关闭通道——还没发响应头，
    /// 直接回 502，不许空流冒充 200。
    #[tokio::test]
    async fn 流式空通道关闭回502() {
        let (tx, mut rx) = tokio::sync::mpsc::unbounded_channel::<StreamItem>();
        drop(tx);
        let (mut client, mut server) = 套接字对().await;
        let task = tokio::spawn(async move {
            write_stream_response(&mut server, &mut rx, "gateway-model", 1, false).await
        });
        let mut got: Vec<u8> = Vec::new();
        let mut buf = [0u8; 4096];
        loop {
            match tokio::time::timeout(std::time::Duration::from_secs(5), client.read(&mut buf))
                .await
            {
                Ok(Ok(0)) => break,
                Ok(Ok(n)) => got.extend_from_slice(&buf[..n]),
                Ok(Err(_)) => break,
                Err(_) => panic!("5 秒内应收完响应"),
            }
        }
        let _ = task.await;
        let resp = String::from_utf8_lossy(&got).to_string();
        assert!(
            resp.starts_with("HTTP/1.1 502"),
            "空通道应回 502 而非 200 空流"
        );
    }

    // ---- QA 283 编码/边界专项 ----

    /// QA 283 请求侧：含多字节文本的请求体以 chunked 编码发送，
    /// 整条 chunked 线缆字节流在每一个字节偏移切成两段写出（切口
    /// 落在块大小行、CRLF、多字节字符中间都算），read_request_body
    /// 解出的请求体必须逐字节等于原 payload；Content-Length 口径
    /// 同样逐偏移切分验证（与 QA 282 的 A10 实现联动）。
    #[tokio::test]
    async fn qa283_chunked请求体每字节偏移切分() {
        let payload: Vec<u8> = "{\"messages\":[{\"role\":\"user\",\"content\":\"汉🙂🚀问\"}]}"
            .as_bytes()
            .to_vec();
        // chunked 线缆：payload 本身再分两块（切点取 payload 中段）
        let mid = payload.len() / 2;
        let mut wire: Vec<u8> = Vec::new();
        wire.extend_from_slice(format!("{:x}\r\n", mid).as_bytes());
        wire.extend_from_slice(&payload[..mid]);
        wire.extend_from_slice(b"\r\n");
        wire.extend_from_slice(format!("{:x}\r\n", payload.len() - mid).as_bytes());
        wire.extend_from_slice(&payload[mid..]);
        wire.extend_from_slice(b"\r\n0\r\n\r\n");
        for cut in 0..=wire.len() {
            let (mut client, mut server) = 套接字对().await;
            let (first, second) = (wire[..cut].to_vec(), wire[cut..].to_vec());
            let writer = tokio::spawn(async move {
                client.write_all(&first).await.unwrap();
                client.flush().await.unwrap();
                tokio::time::sleep(std::time::Duration::from_millis(1)).await;
                client.write_all(&second).await.unwrap();
                client.flush().await.unwrap();
            });
            let body = match read_request_body(&mut server, Vec::new(), 0, true).await {
                BodyRead::Ok(b) => b,
                _ => panic!("切口 {cut} chunked 体应完整解出"),
            };
            assert_eq!(body, payload, "切口 {cut} chunked 请求体不一致");
            assert!(
                !String::from_utf8(body).unwrap().contains('\u{FFFD}'),
                "切口 {cut} 请求体出现替换符"
            );
            let _ = writer.await;
        }
        // Content-Length 口径：payload 逐偏移两段写出、reader 补读拼齐
        for cut in 0..=payload.len() {
            let (mut client, mut server) = 套接字对().await;
            let (first, second) = (payload[..cut].to_vec(), payload[cut..].to_vec());
            let writer = tokio::spawn(async move {
                client.write_all(&first).await.unwrap();
                client.flush().await.unwrap();
                tokio::time::sleep(std::time::Duration::from_millis(1)).await;
                client.write_all(&second).await.unwrap();
                client.flush().await.unwrap();
            });
            let body = match read_request_body(&mut server, Vec::new(), payload.len(), false).await
            {
                BodyRead::Ok(b) => b,
                _ => panic!("切口 {cut} Content-Length 体应完整读出"),
            };
            assert_eq!(body, payload, "切口 {cut} Content-Length 请求体不一致");
            let _ = writer.await;
        }
    }

    /// QA 283 通用桩上游：收一次请求后按给定正文/类型回一次。
    fn qa283桩上游(正文: String, 内容类型: &str) -> String {
        use std::io::{Read, Write};
        let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let port = listener.local_addr().unwrap().port();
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
            let resp = format!(
                "HTTP/1.1 200 OK\r\ncontent-type: {ctype}\r\ncontent-length: {}\r\nconnection: close\r\n\r\n{正文}",
                正文.len()
            );
            let _ = sock.write_all(resp.as_bytes());
            let _ = sock.flush();
        });
        format!("http://127.0.0.1:{port}")
    }

    async fn qa283读全部(client: &mut TcpStream) -> Vec<u8> {
        let mut got: Vec<u8> = Vec::new();
        let mut buf = [0u8; 4096];
        loop {
            match tokio::time::timeout(std::time::Duration::from_secs(5), client.read(&mut buf))
                .await
            {
                Ok(Ok(0)) => break,
                Ok(Ok(n)) => got.extend_from_slice(&buf[..n]),
                Ok(Err(_)) => break,
                Err(_) => panic!("5 秒内应收完响应"),
            }
        }
        got
    }

    /// QA 283 本地 API 流式出口端到端：上游 SSE 的正文/思考/工具
    /// 参数全载多字节与转义，客户端从网关 SSE 出口拼出的正文、
    /// 思考与工具参数必须逐字节等于原文、整段响应 U+FFFD 为 0
    /// （响应字节先过严格 UTF-8 校验，lossy 读法不许掩盖乱码）。
    #[tokio::test]
    async fn qa283_流式出口多字节不乱码() {
        let 正文 = "正文汉🙂🚀答";
        let 思考 = "思考🧠汉推导";
        let 参数 = "{\"text\":\"汉🙂\\\"引\\\"\\\\径\\n行\"}";
        let 参数切 = 参数.char_indices().nth(9).map(|(i, _)| i).unwrap();
        let line = |delta: serde_json::Value, finish: serde_json::Value| serde_json::json!({"choices":[{"delta":delta,"finish_reason":finish}]});
        let mut sse = String::new();
        for v in [
            line(
                serde_json::json!({"reasoning_content":思考,"content":正文,"tool_calls":[{"index":0,"id":"call_1","type":"function","function":{"name":"echo","arguments":&参数[..参数切]}}]}),
                serde_json::Value::Null,
            ),
            line(
                serde_json::json!({"tool_calls":[{"index":0,"function":{"arguments":&参数[参数切..]}}]}),
                serde_json::Value::Null,
            ),
            line(serde_json::json!({}), serde_json::json!("tool_calls")),
        ] {
            sse.push_str(&format!("data: {v}\n\n"));
        }
        sse.push_str("data: [DONE]\n\n");
        let node = 桩节点(qa283桩上游(sse, "text/event-stream"), true, "qa283流式出口").await;
        let (mut client, mut server) = 套接字对().await;
        let body: Vec<u8> = r#"{"stream":true,"messages":[{"role":"user","content":"查汉🙂"}]}"#
            .as_bytes()
            .to_vec();
        let task = tokio::spawn(async move { chat_completions(node, &mut server, &body).await });
        let got = qa283读全部(&mut client).await;
        let _ = tokio::time::timeout(std::time::Duration::from_secs(5), task)
            .await
            .expect("处理应收尾");
        let resp = String::from_utf8(got).expect("网关出口响应必须是合法 UTF-8");
        assert!(!resp.contains('\u{FFFD}'), "流式出口出现替换符：{resp}");
        // 逐个 SSE 分片拼装对账
        let mut text = String::new();
        let mut reasoning = String::new();
        let mut args = String::new();
        for raw in resp.split("\r\n") {
            let Some(data) = raw.strip_prefix("data: ") else {
                continue;
            };
            let data = data.trim();
            if data == "[DONE]" {
                continue;
            }
            let v: serde_json::Value = serde_json::from_str(data)
                .unwrap_or_else(|_| panic!("出口分片应为合法 JSON：{data}"));
            let delta = &v["choices"][0]["delta"];
            if let Some(c) = delta["content"].as_str() {
                text.push_str(c);
            }
            if let Some(r) = delta["reasoning_content"].as_str() {
                reasoning.push_str(r);
            }
            if let Some(arr) = delta["tool_calls"].as_array() {
                for f in arr {
                    if let Some(a) = f["function"]["arguments"].as_str() {
                        args.push_str(a);
                    }
                }
            }
        }
        assert_eq!(text, 正文, "流式出口正文不一致");
        assert_eq!(reasoning, 思考, "流式出口思考不一致");
        assert_eq!(args, 参数, "流式出口工具参数不一致");
    }

    /// QA 283 本地 API 非流式出口端到端：完整 JSON 响应里的正文/
    /// 思考/工具参数逐字节等于上游原文、响应 U+FFFD 为 0。
    #[tokio::test]
    async fn qa283_非流式出口多字节不乱码() {
        let 正文 = "正文汉🙂🚀答";
        let 思考 = "思考🧠汉推导";
        let 参数 = "{\"text\":\"汉🙂\\\"引\\\"\\\\径\\n行\"}";
        let body_json = serde_json::json!({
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
        let node = 桩节点(
            qa283桩上游(body_json, "application/json"),
            false,
            "qa283非流式出口",
        )
        .await;
        let (mut client, mut server) = 套接字对().await;
        let body: Vec<u8> = r#"{"messages":[{"role":"user","content":"查汉🙂"}]}"#
            .as_bytes()
            .to_vec();
        let task = tokio::spawn(async move { chat_completions(node, &mut server, &body).await });
        let got = qa283读全部(&mut client).await;
        let _ = tokio::time::timeout(std::time::Duration::from_secs(5), task)
            .await
            .expect("处理应收尾");
        let resp = String::from_utf8(got).expect("网关出口响应必须是合法 UTF-8");
        assert!(!resp.contains('\u{FFFD}'), "非流式出口出现替换符：{resp}");
        let pos = resp.find("\r\n\r\n").expect("应有响应头分隔");
        let v: serde_json::Value =
            serde_json::from_str(&resp[pos + 4..]).expect("出口正文应为合法 JSON");
        assert_eq!(v["choices"][0]["message"]["content"], 正文);
        assert_eq!(v["choices"][0]["message"]["reasoning_content"], 思考);
        assert_eq!(
            v["choices"][0]["message"]["tool_calls"][0]["function"]["arguments"],
            参数
        );
    }

    /// P1-1：读到响应头结束（或连接关闭），带总时限；返回已读字节。
    async fn 读响应头(client: &mut TcpStream, secs: u64) -> Vec<u8> {
        let mut got: Vec<u8> = Vec::new();
        let mut buf = [0u8; 4096];
        let _ = tokio::time::timeout(std::time::Duration::from_secs(secs), async {
            loop {
                match client.read(&mut buf).await {
                    Ok(0) => break,
                    Ok(n) => {
                        got.extend_from_slice(&buf[..n]);
                        if got.windows(4).any(|w| w == b"\r\n\r\n") {
                            break;
                        }
                    }
                    Err(_) => break,
                }
            }
        })
        .await;
        got
    }

    /// P1-1：常量时间比较只看值对不对（时序性质是结构保证：
    /// 单遍异或累加、无提前返回，无法用单测直接量时间）。
    #[test]
    fn 常量时间比较口径() {
        assert!(constant_time_eq(b"abc", b"abc"));
        assert!(constant_time_eq(b"", b""));
        assert!(!constant_time_eq(b"abc", b"abd"));
        assert!(!constant_time_eq(b"abc", b"ab"));
        assert!(!constant_time_eq(b"ab", b"abc"));
        assert!(!constant_time_eq(b"", b"a"));
        assert!(!constant_time_eq(b"Bearer secret", b"Bearer secreu"));
        assert!(constant_time_eq(
            b"Bearer test-secret",
            b"Bearer test-secret"
        ));
    }

    /// P1-1：回环 Host 白名单。
    #[test]
    fn 回环主机白名单() {
        assert!(is_allowed_host("127.0.0.1"));
        assert!(is_allowed_host("127.0.0.1:8321"));
        assert!(is_allowed_host("localhost"));
        assert!(is_allowed_host("localhost:8321"));
        assert!(is_allowed_host("LOCALHOST:8321"));
        assert!(is_allowed_host("  127.0.0.1  "));
        assert!(!is_allowed_host("evil.example.com"));
        assert!(!is_allowed_host("127.0.0.1:9999"));
        assert!(!is_allowed_host("127.0.0.2"));
        assert!(!is_allowed_host(""));
    }

    /// P1-1：请求头解析拒绝非法 Content-Length；缺失记为 None。
    #[test]
    fn 请求头解析拒绝非法长度() {
        let base = "POST /v1/chat/completions HTTP/1.1\r\nhost: 127.0.0.1\r\n";
        // 非数字
        let e = parse_request_head(&format!("{base}content-length: abc\r\n\r\n")).unwrap_err();
        assert_eq!(e.code, 400);
        // 负数
        let e = parse_request_head(&format!("{base}content-length: -5\r\n\r\n")).unwrap_err();
        assert_eq!(e.code, 400);
        // 溢出
        let e = parse_request_head(&format!(
            "{base}content-length: 99999999999999999999999\r\n\r\n"
        ))
        .unwrap_err();
        assert_eq!(e.code, 400);
        // 空值
        let e = parse_request_head(&format!("{base}content-length:\r\n\r\n")).unwrap_err();
        assert_eq!(e.code, 400);
        // 重复且不一致
        let e = parse_request_head(&format!(
            "{base}content-length: 5\r\ncontent-length: 6\r\n\r\n"
        ))
        .unwrap_err();
        assert_eq!(e.code, 400);
        // 重复且一致容忍
        let h = parse_request_head(&format!(
            "{base}content-length: 5\r\ncontent-length: 5\r\n\r\n"
        ))
        .unwrap();
        assert_eq!(h.content_length, Some(5));
        // 缺失记为 None（由调用方按方法决定是否要求）
        let h = parse_request_head("GET /v1/models HTTP/1.1\r\nhost: 127.0.0.1\r\n\r\n").unwrap();
        assert_eq!(h.content_length, None);
        assert_eq!(h.method, "GET");
        assert_eq!(h.path, "/v1/models");
        // chunked 标志与鉴权头照常解析
        let h = parse_request_head(&format!(
            "{base}transfer-encoding: chunked\r\nauthorization: Bearer x\r\n\r\n"
        ))
        .unwrap();
        assert!(h.chunked);
        assert_eq!(h.authorization, "Bearer x");
    }

    /// P1-1：设了 key 后只发请求头（宣称 100 字节体、故意不发
    /// body），3 秒内必须收到 401——旧代码先读体会等 body 而超时。
    #[tokio::test]
    async fn 未鉴权不读请求体直接401() {
        let node = 桩节点(用量桩上游(), false, "鉴权前置").await;
        node.storage
            .set_setting("local_api_key", "test-secret")
            .expect("设 key");
        let (mut client, server) = 套接字对().await;
        let task = tokio::spawn(async move { handle(node, server).await });
        client
            .write_all(
                b"POST /v1/chat/completions HTTP/1.1\r\nhost: 127.0.0.1\r\ncontent-type: application/json\r\ncontent-length: 100\r\n\r\n",
            )
            .await
            .unwrap();
        client.flush().await.unwrap();
        let got = 读响应头(&mut client, 3).await;
        let resp = String::from_utf8_lossy(&got).to_string();
        assert!(resp.contains("401"), "未鉴权应 3 秒内回 401，实际：{resp}");
        let _ = tokio::time::timeout(std::time::Duration::from_secs(3), task)
            .await
            .expect("处理应收尾");
    }

    /// P1-1：正确密钥放行，不回归。
    #[tokio::test]
    async fn 正确密钥放行() {
        let node = 桩节点(用量桩上游(), false, "正确密钥").await;
        node.storage
            .set_setting("local_api_key", "test-secret")
            .expect("设 key");
        let (mut client, server) = 套接字对().await;
        let task = tokio::spawn(async move { handle(node, server).await });
        client
            .write_all(
                b"GET /v1/models HTTP/1.1\r\nhost: 127.0.0.1\r\nauthorization: Bearer test-secret\r\n\r\n",
            )
            .await
            .unwrap();
        client.flush().await.unwrap();
        let got = 读响应头(&mut client, 3).await;
        let resp = String::from_utf8_lossy(&got).to_string();
        assert!(resp.contains("200 OK"), "正确密钥应放行，实际：{resp}");
        let _ = tokio::time::timeout(std::time::Duration::from_secs(3), task)
            .await
            .expect("处理应收尾");
    }

    /// P1-1：非法 Host 不发 body 即回 400。
    #[tokio::test]
    async fn 非法主机直接400() {
        let node = 桩节点(用量桩上游(), false, "非法主机").await;
        let (mut client, server) = 套接字对().await;
        let task = tokio::spawn(async move { handle(node, server).await });
        client
            .write_all(b"GET /v1/models HTTP/1.1\r\nhost: evil.example.com\r\n\r\n")
            .await
            .unwrap();
        client.flush().await.unwrap();
        let got = 读响应头(&mut client, 3).await;
        let resp = String::from_utf8_lossy(&got).to_string();
        assert!(resp.contains("400"), "非法 Host 应回 400，实际：{resp}");
        let _ = tokio::time::timeout(std::time::Duration::from_secs(3), task)
            .await
            .expect("处理应收尾");
    }

    /// P1-1：缺 Host 直接 400。
    #[tokio::test]
    async fn 缺主机直接400() {
        let node = 桩节点(用量桩上游(), false, "缺主机").await;
        let (mut client, server) = 套接字对().await;
        let task = tokio::spawn(async move { handle(node, server).await });
        client
            .write_all(b"GET /v1/models HTTP/1.1\r\n\r\n")
            .await
            .unwrap();
        client.flush().await.unwrap();
        let got = 读响应头(&mut client, 3).await;
        let resp = String::from_utf8_lossy(&got).to_string();
        assert!(resp.contains("400"), "缺 Host 应回 400，实际：{resp}");
        let _ = tokio::time::timeout(std::time::Duration::from_secs(3), task)
            .await
            .expect("处理应收尾");
    }

    /// P1-1：非法 Content-Length 不发 body 即回 400。
    #[tokio::test]
    async fn 非法请求体长度直接400() {
        let node = 桩节点(用量桩上游(), false, "非法长度").await;
        let (mut client, server) = 套接字对().await;
        let task = tokio::spawn(async move { handle(node, server).await });
        client
            .write_all(
                b"POST /v1/chat/completions HTTP/1.1\r\nhost: 127.0.0.1\r\ncontent-type: application/json\r\ncontent-length: abc\r\n\r\n",
            )
            .await
            .unwrap();
        client.flush().await.unwrap();
        let got = 读响应头(&mut client, 3).await;
        let resp = String::from_utf8_lossy(&got).to_string();
        assert!(resp.contains("400"), "非法 CL 应回 400，实际：{resp}");
        let _ = tokio::time::timeout(std::time::Duration::from_secs(3), task)
            .await
            .expect("处理应收尾");
    }

    /// P1-1：POST 缺 Content-Length 且非 chunked 直接 400。
    #[tokio::test]
    async fn 提交缺长度直接400() {
        let node = 桩节点(用量桩上游(), false, "缺长度").await;
        let (mut client, server) = 套接字对().await;
        let task = tokio::spawn(async move { handle(node, server).await });
        client
            .write_all(
                b"POST /v1/chat/completions HTTP/1.1\r\nhost: 127.0.0.1\r\ncontent-type: application/json\r\n\r\n",
            )
            .await
            .unwrap();
        client.flush().await.unwrap();
        let got = 读响应头(&mut client, 3).await;
        let resp = String::from_utf8_lossy(&got).to_string();
        assert!(resp.contains("400"), "POST 缺 CL 应回 400，实际：{resp}");
        let _ = tokio::time::timeout(std::time::Duration::from_secs(3), task)
            .await
            .expect("处理应收尾");
    }

    /// P1-1：只建连接、一个字节不发，200ms 头超时后 3 秒内应收到 408。
    #[tokio::test]
    async fn 请求头超时回408() {
        let node = 桩节点(用量桩上游(), false, "头超时").await;
        let (mut client, server) = 套接字对().await;
        let task = tokio::spawn(async move {
            handle_with_timeouts(
                node,
                server,
                std::time::Duration::from_millis(200),
                std::time::Duration::from_millis(200),
            )
            .await
        });
        let got = 读响应头(&mut client, 3).await;
        let resp = String::from_utf8_lossy(&got).to_string();
        assert!(resp.contains("408"), "头超时应回 408，实际：{resp}");
        let _ = tokio::time::timeout(std::time::Duration::from_secs(3), task)
            .await
            .expect("处理应收尾");
    }

    /// P1-1：宣称 100 字节体只发 10 字节就停住，200ms 体超时后
    /// 3 秒内应收到 408。
    #[tokio::test]
    async fn 请求体超时回408() {
        let node = 桩节点(用量桩上游(), false, "体超时").await;
        let (mut client, server) = 套接字对().await;
        let task = tokio::spawn(async move {
            handle_with_timeouts(
                node,
                server,
                std::time::Duration::from_secs(5),
                std::time::Duration::from_millis(200),
            )
            .await
        });
        client
            .write_all(
                b"POST /v1/chat/completions HTTP/1.1\r\nhost: 127.0.0.1\r\ncontent-type: application/json\r\ncontent-length: 100\r\n\r\n0123456789",
            )
            .await
            .unwrap();
        client.flush().await.unwrap();
        let got = 读响应头(&mut client, 3).await;
        let resp = String::from_utf8_lossy(&got).to_string();
        assert!(resp.contains("408"), "体超时应回 408，实际：{resp}");
        let _ = tokio::time::timeout(std::time::Duration::from_secs(3), task)
            .await
            .expect("处理应收尾");
    }

    /// P1-1：cap=1 的信号量 + 延迟桩占住唯一许可，第二连接 GET
    /// 应回 503。先等连接 1 占住许可（轮询信号量），再测连接 2：
    /// 否则 CI 负载下 accept 慢，连接 2 可能先拿到许可而得 200，
    /// 重试 10 次（2 秒）仍不够，测试抖动失败。
    #[tokio::test]
    async fn 并发超限回503() {
        let (addr, _stub) = 延迟桩上游();
        let node = 桩节点(addr, false, "并发上限").await;
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let port = listener.local_addr().unwrap().port();
        let sem = Arc::new(tokio::sync::Semaphore::new(1));
        let serve_task = tokio::spawn(serve(listener, node.clone(), sem.clone()));
        // 连接 1：发有效 POST，上游 20 秒以上才回，占住唯一许可
        let mut c1 = TcpStream::connect(("127.0.0.1", port)).await.unwrap();
        let body = r#"{"messages":[{"role":"user","content":"在吗"}]}"#;
        c1.write_all(
            format!(
                "POST /v1/chat/completions HTTP/1.1\r\nhost: 127.0.0.1\r\ncontent-type: application/json\r\ncontent-length: {}\r\n\r\n{}",
                body.len(),
                body
            )
            .as_bytes(),
        )
        .await
        .unwrap();
        c1.flush().await.unwrap();
        // 等连接 1 占住许可（5 秒上限），再测连接 2 应回 503。
        let mut acquired = false;
        for _ in 0..50 {
            if sem.available_permits() == 0 {
                acquired = true;
                break;
            }
            tokio::time::sleep(std::time::Duration::from_millis(100)).await;
        }
        assert!(acquired, "连接 1 应在 5 秒内占住唯一许可");
        let mut got_503 = false;
        for _ in 0..10 {
            tokio::time::sleep(std::time::Duration::from_millis(200)).await;
            let mut c2 = TcpStream::connect(("127.0.0.1", port)).await.unwrap();
            c2.write_all(b"GET /v1/models HTTP/1.1\r\nhost: 127.0.0.1\r\n\r\n")
                .await
                .unwrap();
            c2.flush().await.unwrap();
            let got = 读响应头(&mut c2, 2).await;
            let resp_text = String::from_utf8_lossy(&got).to_ascii_lowercase();
            if resp_text.contains("503") && resp_text.contains("retry-after: 2") {
                got_503 = true;
                break;
            }
        }
        assert!(got_503, "并发占满后应回 503 且携带 retry-after: 2");
        drop(c1);
        serve_task.abort();
    }
}
