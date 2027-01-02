//! BLE 传输（产品通道）：每台设备同时是 GATT 服务端与中心端。
//! - 服务端：广播 BlueLink 服务，等对方连入（ble-peripheral-rust，三平台后端）。
//! - 中心端：扫描带 BlueLink 服务的设备并主动连接（btleplug）。
//!
//! 一条 GATT 连接即全双工字节流：中心端写 INBOX 特征，外围端经 OUTBOX 特征以通知回传。
//! 上层协议是长度前缀帧，跑在字节流上；ATT 层只按 ATT_CHUNK 定长分片，接收端按流重组，
//! 因此与 TCP 通道完全同构，服务层无需区分通道类型。
//! 约束：同一时刻只维护一条对端链路（与服务层单会话模型一致）。

use crate::{Conn, TransportError};
use ble_peripheral_rust::{
    gatt::{
        characteristic::Characteristic,
        peripheral_event::{
            PeripheralEvent, ReadRequestResponse, RequestResponse, WriteRequestResponse,
        },
        properties::{AttributePermission, CharacteristicProperty},
        service::Service,
    },
    Peripheral as GattPeripheral, PeripheralImpl,
};
use btleplug::api::{
    Central, CentralEvent, CharPropFlags, Manager as _, Peripheral as _, ScanFilter, WriteType,
};
use btleplug::platform::{Adapter, Manager, Peripheral as CentralPeripheral};
use futures_util::StreamExt;
use std::collections::VecDeque;
use std::pin::Pin;
use std::sync::Arc;
use std::task::{Context, Poll};
use tokio::io::{AsyncRead, AsyncWrite, ReadBuf};
use tokio::sync::{mpsc, Mutex};
use uuid::Uuid;

/// BlueLink GATT 服务与特征 UUID（自有命名空间，扫描按服务过滤）。
pub const SERVICE_UUID: Uuid = Uuid::from_u128(0xb1000001_0000_4000_8000_000000000001);
/// INBOX：中心端写入（中心 → 外围方向的数据）。
pub const INBOX_UUID: Uuid = Uuid::from_u128(0xb1000002_0000_4000_8000_000000000001);
/// OUTBOX：外围端通知（外围 → 中心方向的数据）。
pub const OUTBOX_UUID: Uuid = Uuid::from_u128(0xb1000003_0000_4000_8000_000000000001);
/// 单次 ATT 写入/通知的字节上限（主流栈协商 MTU ≥ 247 时可用 244，取 200 保守值）。
pub const ATT_CHUNK: usize = 200;

fn ble_err<E: std::fmt::Display>(e: E) -> TransportError {
    TransportError::Ble(e.to_string())
}

// ================= 通道字节流 =================

/// 经典蓝牙 / 默认出站队列深度（帧数）：有界是刻意的（v2.6.2）——旧版无界队列把
/// 「已交给传输层」冒充「已发出」，慢链路上实际还在空中慢慢滴灌时发送端就报 100%。
/// 有界后发送端在队列满时自然等待（背压），深度 8 足够喂饱经典蓝牙 RFCOMM 写泵。
pub const OUT_QUEUE_FRAMES: usize = 8;

/// BLE / SimpleBLE 专用出站队列深度（v1.5.3）：BLE 逐 200B ATT 包同步写出，
/// 1 帧在飞 + 2 帧排队已完全不会饿死写泵，同时大幅压缩出站滞留与取消响应尾巴。
pub const BLE_OUT_QUEUE_FRAMES: usize = 3;

struct OutBulkItem {
    bytes: Vec<u8>,
    /// 属于某条文件传输的批量帧（FileChunk / FileDone）：取消该传输时可原地丢弃。
    transfer_id: Option<String>,
}

struct OutQueueState {
    /// 高优先级控制队列（FileCancel / Ping / Pong / Goodbye / ChatText 等）：
    /// 永远先于 bulk 出队，且不受 bulk 队列深度背压阻塞。
    urgent: VecDeque<Vec<u8>>,
    /// 普通/批量 FIFO 队列（FileOffer / FileChunk / FileDone 等）：
    /// 严格保序，绝不让 FileDone 超越同文件的 FileChunk。
    bulk: VecDeque<OutBulkItem>,
    /// 当前在队列中 + 泵正在发送的 bulk 帧总数（精确背压计数）。
    bulk_in_flight: usize,
    closed: bool,
}

/// 通道传输共用的优先级 + 可按传输 ID 清理的出站队列（v1.5.3）。
/// 由 Conn（直写高优/带 transfer_id 批量帧 + 取消清队）、ChannelStream（AsyncWrite 兜底）
/// 与平台写泵（OutReceiver）三方共享。
pub struct OutQueue {
    state: std::sync::Mutex<OutQueueState>,
    rx_notify: tokio::sync::Notify,
    slot_notify: tokio::sync::Notify,
    rx_cond: std::sync::Condvar,
    max_bulk: usize,
}

impl OutQueue {
    pub fn new(max_bulk: usize) -> Self {
        Self {
            state: std::sync::Mutex::new(OutQueueState {
                urgent: VecDeque::new(),
                bulk: VecDeque::new(),
                bulk_in_flight: 0,
                closed: false,
            }),
            rx_notify: tokio::sync::Notify::new(),
            slot_notify: tokio::sync::Notify::new(),
            rx_cond: std::sync::Condvar::new(),
            max_bulk: max_bulk.max(1),
        }
    }

    /// 入队高优先级控制帧：不等待 bulk 槽位、直接插队到所有未发文件分片之前。
    /// `written_bytes` 在锁内与入队原子累加，保证 outbound_lag 永不滞后。
    pub(crate) fn push_urgent(
        &self,
        bytes: Vec<u8>,
        written_bytes: Option<&std::sync::atomic::AtomicU64>,
    ) -> Result<(), TransportError> {
        let len = bytes.len() as u64;
        {
            let mut st = self.state.lock().unwrap_or_else(|e| e.into_inner());
            if st.closed {
                return Err(TransportError::Closed);
            }
            st.urgent.push_back(bytes);
            if let Some(w) = written_bytes {
                w.fetch_add(len, std::sync::atomic::Ordering::Relaxed);
            }
        }
        self.rx_notify.notify_one();
        self.rx_cond.notify_one();
        Ok(())
    }

    /// 入队普通/批量帧（带背压、可取消安全）：在拿到 bulk 槽位前如果 future 被
    /// `tokio::select!` 丢弃，0 字节入队、绝不撕帧。
    pub(crate) async fn push_bulk(
        &self,
        bytes: Vec<u8>,
        transfer_id: Option<String>,
        written_bytes: Option<&std::sync::atomic::AtomicU64>,
    ) -> Result<(), TransportError> {
        let len = bytes.len() as u64;
        let mut payload = Some((bytes, transfer_id));
        loop {
            let notified = self.slot_notify.notified();
            tokio::pin!(notified);
            {
                let mut st = self.state.lock().unwrap_or_else(|e| e.into_inner());
                if st.closed {
                    return Err(TransportError::Closed);
                }
                if st.bulk_in_flight < self.max_bulk {
                    let (bytes, transfer_id) = payload
                        .take()
                        .expect("payload 仅在入队成功时取一次，不可能为 None");
                    st.bulk.push_back(OutBulkItem { bytes, transfer_id });
                    st.bulk_in_flight += 1;
                    if let Some(w) = written_bytes {
                        w.fetch_add(len, std::sync::atomic::Ordering::Relaxed);
                    }
                    drop(st);
                    self.rx_notify.notify_one();
                    self.rx_cond.notify_one();
                    return Ok(());
                }
                // 在释放锁前登记唤醒，杜绝漏唤醒竞态
                notified.as_mut().enable();
            }
            notified.await;
        }
    }

    /// 立刻丢弃出站队列中属于 `transfer_id` 的所有尚未发送的批量帧（FileChunk / FileDone），
    /// 并归还其占用的背压槽位。返回 `(丢弃帧数, 丢弃总字节数)`，调用方据此同步抵消 outbound_lag。
    pub(crate) fn purge_transfer(&self, transfer_id: &str) -> (usize, u64) {
        let mut removed_frames = 0usize;
        let mut removed_bytes = 0u64;
        {
            let mut st = self.state.lock().unwrap_or_else(|e| e.into_inner());
            let mut kept = VecDeque::with_capacity(st.bulk.len());
            while let Some(item) = st.bulk.pop_front() {
                if item.transfer_id.as_deref() == Some(transfer_id) {
                    removed_frames += 1;
                    removed_bytes += item.bytes.len() as u64;
                } else {
                    kept.push_back(item);
                }
            }
            st.bulk = kept;
            if removed_frames > 0 {
                st.bulk_in_flight = st.bulk_in_flight.saturating_sub(removed_frames);
            }
        }
        if removed_frames > 0 {
            self.slot_notify.notify_waiters();
        }
        (removed_frames, removed_bytes)
    }

    /// 关闭出站队列：唤醒所有读写等待者；泵排空已入队帧后读到 None 拆链。
    pub(crate) fn close(&self) {
        {
            let mut st = self.state.lock().unwrap_or_else(|e| e.into_inner());
            st.closed = true;
        }
        self.rx_notify.notify_waiters();
        self.slot_notify.notify_waiters();
        self.rx_cond.notify_all();
    }

    fn release_bulk_slot(&self) {
        {
            let mut st = self.state.lock().unwrap_or_else(|e| e.into_inner());
            st.bulk_in_flight = st.bulk_in_flight.saturating_sub(1);
        }
        self.slot_notify.notify_waiters();
    }
}

/// 泵从 OutReceiver 取出的一帧出站数据：bulk 帧携带 RAII 槽位守卫，
/// 在泵写完本帧（或中途退出）自动归还背压槽位，不泄漏。
pub(crate) struct OutFrame {
    bytes: Vec<u8>,
    bulk_queue: Option<Arc<OutQueue>>,
}

impl std::ops::Deref for OutFrame {
    type Target = [u8];

    fn deref(&self) -> &Self::Target {
        &self.bytes
    }
}

impl Drop for OutFrame {
    fn drop(&mut self) {
        if let Some(q) = self.bulk_queue.take() {
            q.release_bulk_slot();
        }
    }
}

/// 平台写泵的接收端：永远优先弹出 urgent 控制帧，再按 FIFO 弹出 bulk 帧。
pub(crate) struct OutReceiver {
    queue: Arc<OutQueue>,
}

impl OutReceiver {
    pub(crate) async fn recv(&mut self) -> Option<OutFrame> {
        loop {
            let notified = self.queue.rx_notify.notified();
            tokio::pin!(notified);
            {
                let mut st = self.queue.state.lock().unwrap_or_else(|e| e.into_inner());
                if let Some(bytes) = st.urgent.pop_front() {
                    return Some(OutFrame {
                        bytes,
                        bulk_queue: None,
                    });
                }
                if let Some(item) = st.bulk.pop_front() {
                    return Some(OutFrame {
                        bytes: item.bytes,
                        bulk_queue: Some(self.queue.clone()),
                    });
                }
                if st.closed {
                    return None;
                }
                notified.as_mut().enable();
            }
            notified.await;
        }
    }

    #[cfg_attr(not(any(windows, feature = "simpleble")), allow(dead_code))]
    pub(crate) fn blocking_recv(&mut self) -> Option<OutFrame> {
        let mut st = self.queue.state.lock().unwrap_or_else(|e| e.into_inner());
        loop {
            if let Some(bytes) = st.urgent.pop_front() {
                return Some(OutFrame {
                    bytes,
                    bulk_queue: None,
                });
            }
            if let Some(item) = st.bulk.pop_front() {
                return Some(OutFrame {
                    bytes: item.bytes,
                    bulk_queue: Some(self.queue.clone()),
                });
            }
            if st.closed {
                return None;
            }
            st = self
                .queue
                .rx_cond
                .wait(st)
                .unwrap_or_else(|e| e.into_inner());
        }
    }
}

/// 字节流的平台侧端点：平台层把收到的字节推进 incoming_tx，把 outgoing_rx 的字节发出去。
/// 字段对 crate 内开放：经典蓝牙（classic 模块）的 socket 泵同样走这套通道流。
pub struct StreamEnds {
    pub(crate) incoming_tx: mpsc::Sender<Vec<u8>>,
    pub(crate) outgoing_rx: OutReceiver,
    pub(crate) out_queue: Arc<OutQueue>,
    /// 空中字节计数（v2.6.5，#12）：泵每把一片字节真正交给无线电/套接字
    /// 就累加一片长度。Conn 以「已写字节 − 空中字节」算出站滞留量，
    /// 服务层据此判定发送队列是否真正排空——旧版 Conn::send 返回只代表
    /// 字节进了队列，发送端把还在空中的尾巴误报成「校验中」。
    pub(crate) aired_bytes: Arc<std::sync::atomic::AtomicU64>,
}

/// 基于内部通道的字节流：一端交给 Conn 当 AsyncRead/AsyncWrite，
/// 另一端（StreamEnds）由 BLE/经典平台泵任务驱动。字节边界不保留，与 TCP 流语义一致。
type PushFuture =
    std::pin::Pin<Box<dyn std::future::Future<Output = Result<usize, std::io::Error>> + Send>>;

pub struct ChannelStream {
    incoming: mpsc::Receiver<Vec<u8>>,
    read_buf: VecDeque<u8>,
    out_queue: Arc<OutQueue>,
    out_push: Option<PushFuture>,
}

pub fn channel_stream() -> (ChannelStream, StreamEnds) {
    channel_stream_with_depth(OUT_QUEUE_FRAMES)
}

pub fn channel_stream_with_depth(max_bulk: usize) -> (ChannelStream, StreamEnds) {
    let (in_tx, in_rx) = mpsc::channel::<Vec<u8>>(128);
    let out_queue = Arc::new(OutQueue::new(max_bulk));
    (
        ChannelStream {
            incoming: in_rx,
            read_buf: VecDeque::new(),
            out_queue: out_queue.clone(),
            out_push: None,
        },
        StreamEnds {
            incoming_tx: in_tx,
            outgoing_rx: OutReceiver {
                queue: out_queue.clone(),
            },
            out_queue,
            aired_bytes: Arc::new(std::sync::atomic::AtomicU64::new(0)),
        },
    )
}

impl AsyncRead for ChannelStream {
    fn poll_read(
        mut self: Pin<&mut Self>,
        cx: &mut Context<'_>,
        buf: &mut ReadBuf<'_>,
    ) -> Poll<std::io::Result<()>> {
        if buf.remaining() == 0 {
            return Poll::Ready(Ok(()));
        }
        if self.read_buf.is_empty() {
            match self.incoming.poll_recv(cx) {
                Poll::Ready(Some(bytes)) => self.read_buf.extend(bytes),
                Poll::Ready(None) => return Poll::Ready(Ok(())), // 对端关闭：EOF
                Poll::Pending => return Poll::Pending,
            }
        }
        let n = self.read_buf.len().min(buf.remaining());
        let (a, b) = self.read_buf.as_slices();
        let take_a = n.min(a.len());
        buf.put_slice(&a[..take_a]);
        if n > take_a {
            buf.put_slice(&b[..n - take_a]);
        }
        self.read_buf.drain(..n);
        Poll::Ready(Ok(()))
    }
}

impl AsyncWrite for ChannelStream {
    fn poll_write(
        mut self: Pin<&mut Self>,
        cx: &mut Context<'_>,
        buf: &[u8],
    ) -> Poll<std::io::Result<usize>> {
        // 兜底 AsyncWrite 路径（供直接用 Conn::new(ChannelStream) 的测试复用）：
        // 生产 Conn::new_channel 直接走 OutQueue::push_urgent / push_bulk。
        if self.out_push.is_none() {
            let q = self.out_queue.clone();
            let data = buf.to_vec();
            let len = data.len();
            self.out_push = Some(Box::pin(async move {
                q.push_bulk(data, None, None)
                    .await
                    .map(|()| len)
                    .map_err(|_| {
                        std::io::Error::new(std::io::ErrorKind::BrokenPipe, "蓝牙发送通道已关闭")
                    })
            }));
        }
        let fut = self
            .out_push
            .as_mut()
            .expect("out_push 刚在上方判空赋值，不可能为 None");
        match fut.as_mut().poll(cx) {
            Poll::Ready(res) => {
                self.out_push = None;
                Poll::Ready(res)
            }
            Poll::Pending => Poll::Pending,
        }
    }

    fn poll_flush(self: Pin<&mut Self>, _cx: &mut Context<'_>) -> Poll<std::io::Result<()>> {
        Poll::Ready(Ok(()))
    }

    fn poll_shutdown(self: Pin<&mut Self>, _cx: &mut Context<'_>) -> Poll<std::io::Result<()>> {
        // 关掉发送通道：平台出站泵读到通道结束即拆链（BLE 断开、经典关 socket）
        self.out_queue.close();
        Poll::Ready(Ok(()))
    }
}

// ================= ATT 切片序号层（BLE / SimpleBLE 共用） =================

/// 切片头魔数（'S'）：每片 = [魔数 1B][序号 u16 LE][载荷]。
pub(crate) const SLICE_MAGIC: u8 = 0x53;
/// 切片头长度。
pub(crate) const SLICE_HEADER: usize = 3;
/// 单片载荷上限（ATT_CHUNK 含头）。
pub(crate) const SLICE_DATA: usize = ATT_CHUNK - SLICE_HEADER;

/// 切片编码器（每条链路一个方向一个）：给每片盖递增序号。
/// 旧版裸切片无序号：空中丢一片/重一片，接收端字节流悄悄错位，
/// 直到帧长读出天文数字才整条连接暴毙（2026-11-21 真机实锤）。
#[derive(Debug)]
pub(crate) struct SliceEncoder {
    seq: u16,
}

impl SliceEncoder {
    pub fn new() -> Self {
        Self { seq: 0 }
    }

    /// 把一段字节切成带序号的片（空输入不产片）。
    pub fn encode(&mut self, data: &[u8]) -> Vec<Vec<u8>> {
        data.chunks(SLICE_DATA)
            .map(|piece| {
                let mut v = Vec::with_capacity(SLICE_HEADER + piece.len());
                v.push(SLICE_MAGIC);
                v.extend_from_slice(&self.seq.to_le_bytes());
                v.extend_from_slice(piece);
                self.seq = self.seq.wrapping_add(1);
                v
            })
            .collect()
    }
}

/// 乱序重组窗口（片数）：窗口内的迟到片先入座等待，凑齐即按序交付；
/// 只有缺片迟迟不来、窗口被后续片占满时，才判定缺片真丢——跳过
/// 计数并推进。窗口 64 片 × 197 字节 ≈ 12.6KB，足够吸收蓝牙栈的
/// 通知/写请求乱序（真机实测乱序幅度只有个位数片）。
pub(crate) const SLICE_WINDOW: usize = 64;

/// 切片解码器：按序号重组（v2.6.6，#19 重写）。
/// 旧版「先到先喂」：乱序片一到就按到达顺序塞进字节流，字节当场
/// 错位，受损帧被帧层丢弃时连带跳过在飞文件的有效载荷——2026-11-22
/// 真机实锤：SimpleBLE 图组 4 张首发 2 张校验失败，日志里期望 232
/// 收到 233、随后 234 与 232 互跳。新版语义：
/// - 正序片：立即交付，并把已入座的连续片一并按序带出。
/// - 乱序片（序号在期望之后、窗口之内）：入座等待，不交付、不丢弃。
/// - 重复片（已交付/已入座）：丢弃并计数——重复字节进流必然错位。
/// - 缺片真丢（窗口占满仍等不到）：跳过缺片计数推进，受损的至多是
///   缺片所在的那一帧，帧层重对齐兜底；其余载荷一片不丢。
/// - 头魔数不对：整片丢弃并计数（不是本协议的片或已污染）。
#[derive(Debug)]
pub(crate) struct SliceDecoder {
    /// 下一个期望序号。编码器每条链路从 0 起（SliceEncoder::new），
    /// 解码器同为每链路一个，故起点锚定 0——旧版「第一片到什么就从
    /// 什么起」在乱序时会把第 2/3 片误认成流首、整条流当场错位
    /// （v2.6.6 乱序回归测试实锤）。
    expect: u16,
    /// 入座等待的乱序片：序号 → 载荷（≤ SLICE_WINDOW 条）。
    pending: std::collections::HashMap<u16, Vec<u8>>,
    tag: &'static str,
    /// 被判定真丢、跳过的缺片总数。
    pub gaps: u64,
    /// 发生缺片跳过的事件数。
    pub gap_events: u64,
    pub dups: u64,
    pub corrupt: u64,
    /// 入座等待后按序交付的片数（乱序被成功吸收的证据）。
    pub reordered: u64,
}

impl SliceDecoder {
    pub fn new(tag: &'static str) -> Self {
        Self {
            expect: 0,
            pending: std::collections::HashMap::new(),
            tag,
            gaps: 0,
            gap_events: 0,
            dups: 0,
            corrupt: 0,
            reordered: 0,
        }
    }

    /// 验收一片：返回本次应按序喂入字节流的 0..n 个载荷。
    pub fn decode(&mut self, slice: &[u8]) -> Vec<Vec<u8>> {
        let mut out = Vec::new();
        if slice.len() < SLICE_HEADER || slice[0] != SLICE_MAGIC {
            self.corrupt += 1;
            if self.corrupt == 1 || self.corrupt.is_multiple_of(100) {
                crate::probe::log(
                    self.tag,
                    &format!("切片头无效，整片丢弃（累计 {} 次）", self.corrupt),
                );
            }
            return out;
        }
        let seq = u16::from_le_bytes([slice[1], slice[2]]);
        let payload = slice[SLICE_HEADER..].to_vec();
        let exp = self.expect;
        // 带回绕的有符号距离：>0 在期望之后（乱序先到），<0 已交付过。
        let dist = seq.wrapping_sub(exp) as i16;
        if dist == 0 {
            out.push(payload);
            self.expect = exp.wrapping_add(1);
            self.drain(&mut out);
        } else if dist > 0 {
            if self.pending.contains_key(&seq) {
                self.dups += 1;
                crate::probe::log(
                    self.tag,
                    &format!(
                        "切片重复（序号 {seq} 已入座），丢弃（累计 {} 次）",
                        self.dups
                    ),
                );
                return out;
            }
            self.pending.insert(seq, payload);
            if self.pending.len() >= SLICE_WINDOW {
                // 窗口占满缺片仍未到：判定真丢，跳到最近的入座片推进。
                self.skip_missing(&mut out);
            }
        } else {
            self.dups += 1;
            if self.dups == 1 || self.dups.is_multiple_of(100) {
                crate::probe::log(
                    self.tag,
                    &format!(
                        "切片重复/迟到（序号 {seq}，期望 {exp}），丢弃（累计 {} 次）",
                        self.dups
                    ),
                );
            }
        }
        out
    }

    /// 把入座片中从 expect 起连续的一串按序带出。
    fn drain(&mut self, out: &mut Vec<Vec<u8>>) {
        loop {
            let exp = self.expect;
            match self.pending.remove(&exp) {
                Some(p) => {
                    self.reordered += 1;
                    out.push(p);
                    self.expect = exp.wrapping_add(1);
                }
                None => break,
            }
        }
    }

    /// 缺片真丢：跳过 expect 起连续缺失的片，落到最近的入座片并带出
    /// 其后连续段。跳过的片数计入 gaps（帧层会对受损帧重对齐）。
    fn skip_missing(&mut self, out: &mut Vec<Vec<u8>>) {
        let exp = self.expect;
        let Some(min_dist) = self
            .pending
            .keys()
            .map(|s| s.wrapping_sub(exp) as i16)
            .filter(|d| *d > 0)
            .min()
        else {
            return;
        };
        // 顺带清掉序号已过期的残留片（评审补强）：回绕/迟到片若
        // 一直留在 pending 里，窗口会被僵尸片占着、反复触发跳过。
        self.pending
            .retain(|seq, _| seq.wrapping_sub(exp) as i16 >= min_dist);
        self.gaps += min_dist as u64;
        self.gap_events += 1;
        crate::probe::log(
            self.tag,
            &format!(
                "切片缺片真丢：期望 {exp} 起跳过 {min_dist} 片（累计跳过 {} 片 / {} 次），后续载荷按序继续交付",
                self.gaps, self.gap_events
            ),
        );
        self.expect = exp.wrapping_add(min_dist as u16);
        self.drain(out);
    }
}

// ================= 中心端（扫描 / 主动连接） =================

/// 扫描到的一台 BlueLink 设备。
#[derive(Debug, Clone, serde::Serialize)]
pub struct FoundDevice {
    /// 平台设备 ID（不透明字符串，连接时回传）。
    pub id: String,
    /// 广播名（对方设备名）。
    pub name: String,
    /// 信号强度（dBm），平台未提供时为 None。
    pub rssi: Option<i16>,
    /// 系统里是否已配对/已记住这台设备。目前只有经典蓝牙 Inquiry 能提供
    /// （BLUETOOTH_DEVICE_INFO 的 fRemembered/fAuthenticated），BLE 与
    /// SimpleBLE 的扫描结果没有这个信息，恒为 false（表示未知，不显示）。
    pub paired: bool,
}

/// 蓝牙连接尝试的统一超时：超过即判失败，不许无限干等（用户真机实证：
/// 点了连接既连不上又取消不掉）。经典路的阻塞 connect 在系统调用里掐不断，
/// 由 app 层令牌作废兜底；BLE/SimpleBLE 在此直接超时返回。
pub const CONNECT_TIMEOUT: std::time::Duration = std::time::Duration::from_secs(20);

/// 同名设备合并（BLE 与 SimpleBLE 共用）：同一台物理设备会以多个广播身份
/// 出现——Windows 的 GATT 服务端广播用轮换的随机地址，旧地址身份不会被
/// 扫描栈淘汰，于是同一台机器在列表里出现多条（用户真机实证：同名两条，
/// 一条满格一条 0 格，0 格那条是早已轮换走的旧地址、信号停在最后一次的值）。
/// 合并键 = 设备名：同名条目合成一条，位置取首次出现处，代表身份取信号
/// 最强的一条（最可能还活着、连得上），信号取该代表的最新值。
/// 「未知设备」（名字还没随扫描响应到达）不参与合并：无法证明它们与某个
/// 已命名设备是同一台，贸然合并可能把第二台真设备藏掉；名字到达后自然并入。
pub fn merge_same_name(devices: Vec<FoundDevice>) -> Vec<FoundDevice> {
    merge_same_name_prefer_fresh(devices, &std::collections::HashSet::new())
}

/// 同名设备合并（带陈旧 ID 避让，v1.5.3）：与 merge_same_name 同规，
/// 但若其中一个条目在 stale_ids 中（刚断线/刚失败过的旧地址），
/// 即使它缓存着更高的旧 RSSI，也一律让位给非 stale 的新鲜条目，
/// 防止 btleplug 未淘汰的旧缓存地址把对端轮换出的新地址吞掉。
pub(crate) fn merge_same_name_prefer_fresh(
    devices: Vec<FoundDevice>,
    stale_ids: &std::collections::HashSet<String>,
) -> Vec<FoundDevice> {
    let mut out: Vec<FoundDevice> = Vec::with_capacity(devices.len());
    for d in devices {
        if d.name == "未知设备" {
            out.push(d);
            continue;
        }
        match out.iter_mut().find(|e| e.name == d.name) {
            Some(slot) => {
                let slot_stale = stale_ids.contains(&slot.id);
                let cand_stale = stale_ids.contains(&d.id);
                let replace = if slot_stale != cand_stale {
                    !cand_stale
                } else {
                    // 同为新鲜或同为陈旧时，信号更强的身份接替代表（含代表尚无信号的情况）
                    match (d.rssi, slot.rssi) {
                        (Some(a), Some(b)) => a > b,
                        (Some(_), None) => true,
                        _ => false,
                    }
                };
                if replace {
                    slot.id = d.id;
                    slot.rssi = d.rssi;
                }
                slot.paired = slot.paired || d.paired;
            }
            None => out.push(d),
        }
    }
    out
}

/// SCANPROBE（仅日志）：本轮扫描已 dump 过广播全字段的平台设备 ID 集合，
/// start_scan 时清空，保证每台设备每轮扫描只记一次。
static SCANPROBE_DUMPED: std::sync::Mutex<Vec<String>> = std::sync::Mutex::new(Vec::new());

/// 把一台 BLE 设备的广播全字段 dump 成 SCANPROBE 分段行（仅日志，每轮只记一次）。
/// 注意在服务过滤之前调用：诊断要看的是适配器听到的全部设备，不只是 BlueLink。
fn dump_ble_device_once(platform_id: &str, props: &btleplug::api::PeripheralProperties) {
    let addr = props.address.to_string();
    {
        let Ok(mut g) = SCANPROBE_DUMPED.lock() else {
            return;
        };
        if g.iter().any(|id| id == platform_id) {
            return;
        }
        g.push(platform_id.to_string());
    }
    let hex = |data: &[u8]| -> String { data.iter().map(|b| format!("{b:02X}")).collect() };
    let opt =
        |v: &Option<String>| -> String { v.clone().unwrap_or_else(|| "（空）".to_string()) };
    let mut lines = vec![
        format!("SCANPROBE 设备开始 [ble] {addr}"),
        format!("SCANPROBE 地址={addr}"),
        format!("SCANPROBE 平台ID={platform_id}"),
        format!(
            "SCANPROBE 地址类型={}",
            props
                .address_type
                .map(|t| format!("{t:?}"))
                .unwrap_or_else(|| "（空）".to_string())
        ),
        format!("SCANPROBE 本地名={}", opt(&props.local_name)),
        format!(
            "SCANPROBE RSSI={}",
            props
                .rssi
                .map(|v| v.to_string())
                .unwrap_or_else(|| "（空）".to_string())
        ),
        format!(
            "SCANPROBE 发射功率={}",
            props
                .tx_power_level
                .map(|v| v.to_string())
                .unwrap_or_else(|| "（空）".to_string())
        ),
        format!(
            "SCANPROBE 服务UUID={}",
            if props.services.is_empty() {
                "（空）".to_string()
            } else {
                props
                    .services
                    .iter()
                    .map(|u| u.to_string())
                    .collect::<Vec<_>>()
                    .join(",")
            }
        ),
        format!(
            "SCANPROBE 厂商数据={}",
            if props.manufacturer_data.is_empty() {
                "（空）".to_string()
            } else {
                props
                    .manufacturer_data
                    .iter()
                    .map(|(id, data)| format!("0x{id:04X}:{}", hex(data)))
                    .collect::<Vec<_>>()
                    .join(";")
            }
        ),
        format!(
            "SCANPROBE 服务数据={}",
            if props.service_data.is_empty() {
                "（空）".to_string()
            } else {
                props
                    .service_data
                    .iter()
                    .map(|(u, data)| format!("{u}:{}", hex(data)))
                    .collect::<Vec<_>>()
                    .join(";")
            }
        ),
        format!(
            "SCANPROBE 设备类class={}",
            props
                .class
                .map(|v| format!("0x{v:06X}"))
                .unwrap_or_else(|| "（空）".to_string())
        ),
        format!("SCANPROBE 设备结束 [ble] {addr}"),
    ];
    for line in lines.drain(..) {
        crate::probe::push_line(line);
    }
}

/// macOS 12–15 CoreBluetooth 主广播包（ADV_IND，31 字节）在携带 1 个 128-bit 服务 UUID
/// 后仅余 8 字节给 `CBAdvertisementDataLocalNameKey`；超过 8 字节时系统不再走 SCAN_RSP，
/// 而是整段丢弃名称，导致 Windows 扫描端全部显示为「未知设备」。
/// 本函数按 UTF-8 字符边界安全裁至 ≤8 字节（与 vendored corebluetooth 后端一致）。
#[cfg_attr(not(any(target_os = "macos", test)), allow(dead_code))]
pub(crate) fn fit_macos_adv_local_name(name: &str) -> String {
    const MAX_BYTES: usize = 8;
    let trimmed = name.trim();
    if trimmed.is_empty() {
        return "Mac".to_string();
    }
    if trimmed.len() <= MAX_BYTES {
        return trimmed.to_string();
    }
    let mut end = 0usize;
    for (idx, ch) in trimmed.char_indices() {
        let next = idx + ch.len_utf8();
        if next > MAX_BYTES {
            break;
        }
        end = next;
    }
    let cut = trimmed[..end].trim();
    if cut.is_empty() {
        "Mac".to_string()
    } else {
        cut.to_string()
    }
}

/// 判定 btleplug 扫描缓存里的某个 BLE 外设是否已是过期死缓存（v1.5.3）：
/// btleplug 内部永不主动淘汰历史外设，Mac/Windows 轮换随机地址（RPA）后会在
/// Windows 列表中累积多条早已停止广播的僵尸条目（尤其是「未知设备」）。
/// - 事件流尚未收到任何事件时（events_alive=false）不做淘汰，绝不误杀；
/// - 距上次收到广播超过 30 秒 → 已离线或地址已轮换失效，淘汰；
/// - 本轮 start_scan 已运行满 4 秒，但该条目在本轮内从未再收到过任何广播 → 上轮残留僵尸，淘汰。
pub(crate) fn is_ble_scan_entry_expired(
    last_seen: Option<std::time::Instant>,
    scan_started_at: Option<std::time::Instant>,
    now: std::time::Instant,
    events_alive: bool,
) -> bool {
    if !events_alive {
        return false;
    }
    if let Some(seen) = last_seen {
        if now.saturating_duration_since(seen) > std::time::Duration::from_secs(30) {
            return true;
        }
    }
    if let Some(started) = scan_started_at {
        if now.saturating_duration_since(started) >= std::time::Duration::from_secs(4) {
            match last_seen {
                Some(seen) if seen >= started => {}
                _ => return true,
            }
        }
    }
    false
}

/// BLE 中心端：持有一个系统蓝牙适配器。
pub struct BleCentral {
    adapter: Adapter,
    /// 首次发现序（平台 ID）：列表顺序按它稳定排列，RSSI 只原地更新数值，
    /// 不许按信号实时重排（用户真机实证：按 RSSI 每秒重排时列表上下抖动剧烈）。
    /// btleplug 的 peripherals() 顺序本身不稳定，必须自己记序。
    seen_order: std::sync::Mutex<Vec<String>>,
    /// 刚被 forget_device 标记为陈旧的平台 ID（60 秒窗口内有效）：
    /// 合并同名设备时，陈旧 ID 一律让位给新鲜地址，防止 btleplug 缓存的旧强信号吞掉新地址。
    stale_ids: std::sync::Mutex<std::collections::HashMap<String, std::time::Instant>>,
    /// 每个平台 ID 最近一次收到广播事件的时刻（v1.5.3，淘汰僵尸 RPA 缓存）。
    last_seen: Arc<std::sync::Mutex<std::collections::HashMap<String, std::time::Instant>>>,
    /// 最近一次 start_scan 的时刻。
    scan_started_at: std::sync::Mutex<Option<std::time::Instant>>,
    /// 适配器事件流是否已收到过广播事件（防事件流不可用时误杀合法条目）。
    events_alive: Arc<std::sync::atomic::AtomicBool>,
}

/// 清理可能残留的 BLE GATT 连接（v1.5.3）：先尽力退订 OUTBOX CCCD（让对端外设几十毫秒内
/// 收到 Unsubscribed 并重置会话，即使双端已配对/共享 ACL 也能即时感知），再断开链路，
/// 并给系统蓝牙栈留 250ms 释放句柄，避免紧接着的重连撞上未释放的旧状态。
async fn teardown_ble_peripheral(p: &CentralPeripheral, tag: &str) {
    if let Some(outbox) = p
        .characteristics()
        .into_iter()
        .find(|c| c.uuid == OUTBOX_UUID)
    {
        let _ = tokio::time::timeout(
            std::time::Duration::from_millis(400),
            p.unsubscribe(&outbox),
        )
        .await;
    }
    let _ = tokio::time::timeout(std::time::Duration::from_secs(2), p.disconnect()).await;
    crate::probe::log("ble", tag);
    tokio::time::sleep(std::time::Duration::from_millis(250)).await;
}

/// 取得本机第一个蓝牙适配器；没有适配器时返回明确错误。
pub async fn ble_central() -> Result<BleCentral, TransportError> {
    let manager = Manager::new().await.map_err(ble_err)?;
    let adapters = manager.adapters().await.map_err(ble_err)?;
    let adapter = adapters
        .into_iter()
        .next()
        .ok_or_else(|| TransportError::Ble("未检测到蓝牙适配器".into()))?;
    let last_seen = Arc::new(std::sync::Mutex::new(std::collections::HashMap::new()));
    let events_alive = Arc::new(std::sync::atomic::AtomicBool::new(false));
    if let Ok(mut events) = adapter.events().await {
        let seen_map = last_seen.clone();
        let alive_flag = events_alive.clone();
        tokio::spawn(async move {
            while let Some(ev) = events.next().await {
                let id_opt = match ev {
                    CentralEvent::DeviceDiscovered(id)
                    | CentralEvent::DeviceUpdated(id)
                    | CentralEvent::ServicesAdvertisement { id, .. }
                    | CentralEvent::ManufacturerDataAdvertisement { id, .. }
                    | CentralEvent::ServiceDataAdvertisement { id, .. } => Some(id.to_string()),
                    _ => None,
                };
                if let Some(id) = id_opt {
                    alive_flag.store(true, std::sync::atomic::Ordering::Relaxed);
                    if let Ok(mut m) = seen_map.lock() {
                        m.insert(id, std::time::Instant::now());
                        if m.len() > 1024 {
                            let cutoff = std::time::Duration::from_secs(120);
                            m.retain(|_, ts| ts.elapsed() < cutoff);
                        }
                    }
                }
            }
        });
    }
    Ok(BleCentral {
        adapter,
        seen_order: std::sync::Mutex::new(Vec::new()),
        stale_ids: std::sync::Mutex::new(std::collections::HashMap::new()),
        last_seen,
        scan_started_at: std::sync::Mutex::new(None),
        events_alive,
    })
}

impl BleCentral {
    /// 开始扫描。不设系统级服务过滤：部分平台（Windows）的系统过滤会漏掉
    /// 服务 UUID 位于扫描响应包中的广播，导致永远扫不到；改为全量扫描，
    /// 由 list_found 按广播服务严格筛选（见下）。
    pub async fn start_scan(&self) -> Result<(), TransportError> {
        // SCANPROBE（仅日志）：新一轮扫描重置已 dump 集合并写节头
        if let Ok(mut g) = SCANPROBE_DUMPED.lock() {
            g.clear();
        }
        if let Ok(mut s) = self.scan_started_at.lock() {
            *s = Some(std::time::Instant::now());
        }
        crate::probe::push_line(
            "SCANPROBE BLE广播 一节开始（本轮扫描，每台设备只记一次）".to_string(),
        );
        self.adapter
            .start_scan(ScanFilter::default())
            .await
            .map_err(ble_err)
    }

    /// 停止扫描。
    pub async fn stop_scan(&self) -> Result<(), TransportError> {
        self.adapter.stop_scan().await.map_err(ble_err)
    }

    /// 当前已发现的 BlueLink 设备列表（首次发现序，同名合并，见 merge_same_name）。
    pub async fn list_found(&self) -> Result<Vec<FoundDevice>, TransportError> {
        let now = std::time::Instant::now();
        let events_alive = self.events_alive.load(std::sync::atomic::Ordering::Relaxed);
        let scan_started = self.scan_started_at.lock().ok().and_then(|g| *g);
        let seen_snapshot: std::collections::HashMap<String, std::time::Instant> =
            self.last_seen.lock().map(|m| m.clone()).unwrap_or_default();

        let mut out = Vec::new();
        for p in self.adapter.peripherals().await.map_err(ble_err)? {
            let pid = p.id().to_string();
            if is_ble_scan_entry_expired(
                seen_snapshot.get(&pid).copied(),
                scan_started,
                now,
                events_alive,
            ) {
                continue;
            }
            // 单台设备的属性读取失败只跳过它自己，不许连累整张列表
            let props = match p.properties().await {
                Ok(Some(props)) => props,
                Ok(None) => continue,
                Err(_) => continue,
            };
            dump_ble_device_once(&pid, &props);
            // 只认广播里带 BlueLink 服务 UUID 的设备。服务列表暂时为空的设备
            // （广播包还没收全）先跳过，后续轮询收到完整广播后自然会出现。
            if !props.services.contains(&SERVICE_UUID) {
                continue;
            }
            out.push(FoundDevice {
                id: pid,
                name: props
                    .local_name
                    .clone()
                    .filter(|s| !s.trim().is_empty())
                    .unwrap_or_else(|| "未知设备".to_string()),
                rssi: props.rssi,
                paired: false, // BLE 扫描结果不带配对信息
            });
        }
        // 稳定排序：按首次发现序排列（新发现的追加在后），信号只更新数值不改顺序
        {
            let mut order = self.seen_order.lock().unwrap_or_else(|e| {
                crate::probe::log("ble", "seen_order 锁中毒，已取回数据继续运行");
                e.into_inner()
            });
            for d in &out {
                if !order.contains(&d.id) {
                    order.push(d.id.clone());
                }
            }
            // 随机地址会持续轮换，序表无界增长时丢最旧的一半（不影响已显示设备）
            if order.len() > 512 {
                order.drain(..256);
            }
            let idx = |id: &str| order.iter().position(|x| x == id).unwrap_or(usize::MAX);
            out.sort_by_key(|d| idx(&d.id));
        }
        let stale_set: std::collections::HashSet<String> = {
            let mut stale = self.stale_ids.lock().unwrap_or_else(|e| e.into_inner());
            let cutoff = std::time::Duration::from_secs(60);
            stale.retain(|_, ts| ts.elapsed() < cutoff);
            stale.keys().cloned().collect()
        };
        Ok(merge_same_name_prefer_fresh(out, &stale_set))
    }

    /// 清掉一台设备的缓存状态（v2.6.1 / v1.5.3 加固）：标记为陈旧 ID、退订并断开
    /// 可能残留的僵尸 GATT 连接、并把设备移出首次发现序。背景：对端进程重启或
    /// 地址轮换后，本机缓存里的旧 Peripheral 仍能在系统层「连上」，但对端应用
    /// 层毫无知觉（服务端零入站），握手必然超时——重试前必须先退订断开这条
    /// 僵尸链路，并在重扫合并时让新鲜地址优先覆盖旧地址。
    pub async fn forget_device(&self, device_id: &str) {
        if let Ok(mut stale) = self.stale_ids.lock() {
            stale.insert(device_id.to_string(), std::time::Instant::now());
        }
        if let Ok(mut seen) = self.last_seen.lock() {
            seen.remove(device_id);
        }
        if let Ok(peripherals) = self.adapter.peripherals().await {
            for p in peripherals {
                if p.id().to_string() == device_id {
                    if matches!(p.is_connected().await, Ok(true)) {
                        teardown_ble_peripheral(
                            &p,
                            &format!("已退订并断开目标 {device_id} 的残留 GATT 连接（清缓存）"),
                        )
                        .await;
                    }
                    break;
                }
            }
        }
        if let Ok(mut order) = self.seen_order.lock() {
            order.retain(|x| x != device_id);
        }
    }

    /// 连接指定设备并完成 GATT 发现，返回可直接交给服务层握手的连接。
    ///
    /// 全程分步日志（步骤1–4/6，5–6 是服务层握手）：每步记完成耗时，
    /// 失败/超时记「卡在第几步、等了多久、底层错误原文」——真机连不上时
    /// 凭日志就能指认卡死点，不靠猜。各步共享 CONNECT_TIMEOUT 总截止：
    /// 对着已轮换走的旧广播地址或不应答的设备，底层 connect 可能长时间
    /// 不返回，超时直接判失败并给出人话原因，不许无限干等。
    pub async fn connect(&self, device_id: &str) -> Result<Conn, TransportError> {
        use std::time::Instant;
        let t0 = Instant::now();
        let total = || t0.elapsed().as_millis();
        let step_ms = |t: Instant| t.elapsed().as_millis();
        crate::probe::log_step("ble", &format!("连接步骤1/6 开始连接：目标 {device_id}"));
        // 目标不在当前扫描缓存里时不要立刻判死：断开后对端恢复广播、
        // 本机扫描重新发现都需要几秒，旧版即时报「不在扫描范围内」把
        // 刚断开后的立即重连误杀了（2026-11-20 真机实锤：断后 2 秒重连
        // 报此错、再点一次就成）。最长等 10 秒、每 500ms 复查缓存。
        let mut target: Option<CentralPeripheral> = None;
        let lookup_start = Instant::now();
        let mut wait_logged = false;
        loop {
            let peripherals = self.adapter.peripherals().await.map_err(ble_err)?;
            for p in peripherals {
                if p.id().to_string() == device_id {
                    target = Some(p);
                    break;
                }
            }
            if target.is_some() || lookup_start.elapsed() >= std::time::Duration::from_secs(10) {
                break;
            }
            if !wait_logged {
                wait_logged = true;
                crate::probe::log_step(
                    "ble",
                    "连接步骤1/6：目标暂不在扫描缓存内，等待其重新出现（最长 10 秒）",
                );
            }
            tokio::time::sleep(std::time::Duration::from_millis(500)).await;
        }
        let peripheral = target.ok_or_else(|| {
            crate::probe::log(
                "ble",
                "连接失败于步骤1/6：设备已不在扫描范围内（等待 10 秒仍未出现）",
            );
            TransportError::Ble("设备已不在扫描范围内，请重新扫描".into())
        })?;
        let deadline = tokio::time::Instant::now() + CONNECT_TIMEOUT;

        // 步骤2：无线电连接
        // v1.5.3（Mac ↔ Windows BLE 重连关键修复）：若系统层仍残留旧连接
        // （is_connected == true），绝不直接复用——CoreBluetooth/WinRT 会缓存
        // 旧 CCCD 状态导致 subscribe 不发写请求、对端服务端收不到 Subscribed 事件、
        // 客户端干等满 20 秒握手超时。先退订并断开旧连接再全新建链。
        let t = Instant::now();
        if matches!(peripheral.is_connected().await, Ok(true)) {
            teardown_ble_peripheral(
                &peripheral,
                &format!("连接步骤2/6 检测到残留旧 GATT 连接（{device_id}），先退订断开再全新建链"),
            )
            .await;
        }
        if !peripheral.is_connected().await.map_err(ble_err)? {
            match tokio::time::timeout_at(deadline, peripheral.connect()).await {
                Ok(Ok(())) => {}
                Ok(Err(e)) => {
                    let e = ble_err(e);
                    crate::probe::log(
                        "ble",
                        &format!(
                            "连接失败于步骤2/6（无线电连接）：底层错误 {e}（本步耗时 {}ms）",
                            step_ms(t)
                        ),
                    );
                    return Err(e);
                }
                Err(_) => {
                    let _ = tokio::time::timeout(
                        std::time::Duration::from_secs(2),
                        peripheral.disconnect(),
                    )
                    .await;
                    crate::probe::log(
                        "ble",
                        &format!(
                            "连接失败于步骤2/6（无线电连接）：超时，已等 {}ms 无响应",
                            step_ms(t)
                        ),
                    );
                    return Err(TransportError::Ble(
                        "BLE 连接超时：卡在步骤2/6（无线电连接），对方未响应，可能已不在附近或其广播地址已失效，请重新扫描后再试"
                            .into(),
                    ));
                }
            }
        }
        crate::probe::log_step(
            "ble",
            &format!(
                "连接步骤2/6 完成：无线电已连接（本步耗时 {}ms，总耗时 {}ms）",
                step_ms(t),
                total()
            ),
        );

        // 步骤3：服务发现（把找到的服务 UUID 全记下来，对端开没开 BlueLink 服务一看便知）
        let t = Instant::now();
        match tokio::time::timeout_at(deadline, peripheral.discover_services()).await {
            Ok(Ok(())) => {}
            Ok(Err(e)) => {
                let e = ble_err(e);
                let _ = tokio::time::timeout(
                    std::time::Duration::from_secs(2),
                    peripheral.disconnect(),
                )
                .await;
                crate::probe::log(
                    "ble",
                    &format!(
                        "连接失败于步骤3/6（服务发现）：底层错误 {e}（本步耗时 {}ms）",
                        step_ms(t)
                    ),
                );
                return Err(e);
            }
            Err(_) => {
                let _ = tokio::time::timeout(
                    std::time::Duration::from_secs(2),
                    peripheral.disconnect(),
                )
                .await;
                crate::probe::log(
                    "ble",
                    &format!(
                        "连接失败于步骤3/6（服务发现）：超时，已等 {}ms 无响应",
                        step_ms(t)
                    ),
                );
                return Err(TransportError::Ble(
                    "BLE 连接超时：卡在步骤3/6（服务发现），对方未响应".into(),
                ));
            }
        }
        let svc_list: Vec<String> = peripheral
            .services()
            .iter()
            .map(|s| s.uuid.to_string())
            .collect();
        crate::probe::log_step(
            "ble",
            &format!(
                "连接步骤3/6 完成：发现 {} 个服务 [{}]（本步耗时 {}ms，总耗时 {}ms）",
                svc_list.len(),
                svc_list.join(", "),
                step_ms(t),
                total()
            ),
        );

        // 步骤4：特征值检查 + 订阅通知
        let t = Instant::now();
        let chars = peripheral.characteristics();
        let inbox = chars.iter().find(|c| c.uuid == INBOX_UUID).cloned();
        let outbox = chars.iter().find(|c| c.uuid == OUTBOX_UUID).cloned();
        crate::probe::log_step(
            "ble",
            &format!(
                "连接步骤4/6 特征值检查：写入特征{}、通知特征{}",
                if inbox.is_some() { "齐" } else { "缺" },
                if outbox.is_some() { "齐" } else { "缺" }
            ),
        );
        let Some(inbox) = inbox else {
            let _ =
                tokio::time::timeout(std::time::Duration::from_secs(2), peripheral.disconnect())
                    .await;
            return Err(TransportError::Ble("对方缺少 BlueLink 写入特征".into()));
        };
        let Some(outbox) = outbox else {
            let _ =
                tokio::time::timeout(std::time::Duration::from_secs(2), peripheral.disconnect())
                    .await;
            return Err(TransportError::Ble("对方缺少 BlueLink 通知特征".into()));
        };
        match tokio::time::timeout_at(deadline, peripheral.subscribe(&outbox)).await {
            Ok(Ok(())) => {}
            Ok(Err(e)) => {
                let e = ble_err(e);
                let _ = tokio::time::timeout(
                    std::time::Duration::from_secs(2),
                    peripheral.disconnect(),
                )
                .await;
                crate::probe::log(
                    "ble",
                    &format!(
                        "连接失败于步骤4/6（订阅通知）：底层错误 {e}（本步耗时 {}ms）",
                        step_ms(t)
                    ),
                );
                return Err(e);
            }
            Err(_) => {
                let _ = tokio::time::timeout(
                    std::time::Duration::from_secs(2),
                    peripheral.disconnect(),
                )
                .await;
                crate::probe::log(
                    "ble",
                    &format!(
                        "连接失败于步骤4/6（订阅通知）：超时，已等 {}ms 无响应",
                        step_ms(t)
                    ),
                );
                return Err(TransportError::Ble(
                    "BLE 连接超时：卡在步骤4/6（订阅通知），对方未响应".into(),
                ));
            }
        }
        let mut notifications = match peripheral.notifications().await {
            Ok(n) => n,
            Err(e) => {
                let _ = tokio::time::timeout(
                    std::time::Duration::from_secs(2),
                    peripheral.disconnect(),
                )
                .await;
                return Err(ble_err(e));
            }
        };
        // 连接已成，清除该 ID 的陈旧标记
        if let Ok(mut stale) = self.stale_ids.lock() {
            stale.remove(device_id);
        }
        crate::probe::log_step(
            "ble",
            &format!(
                "连接步骤4/6 完成：已订阅通知，链路就绪，等待握手（步骤5-6/6）（本步耗时 {}ms，总耗时 {}ms）",
                step_ms(t),
                total()
            ),
        );

        let (stream, ends) = channel_stream_with_depth(BLE_OUT_QUEUE_FRAMES);
        let StreamEnds {
            incoming_tx,
            mut outgoing_rx,
            out_queue,
            aired_bytes,
        } = ends;
        // 入站/出站泵共享断开联动句柄（v1.5.3）：任一侧失败或关闭，立刻同步关闭
        // incoming_tx（让 Conn::recv 立刻返回 EOF）与 out_queue（让出站泵立刻退出
        // 并退订断连），彻底消除半边死链干等 15 秒心跳判死。
        let in_tx_shared = Arc::new(std::sync::Mutex::new(Some(incoming_tx)));

        // 入站泵：通知字节 → 切片序号验收 → 流
        let in_tx_reader = in_tx_shared.clone();
        let out_q_reader = out_queue.clone();
        tokio::spawn(async move {
            let mut local_close = false;
            let mut slicer = SliceDecoder::new("ble");
            while let Some(n) = notifications.next().await {
                if n.uuid != OUTBOX_UUID {
                    continue;
                }
                let tx_opt = in_tx_reader
                    .lock()
                    .unwrap_or_else(|e| e.into_inner())
                    .clone();
                let Some(tx) = tx_opt else {
                    local_close = true;
                    break;
                };
                // 重组解码器一次可带出 0..n 个按序载荷（乱序片入座时为 0）
                let mut dead = false;
                for bytes in slicer.decode(&n.value) {
                    if tx.send(bytes).await.is_err() {
                        local_close = true; // 本机流已关（会话收尾中），不是对端断链
                        dead = true;
                        break;
                    }
                }
                if dead {
                    break;
                }
            }
            // 清掉入站发送端（读端立即 EOF）并关闭出站队列（出站泵随之收尾断连）
            let _ = in_tx_reader
                .lock()
                .unwrap_or_else(|e| e.into_inner())
                .take();
            out_q_reader.close();
            if !local_close {
                crate::probe::log(
                    "ble",
                    "客户端：对端通知流结束（对端断开或链路丢失），会话将结束",
                );
            }
        });

        // 出站泵：流字节 → 按 ATT_CHUNK 切片写 INBOX（无响应写优先，吞吐更高）
        let write_type = if inbox
            .properties
            .contains(CharPropFlags::WRITE_WITHOUT_RESPONSE)
        {
            WriteType::WithoutResponse
        } else {
            WriteType::WithResponse
        };
        let peer = peripheral.clone();
        let outbox_close = outbox.clone();
        let aired_w = aired_bytes.clone();
        let in_tx_writer = in_tx_shared.clone();
        let out_q_writer = out_queue.clone();
        tokio::spawn(async move {
            let mut slicer = SliceEncoder::new();
            let mut sent_any = false;
            let mut write_failed = false;
            while let Some(bytes) = outgoing_rx.recv().await {
                let mut failed = false;
                for piece in slicer.encode(&bytes) {
                    // 写看门狗（v2.6.5，#18）：单片写超过 10 秒视为无线电
                    // 栈楔死——旧版无超时，队列有货、帧流停滞时只能干等
                    // 双边心跳判死（真机实证冻结 19 秒以上）。超时即按写
                    // 失败拆链，服务层走故障断开 + 自动重连（重连会重新
                    // 扫描捕获，不用缓存句柄硬连）。
                    match tokio::time::timeout(
                        std::time::Duration::from_secs(10),
                        peer.write(&inbox, &piece, write_type),
                    )
                    .await
                    {
                        Ok(Ok(())) => {
                            sent_any = true;
                            aired_w.fetch_add(
                                piece.len() as u64,
                                std::sync::atomic::Ordering::Relaxed,
                            );
                        }
                        Ok(Err(e)) => {
                            // 写失败是会话死因之一，落 essential 再拆链（旧版静默）
                            crate::probe::log(
                                "ble",
                                &format!("客户端：写失败（{}），主动断开链路", ble_err(e)),
                            );
                            failed = true;
                            break;
                        }
                        Err(_) => {
                            crate::probe::log(
                                "ble",
                                "客户端：写超时（单片 10 秒未完成，疑似无线电栈楔死），主动断开链路",
                            );
                            failed = true;
                            break;
                        }
                    }
                }
                if failed {
                    write_failed = true;
                    break;
                }
            }
            // 同步关闭入站通道（读端立即 EOF，不等通知流延迟关闭）与出站队列
            let _ = in_tx_writer
                .lock()
                .unwrap_or_else(|e| e.into_inner())
                .take();
            out_q_writer.close();
            // 正常收尾且刚发过帧（如 Goodbye）：WriteWithoutResponse 仅提交到 HCI 缓冲，
            // 稍等 120ms 让告别帧飞出无线电再退订断连，避免对端收不到 Goodbye 而误触发重连。
            if !write_failed && sent_any && write_type == WriteType::WithoutResponse {
                tokio::time::sleep(std::time::Duration::from_millis(120)).await;
            }
            // 先尽力退订 OUTBOX CCCD（通知对端外设立刻清会话），再断开底层 GATT 链路
            let _ = tokio::time::timeout(
                std::time::Duration::from_millis(400),
                peer.unsubscribe(&outbox_close),
            )
            .await;
            let _ =
                tokio::time::timeout(std::time::Duration::from_secs(2), peer.disconnect()).await;
        });

        Ok(Conn::new_channel(
            stream,
            format!("ble:{device_id}"),
            out_queue,
            aired_bytes,
        ))
    }
}

// ================= 服务端（广播 / 被连接） =================

/// BLE 服务端句柄：广播中，其他设备可扫描到本机并连入。
pub struct BleServer {
    peripheral: Arc<Mutex<GattPeripheral>>,
    local_name: String,
}

fn adv_name_for_platform(local_name: &str) -> String {
    #[cfg(target_os = "macos")]
    {
        fit_macos_adv_local_name(local_name)
    }
    #[cfg(not(target_os = "macos"))]
    {
        local_name.to_string()
    }
}

/// 检查并在广播停止时自动恢复 BLE 广播（休眠唤醒、蓝牙短暂抖动后自愈）。
/// 返回 Ok(true) 表示检测到广播已停并成功重启，Ok(false) 表示已在广播或蓝牙未开。
async fn ensure_ble_advertising(
    peripheral: &Arc<Mutex<GattPeripheral>>,
    local_name: &str,
    trigger: &str,
) -> Result<bool, TransportError> {
    let mut p = peripheral.lock().await;
    let powered =
        match tokio::time::timeout(std::time::Duration::from_secs(3), p.is_powered()).await {
            Ok(Ok(v)) => v,
            Ok(Err(e)) => return Err(ble_err(e)),
            Err(_) => return Err(TransportError::Ble("检查蓝牙状态超时".into())),
        };
    if !powered {
        return Ok(false);
    }
    let adv =
        match tokio::time::timeout(std::time::Duration::from_secs(3), p.is_advertising()).await {
            Ok(Ok(v)) => v,
            Ok(Err(e)) => return Err(ble_err(e)),
            Err(_) => return Err(TransportError::Ble("检查广播状态超时".into())),
        };
    if adv {
        return Ok(false);
    }
    let adv_name = adv_name_for_platform(local_name);
    crate::probe::log(
        "ble",
        &format!(
            "服务端检测到广播已停止（触发源：{trigger}），正在自动恢复广播（广播名 {adv_name}）"
        ),
    );
    match tokio::time::timeout(
        std::time::Duration::from_secs(6),
        p.start_advertising(&adv_name, &[SERVICE_UUID]),
    )
    .await
    {
        Ok(Ok(())) => {
            crate::probe::log(
                "ble",
                &format!("服务端自动恢复广播成功（触发源：{trigger}）"),
            );
            Ok(true)
        }
        Ok(Err(e)) => {
            let e = ble_err(e);
            crate::probe::log(
                "ble",
                &format!("服务端自动恢复广播失败（触发源：{trigger}）：{e}"),
            );
            Err(e)
        }
        Err(_) => {
            crate::probe::log(
                "ble",
                &format!("服务端自动恢复广播超时（触发源：{trigger}）"),
            );
            Err(TransportError::Ble("自动恢复广播超时".into()))
        }
    }
}

impl BleServer {
    /// 本机广播名。
    pub fn local_name(&self) -> &str {
        &self.local_name
    }

    /// 蓝牙是否已开启。
    pub async fn is_powered(&self) -> bool {
        self.peripheral
            .lock()
            .await
            .is_powered()
            .await
            .unwrap_or(false)
    }

    /// 若蓝牙开启但广播已意外停止（如系统睡眠唤醒、蓝牙栈重置后），自动重新开始广播。
    pub async fn ensure_advertising(&self, trigger: &str) -> Result<bool, TransportError> {
        ensure_ble_advertising(&self.peripheral, &self.local_name, trigger).await
    }

    /// 停止广播。
    pub async fn stop(&self) {
        let _ = self.peripheral.lock().await.stop_advertising().await;
    }
}

/// 服务端当前活跃会话句柄（v1.5.3）：绑定代际号 `gen`、入站发送端与出站队列，
/// 新客户端订阅替换旧连接、对端退订、或出站泵写失败时统一原子收尾：
/// 1) 立刻关闭旧 out_queue 并凭 gen 隔离旧写泵，杜绝残片污染新重连会话的字节流；
/// 2) 出站泵失败/超时即刻摘除 link，触发读端 EOF，秒级进入断线重连。
struct ActiveBleLink {
    gen: u64,
    client: String,
    incoming_tx: mpsc::Sender<Vec<u8>>,
    out_queue: Arc<OutQueue>,
    slicer: SliceDecoder,
}

/// 启动 GATT 服务端：注册服务与特征、开始广播。
/// 返回句柄与入站连接接收端：每个连入并订阅成功的对端产生一个 Conn。
pub async fn start_ble_server(
    local_name: &str,
) -> Result<(BleServer, mpsc::Receiver<Conn>), TransportError> {
    let (event_tx, mut event_rx) = mpsc::channel::<PeripheralEvent>(128);
    let mut peripheral = GattPeripheral::new(event_tx).await.map_err(ble_err)?;
    let mut powered = peripheral.is_powered().await.map_err(ble_err)?;
    if !powered {
        // macOS CoreBluetooth 刚创建 CBPeripheralManager 时状态恒为 Unknown，
        // 需等系统回调 StateUpdate（最多 3 秒），否则 M2 等 Mac 启动必误报未开启。
        let deadline = tokio::time::Instant::now() + std::time::Duration::from_secs(3);
        while !powered && tokio::time::Instant::now() < deadline {
            match tokio::time::timeout(std::time::Duration::from_millis(100), event_rx.recv()).await
            {
                Ok(Some(PeripheralEvent::StateUpdate { is_powered })) => {
                    powered = is_powered;
                }
                Ok(Some(_)) => {}
                Ok(None) => break,
                Err(_) => {
                    powered = peripheral.is_powered().await.map_err(ble_err)?;
                }
            }
        }
    }
    if !powered {
        #[cfg(target_os = "macos")]
        return Err(TransportError::Ble(
            "蓝牙未开启或未授予 BlueLink 蓝牙权限（请在「系统设置 → 隐私与安全性 → 蓝牙」允许后重启应用）"
                .into(),
        ));
        #[cfg(not(target_os = "macos"))]
        return Err(TransportError::Ble("蓝牙未开启，请先打开系统蓝牙".into()));
    }
    // 关键步骤先落日志再做事：进程若死在动作里，日志尾部即崩溃点（下同）
    crate::probe::log_step("ble", "服务端：正在发布服务（注册 BlueLink 服务与特征）");
    peripheral
        .add_service(&Service {
            uuid: SERVICE_UUID,
            primary: true,
            characteristics: vec![
                Characteristic {
                    uuid: INBOX_UUID,
                    properties: vec![
                        CharacteristicProperty::Write,
                        CharacteristicProperty::WriteWithoutResponse,
                    ],
                    permissions: vec![AttributePermission::Writeable],
                    value: None,
                    descriptors: vec![],
                },
                Characteristic {
                    uuid: OUTBOX_UUID,
                    properties: vec![CharacteristicProperty::Notify, CharacteristicProperty::Read],
                    permissions: vec![AttributePermission::Readable],
                    value: None,
                    descriptors: vec![],
                },
            ],
        })
        .await
        .map_err(ble_err)?;
    crate::probe::log_step(
        "ble",
        &format!(
            "服务端：服务发布成功（服务 {SERVICE_UUID}，写入特征 {INBOX_UUID}、通知特征 {OUTBOX_UUID}）"
        ),
    );
    let adv_name = adv_name_for_platform(local_name);
    crate::probe::log_step("ble", "服务端：正在启动广播");
    peripheral
        .start_advertising(&adv_name, &[SERVICE_UUID])
        .await
        .map_err(ble_err)?;
    crate::probe::log_step(
        "ble",
        &format!(
            "服务端：广播启动请求已接受（可连接、可发现）；广播内容：服务 {SERVICE_UUID}、本机名 {local_name}{}（广播包由系统按已发布服务自动生成）",
            if adv_name != local_name {
                format!("（BLE 主包短名 {adv_name}）")
            } else {
                String::new()
            }
        ),
    );

    // 广播真状态验证（2026-11-19 真机定案后加）：库的 start_advertising 只
    // 发起请求，不等 Windows 把广播状态转到 Started；广播被系统中止时库也
    // 只写一行自己的 debug 日志、不通知应用——不验证的话状态行会「报喜不
    // 报忧」（显示已开启、空中其实没有广播）。这里轮询 is_advertising 确认
    // 真在广播（5 秒内每 500ms 一次），确认不了就如实报错，检查过程留日志。
    let mut advertising = false;
    for i in 0..10 {
        tokio::time::sleep(std::time::Duration::from_millis(500)).await;
        match peripheral.is_advertising().await {
            Ok(true) => {
                advertising = true;
                crate::probe::log_step(
                    "ble",
                    &format!("服务端广播状态确认：已在广播（启动后第 {} 次检查）", i + 1),
                );
                break;
            }
            Ok(false) => {}
            Err(e) => {
                crate::probe::log("ble", &format!("服务端广播状态检查出错：{}", ble_err(e)));
                break;
            }
        }
    }
    if !advertising {
        crate::probe::log("ble", "服务端广播状态确认失败：启动后 5 秒仍未进入广播状态");
        return Err(TransportError::Ble(
            "广播启动后未能确认处于广播状态（系统可能拒绝了广播请求），对方将无法发现本机".into(),
        ));
    }

    let peripheral = Arc::new(Mutex::new(peripheral));
    let (inbound_tx, inbound_rx) = mpsc::channel::<Conn>(4);

    // 服务端事件循环：订阅建立链路，写入喂字节，取消订阅即断链
    let pump_peripheral = peripheral.clone();
    let adv_local_name = local_name.to_string();
    tokio::spawn(async move {
        let link: Arc<std::sync::Mutex<Option<ActiveBleLink>>> =
            Arc::new(std::sync::Mutex::new(None));
        let link_gen = Arc::new(std::sync::atomic::AtomicU64::new(0));
        while let Some(event) = event_rx.recv().await {
            match event {
                PeripheralEvent::CharacteristicSubscriptionUpdate {
                    request,
                    subscribed,
                } if request.characteristic == OUTBOX_UUID => {
                    crate::probe::log_step(
                        "ble",
                        &format!(
                            "服务端：收到订阅变更（对方 {}，{}），开始处理",
                            request.client,
                            if subscribed { "订阅" } else { "取消订阅" }
                        ),
                    );
                    if subscribed {
                        let my_gen = link_gen.fetch_add(1, std::sync::atomic::Ordering::SeqCst) + 1;
                        let (stream, ends) = channel_stream_with_depth(BLE_OUT_QUEUE_FRAMES);
                        let StreamEnds {
                            incoming_tx,
                            mut outgoing_rx,
                            out_queue,
                            aired_bytes,
                        } = ends;
                        let prev = {
                            let mut g = link.lock().unwrap_or_else(|e| e.into_inner());
                            g.replace(ActiveBleLink {
                                gen: my_gen,
                                client: request.client.clone(),
                                incoming_tx,
                                out_queue: out_queue.clone(),
                                slicer: SliceDecoder::new("ble"),
                            })
                        };
                        // 立即关闭并丢弃旧链路：旧读端立刻 EOF，旧出站泵因 gen 失效与
                        // out_queue 关闭立刻停发，绝不把旧帧残片写进新会话的字节流。
                        if let Some(old) = prev {
                            old.out_queue.close();
                            drop(old);
                        }
                        let out_peripheral = pump_peripheral.clone();
                        let out_client = request.client.clone();
                        let aired_s = aired_bytes.clone();
                        let link_for_pump = link.clone();
                        let gen_for_pump = link_gen.clone();
                        let out_q_for_pump = out_queue.clone();
                        tokio::spawn(async move {
                            let mut sent_once = false;
                            let mut slicer = SliceEncoder::new();
                            while let Some(bytes) = outgoing_rx.recv().await {
                                if gen_for_pump.load(std::sync::atomic::Ordering::SeqCst) != my_gen
                                {
                                    break;
                                }
                                let mut failed = false;
                                for piece in slicer.encode(&bytes) {
                                    if gen_for_pump.load(std::sync::atomic::Ordering::SeqCst)
                                        != my_gen
                                    {
                                        failed = true;
                                        break;
                                    }
                                    // 锁只罩单片（旧版罩整帧：256KB 一帧上千片
                                    // 全程持锁，订阅事件/状态查询都被堵在后面）
                                    let mut p = out_peripheral.lock().await;
                                    if gen_for_pump.load(std::sync::atomic::Ordering::SeqCst)
                                        != my_gen
                                    {
                                        failed = true;
                                        break;
                                    }
                                    // 通知发送加 5 秒超时与失败定案行（essential）：
                                    // 2026-11-20 真机实证——HelloAck 在这一段被
                                    // 静默吞掉（对端记「已回」、本机永收不到），
                                    // 旧代码 is_err 只 break 不记日志、挂死更是
                                    // 无声无息。从此失败/超时都在日志留痕。
                                    match tokio::time::timeout(
                                        std::time::Duration::from_secs(5),
                                        p.update_characteristic(OUTBOX_UUID, piece.clone()),
                                    )
                                    .await
                                    {
                                        Ok(Ok(())) => {
                                            aired_s.fetch_add(
                                                piece.len() as u64,
                                                std::sync::atomic::Ordering::Relaxed,
                                            );
                                        }
                                        Ok(Err(e)) => {
                                            crate::probe::log(
                                                "ble",
                                                &format!(
                                                    "服务端：通知发送失败（对方 {out_client}）：{}，链路断开",
                                                    ble_err(e)
                                                ),
                                            );
                                            failed = true;
                                            break;
                                        }
                                        Err(_) => {
                                            crate::probe::log(
                                                "ble",
                                                &format!(
                                                    "服务端：通知发送超时（对方 {out_client}，5 秒未完成），链路断开"
                                                ),
                                            );
                                            failed = true;
                                            break;
                                        }
                                    }
                                }
                                if failed {
                                    break;
                                }
                                if !sent_once {
                                    sent_once = true;
                                    crate::probe::log_step(
                                        "ble",
                                        &format!(
                                            "服务端：首帧通知已发出（对方 {out_client}，{} 字节）",
                                            bytes.len()
                                        ),
                                    );
                                }
                            }
                            // 出站泵退出（发送失败 / 超时 / 本端 close）：立刻关闭队列，
                            // 且若本代仍是活跃链路，立刻摘除 link 触发读端 EOF，
                            // 不让服务层傻等 15 秒心跳才发现对端已断。
                            out_q_for_pump.close();
                            let stale = {
                                let mut g = link_for_pump.lock().unwrap_or_else(|e| e.into_inner());
                                if g.as_ref().is_some_and(|cur| cur.gen == my_gen) {
                                    g.take()
                                } else {
                                    None
                                }
                            };
                            drop(stale);
                        });
                        crate::probe::log_step(
                            "ble",
                            &format!(
                                "服务端：有设备连入并订阅通知（对方 {}），链路建立，等待握手",
                                request.client
                            ),
                        );
                        let conn = Conn::new_channel(
                            stream,
                            format!("ble:{}", request.client),
                            out_queue,
                            aired_bytes,
                        );
                        if inbound_tx.send(conn).await.is_err() {
                            break;
                        }
                    } else {
                        let removed = {
                            let mut g = link.lock().unwrap_or_else(|e| e.into_inner());
                            if g.as_ref().is_some_and(|cur| cur.client == request.client) {
                                g.take()
                            } else {
                                None
                            }
                        };
                        if let Some(old) = removed {
                            // 会话结束的原因行升 essential：普通模式下也要能查到
                            // 「对端退订」这个真实死因（旧版仅 verbose 有行）
                            crate::probe::log(
                                "ble",
                                &format!(
                                    "服务端：对方取消订阅，链路断开（对方 {}）",
                                    request.client
                                ),
                            );
                            old.out_queue.close();
                            drop(old); // 发送端随之丢弃，读端收到 EOF，服务层结束会话
                        }
                    }
                }
                PeripheralEvent::WriteRequest {
                    request,
                    value,
                    responder,
                    ..
                } => {
                    // 切片序号验收后喂流；通道满时**等**而不是丢（v2.6.2）：
                    // 旧版 try_send 满即丢片是字节流失步的实锤来源之一。
                    // 事件循环在此短暂等待只是把背压传给对端的写请求，
                    // 读端排空很快，不会久堵；通道已关（会话收尾）才放弃。
                    let mut deliver: Vec<Vec<u8>> = Vec::new();
                    let mut target_tx: Option<mpsc::Sender<Vec<u8>>> = None;
                    {
                        let mut g = link.lock().unwrap_or_else(|e| e.into_inner());
                        if let Some(cur) = g.as_mut() {
                            if request.characteristic == INBOX_UUID && cur.client == request.client
                            {
                                deliver = cur.slicer.decode(&value);
                                target_tx = Some(cur.incoming_tx.clone());
                            }
                        }
                    }
                    if let Some(tx) = target_tx {
                        for bytes in deliver {
                            if tx.send(bytes).await.is_err() {
                                crate::probe::log(
                                    "ble",
                                    "服务端：入站通道已关闭，丢弃一帧入站数据（会话收尾中）",
                                );
                                break;
                            }
                        }
                    }
                    let _ = responder.send(WriteRequestResponse {
                        response: RequestResponse::Success,
                    });
                }
                PeripheralEvent::ReadRequest { responder, .. } => {
                    let _ = responder.send(ReadRequestResponse {
                        value: Vec::new(),
                        response: RequestResponse::Success,
                    });
                }
                PeripheralEvent::StateUpdate { is_powered } => {
                    if !is_powered {
                        // 无线电状态抖动不拆链（2026-11-20 双机日志实锤的
                        // 静默杀会话路径）：Radio.StateChanged 在扫描/查询
                        // 并发时可报瞬态非 On，旧版据此直接清链路——链路
                        // 其实没断、广播与事件循环都还活着，服务层却收到
                        // EOF 无声结束会话，对端 28 秒后才靠人工察觉。
                        // 从此只落 essential 观察行：真关电/真断链会经
                        // 通知失败、心跳判死等路径收尾，不靠这条事件。
                        crate::probe::log(
                            "ble",
                            "服务端：蓝牙无线电状态报告关闭（瞬态抖动不拆链，继续观察）",
                        );
                    } else {
                        crate::probe::log_step("ble", "服务端：蓝牙无线电状态开启");
                        // v1.5.3：蓝牙从关闭/休眠恢复开启时，macOS/Windows 往往已
                        // 停止广播，主动核查并恢复广播，防止对端重连时永远扫不到本机。
                        let p_adv = pump_peripheral.clone();
                        let name_adv = adv_local_name.clone();
                        tokio::spawn(async move {
                            let _ =
                                ensure_ble_advertising(&p_adv, &name_adv, "蓝牙状态恢复开启").await;
                        });
                    }
                }
                _ => {}
            }
        }
        // 事件循环退出（外设事件通道关闭）必须留痕：旧版静默退出，
        // 服务端整体聋掉也无从排查
        if let Some(old) = link.lock().unwrap_or_else(|e| e.into_inner()).take() {
            old.out_queue.close();
        }
        crate::probe::log(
            "ble",
            "服务端：外设事件循环结束（事件通道关闭），服务端停止工作",
        );
    });

    Ok((
        BleServer {
            peripheral,
            local_name: local_name.to_string(),
        },
        inbound_rx,
    ))
}

#[cfg(test)]
mod tests {
    use super::*;
    use bluelink_protocol::{Control, Frame};

    fn dev(id: &str, name: &str, rssi: Option<i16>) -> FoundDevice {
        FoundDevice {
            id: id.to_string(),
            name: name.to_string(),
            rssi,
            paired: false,
        }
    }

    /// 同名多身份合并：同台机器的轮换随机地址合成一条，代表取信号最强者，
    /// 位置留在首次出现处；未知设备不合并；不同名互不影响。
    #[test]
    fn 同名设备合并取最强信号() {
        let merged = merge_same_name(vec![
            dev("addr-old", "LAPTOP-A", Some(-92)), // 旧地址：信号停在弱值（0 格）
            dev("addr-x", "未知设备", Some(-50)),
            dev("addr-new", "LAPTOP-A", Some(-45)), // 当前地址：满格
            dev("addr-y", "未知设备", Some(-60)),
            dev("addr-b", "LAPTOP-B", Some(-70)),
        ]);
        assert_eq!(merged.len(), 4);
        assert_eq!(merged[0].name, "LAPTOP-A");
        assert_eq!(merged[0].id, "addr-new");
        assert_eq!(merged[0].rssi, Some(-45));
        assert_eq!(merged[1].name, "未知设备");
        assert_eq!(merged[2].name, "未知设备");
        assert_eq!(merged[3].name, "LAPTOP-B");
    }

    /// 合并时代表无信号而新身份有信号：新身份接替（不许把有信号的吞成无信号）。
    #[test]
    fn 同名合并无信号被有信号接替() {
        let merged = merge_same_name(vec![
            dev("a1", "LAPTOP-A", None),
            dev("a2", "LAPTOP-A", Some(-80)),
        ]);
        assert_eq!(merged.len(), 1);
        assert_eq!(merged[0].id, "a2");
        assert_eq!(merged[0].rssi, Some(-80));
    }

    /// 通道字节流经定长分片泵后仍能无损承载协议帧（含 300KB 大帧）。
    #[tokio::test]
    async fn 通道流分片重组无损() {
        let (stream_a, ends_a) = channel_stream();
        let (stream_b, ends_b) = channel_stream();
        // 交叉泵：A 出 → 64 字节分片 → B 入；B 出 → A 入
        let mut a_out = ends_a.outgoing_rx;
        let b_in = ends_b.incoming_tx.clone();
        tokio::spawn(async move {
            while let Some(bytes) = a_out.recv().await {
                for piece in bytes.chunks(64) {
                    if b_in.send(piece.to_vec()).await.is_err() {
                        return;
                    }
                }
            }
        });
        let mut b_out = ends_b.outgoing_rx;
        let a_in = ends_a.incoming_tx.clone();
        tokio::spawn(async move {
            while let Some(bytes) = b_out.recv().await {
                for piece in bytes.chunks(64) {
                    if a_in.send(piece.to_vec()).await.is_err() {
                        return;
                    }
                }
            }
        });
        let a = Conn::new(stream_a, "ble:test-a".into());
        let b = Conn::new(stream_b, "ble:test-b".into());
        a.send(&Frame::Control(Control::Ping)).await.unwrap();
        assert_eq!(b.recv().await.unwrap(), Frame::Control(Control::Ping));
        let big = Frame::Chunk(bluelink_protocol::FileChunk {
            transfer_id: "12345678-1234-1234-1234-1234567890ab".to_string(),
            offset: 0,
            compression: bluelink_protocol::COMP_NONE,
            data: vec![9u8; 300 * 1024],
        });
        b.send(&big).await.unwrap();
        assert_eq!(a.recv().await.unwrap(), big);
    }

    /// 首发成功率回归（v2.6.2 验收线）：与生产泵同构的切片通道
    /// （SliceEncoder 逐片 → SliceDecoder 验收）连续传 200 帧大小
    /// 不一的文件片，逐帧核对完整到达——目标零首发失败。
    #[tokio::test]
    async fn 切片泵连续二百次传输零失败() {
        let (stream_a, ends_a) = channel_stream();
        let (stream_b, ends_b) = channel_stream();
        let mut a_out = ends_a.outgoing_rx;
        let b_in = ends_b.incoming_tx.clone();
        tokio::spawn(async move {
            let mut enc = SliceEncoder::new();
            let mut dec = SliceDecoder::new("test");
            while let Some(bytes) = a_out.recv().await {
                for piece in enc.encode(&bytes) {
                    for frame_bytes in dec.decode(&piece) {
                        if b_in.send(frame_bytes).await.is_err() {
                            return;
                        }
                    }
                }
            }
        });
        let a = Conn::new(stream_a, "ble:rate-a".into());
        let b = Conn::new(stream_b, "ble:rate-b".into());
        // 简易 LCG 伪随机填充，内容逐帧可复现校验
        let mut seed: u32 = 0x2545;
        let mut rnd = move || {
            seed = seed.wrapping_mul(1103515245).wrapping_add(12345);
            (seed >> 16) as u8
        };
        for i in 0..200 {
            let size = 1024 + (i * 733 % 63_000);
            let data: Vec<u8> = (0..size).map(|_| rnd()).collect();
            let frame = Frame::Chunk(bluelink_protocol::FileChunk {
                transfer_id: "12345678-1234-1234-1234-1234567890ab".to_string(),
                offset: 0,
                compression: bluelink_protocol::COMP_NONE,
                data,
            });
            a.send(&frame).await.unwrap();
            let got = b.recv().await.unwrap();
            assert_eq!(got, frame, "第 {i} 帧内容不一致（首发失败）");
        }
    }

    /// 切片序号验收（v2.6.2 立、v2.6.6 #19 按重组语义改）：重复片被
    /// 丢弃计数、正常流逐字节无损；缺片在窗口内先挂起等待（不交付
    /// 也不误判），窗口占满才判定真丢并计数跳过。
    #[test]
    fn 切片序号异常被检出() {
        let data: Vec<u8> = (0..5000u32).map(|i| (i % 251) as u8).collect();
        let mut enc = SliceEncoder::new();
        let slices = enc.encode(&data);
        assert!(slices.len() > 10);
        // 正常流无损
        let mut dec = SliceDecoder::new("t");
        let mut out = Vec::new();
        for s in &slices {
            for b in dec.decode(s) {
                out.extend(b);
            }
        }
        assert_eq!(out, data);
        // 重复片：丢弃计数，内容仍无损
        let mut dec = SliceDecoder::new("t");
        let mut out = Vec::new();
        for (i, s) in slices.iter().enumerate() {
            for b in dec.decode(s) {
                out.extend(b);
            }
            if i == 2 {
                assert!(dec.decode(s).is_empty(), "重复片应被丢弃");
            }
        }
        assert_eq!(out, data);
        assert_eq!(dec.dups, 1);
        // 丢片（窗口未满）：后续片入座等待、暂不交付、不误报缺片
        let mut dec = SliceDecoder::new("t");
        let mut got = 0usize;
        for (i, s) in slices.iter().enumerate() {
            if i == 1 {
                continue;
            }
            for b in dec.decode(s) {
                got += b.len();
            }
        }
        assert_eq!(dec.gaps, 0, "窗口内缺片应先等待，不许立即判定丢失");
        assert_eq!(
            got,
            slices[0].len() - SLICE_HEADER,
            "只有缺片之前的载荷已交付"
        );
    }

    /// #19 回归（2026-11-22 真机定案复刻）：切片乱序到达（期望 232
    /// 收到 233、234 与 232 互跳的模式）必须被重组吸收——整段数据
    /// 逐字节无损、顺序正确、零缺片判定。
    #[test]
    fn 切片乱序被重组吸收() {
        // 约 40 片
        let data: Vec<u8> = (0..8000u32).map(|i| (i % 253) as u8).collect();
        let mut enc = SliceEncoder::new();
        let slices = enc.encode(&data);
        assert!(slices.len() > 30);
        // 乱序模式：每 3 片一组内逆序投递（模拟真机日志的互跳），
        // 再叠加一处跨组交换（第 10 片与第 14 片对调）
        let mut order: Vec<usize> = Vec::new();
        let mut i = 0;
        while i < slices.len() {
            let end = (i + 3).min(slices.len());
            for j in (i..end).rev() {
                order.push(j);
            }
            i = end;
        }
        order.swap(10, 14);
        let mut dec = SliceDecoder::new("t");
        let mut out = Vec::new();
        for idx in order {
            for b in dec.decode(&slices[idx]) {
                out.extend(b);
            }
        }
        assert_eq!(out, data, "乱序重组后必须逐字节一致");
        assert_eq!(dec.gaps, 0, "乱序不许被误判为丢片");
        assert!(dec.reordered > 0, "应有入座后按序交付的片");
    }

    /// #19 回归二：多文件连发（图组场景）——4 份数据首尾相接、全体
    /// 切片做确定性洗牌（窗口内乱序），重组后逐字节无损、零校验
    /// 失败的前提（字节流不错位）成立。
    #[test]
    fn 多文件连发乱序零错位() {
        let mut enc = SliceEncoder::new();
        let mut slices: Vec<Vec<u8>> = Vec::new();
        let mut expect_data: Vec<u8> = Vec::new();
        for f in 0..4u32 {
            let data: Vec<u8> = (0..(20_000 + f * 7_777))
                .map(|i| ((i + f * 31) % 251) as u8)
                .collect();
            expect_data.extend_from_slice(&data);
            slices.extend(enc.encode(&data));
        }
        // 窗口内洗牌：按 16 片一组组内 LCG 洗牌（乱序幅度 < 窗口 64）
        let mut seed: u32 = 0x99;
        let mut rnd = move || {
            seed = seed.wrapping_mul(1103515245).wrapping_add(12345);
            (seed >> 16) as usize
        };
        let mut shuffled: Vec<Vec<u8>> = Vec::new();
        for chunk in slices.chunks(16) {
            let mut v: Vec<Vec<u8>> = chunk.to_vec();
            for i in (1..v.len()).rev() {
                let j = rnd() % (i + 1);
                v.swap(i, j);
            }
            shuffled.extend(v);
        }
        let mut dec = SliceDecoder::new("t");
        let mut out = Vec::new();
        for s in &shuffled {
            for b in dec.decode(s) {
                out.extend(b);
            }
        }
        assert_eq!(out, expect_data, "多文件连发乱序后字节流必须逐字节一致");
        assert_eq!(dec.gaps, 0);
    }

    /// #19 回归三：缺片真丢——某片永不到达，后续片把窗口占满后应
    /// 跳过缺片继续按序交付（只损失缺片所在帧，帧层重对齐兜底），
    /// 且跳过计数准确；迟到的缺片事后到达按重复丢弃。
    #[test]
    fn 切片真丢窗口满后跳过() {
        let n = SLICE_WINDOW + 30;
        let data: Vec<u8> = (0..(n * SLICE_DATA)).map(|i| (i % 251) as u8).collect();
        let mut enc = SliceEncoder::new();
        let slices = enc.encode(&data);
        assert_eq!(slices.len(), n);
        let mut dec = SliceDecoder::new("t");
        let mut out = Vec::new();
        for (i, s) in slices.iter().enumerate() {
            if i == 1 {
                continue; // 第 2 片永不到达
            }
            for b in dec.decode(s) {
                out.extend(b);
            }
        }
        // 期望：除缺片外全部按序交付
        let mut expected: Vec<u8> = Vec::new();
        expected.extend_from_slice(&data[..SLICE_DATA]);
        expected.extend_from_slice(&data[2 * SLICE_DATA..]);
        assert_eq!(out, expected);
        assert_eq!(dec.gaps, 1);
        assert_eq!(dec.gap_events, 1);
        // 迟到的缺片：按重复/迟到丢弃，不许再进流
        assert!(dec.decode(&slices[1]).is_empty());
    }

    /// #19 回归四：序号回绕（u16 65535 → 0）附近乱序同样正确重组。
    /// 编码器/解码器都从 0 起（生产语义），先顺序喂到回绕前夕，
    /// 再乱序投递跨回绕的尾段 8 片。
    #[test]
    fn 切片序号回绕乱序() {
        let total = 65536 + 4;
        let data: Vec<u8> = (0..(total * SLICE_DATA)).map(|i| (i % 251) as u8).collect();
        let mut enc = SliceEncoder::new();
        let slices = enc.encode(&data);
        assert_eq!(slices.len(), total);
        let mut dec = SliceDecoder::new("t");
        let mut out = Vec::new();
        for s in &slices[..total - 8] {
            for b in dec.decode(s) {
                out.extend(b);
            }
        }
        // 尾段（序号 65532,65533,65534,65535,0,1,2,3）两两交换投递
        for pair in (total - 8..total).collect::<Vec<_>>().chunks(2) {
            for idx in pair.iter().rev() {
                for b in dec.decode(&slices[*idx]) {
                    out.extend(b);
                }
            }
        }
        assert_eq!(out, data);
        assert_eq!(dec.gaps, 0);
    }

    /// v1.5.3 回归一：BLE 满队列下点击取消，立即清空未发分片、FileCancel 零阻塞插队，
    /// 对端在当前 1 个在飞分片之后立刻收到 FileCancel，且 outbound_lag 精准归零。
    #[tokio::test]
    async fn ble_取消秒清排队分片且控制帧插队不阻塞() {
        let (stream_a, ends_a) = channel_stream_with_depth(BLE_OUT_QUEUE_FRAMES);
        let (stream_b, ends_b) = channel_stream_with_depth(BLE_OUT_QUEUE_FRAMES);
        let mut a_out = ends_a.outgoing_rx;
        let a_aired = ends_a.aired_bytes.clone();
        let b_in = ends_b.incoming_tx.clone();
        let a = Conn::new_channel(
            stream_a,
            "ble:mac-peer".into(),
            ends_a.out_queue,
            ends_a.aired_bytes,
        );
        let b = Conn::new_channel(
            stream_b,
            "ble:win-peer".into(),
            ends_b.out_queue,
            ends_b.aired_bytes,
        );
        assert!(a.is_ble());

        // 灌满 3 帧 BLE 批量队列（1 帧被泵取走模拟在飞 + 2 帧排队未发）
        for i in 0..BLE_OUT_QUEUE_FRAMES {
            a.send(&Frame::Chunk(bluelink_protocol::FileChunk {
                transfer_id: "tid-cancel".into(),
                offset: (i * 8192) as u64,
                compression: bluelink_protocol::COMP_NONE,
                data: vec![i as u8; 8192],
            }))
            .await
            .unwrap();
        }
        // 泵取出第 1 帧并按住（模拟慢速 BLE 正在空中发送该 8KB 帧）：
        // 此时 1 帧在飞 + 2 帧排队 = 3 个背压槽位已满
        let inflight = a_out.recv().await.unwrap();
        // 第 4 帧必须被背压阻塞，且超时取消后 0 字节写入（取消安全）
        let backpressured = tokio::time::timeout(
            std::time::Duration::from_millis(30),
            a.send(&Frame::Chunk(bluelink_protocol::FileChunk {
                transfer_id: "tid-cancel".into(),
                offset: (BLE_OUT_QUEUE_FRAMES * 8192) as u64,
                compression: bluelink_protocol::COMP_NONE,
                data: vec![9u8; 8192],
            })),
        )
        .await;
        assert!(backpressured.is_err(), "满 3 槽时第 4 帧必须背压阻塞");

        // 点击取消：立刻丢弃 2 个排队未发分片，并零阻塞插队发送 FileCancel
        let (dropped_frames, dropped_bytes) = a.cancel_transfer("tid-cancel");
        assert_eq!(dropped_frames, 2, "应立即清空队列中 2 个未发分片");
        assert!(dropped_bytes > 16_000);
        tokio::time::timeout(
            std::time::Duration::from_millis(100),
            a.send(&Frame::Control(Control::FileCancel {
                transfer_id: "tid-cancel".into(),
            })),
        )
        .await
        .expect("FileCancel 不得被批量槽位阻塞")
        .unwrap();

        // 当前 1 个在飞分片发完释放，下一帧必须是 FileCancel（排队旧分片零发送）
        b_in.send(inflight.to_vec()).await.unwrap();
        a_aired.fetch_add(inflight.len() as u64, std::sync::atomic::Ordering::Relaxed);
        drop(inflight);

        let next = a_out.recv().await.unwrap();
        b_in.send(next.to_vec()).await.unwrap();
        a_aired.fetch_add(next.len() as u64, std::sync::atomic::Ordering::Relaxed);
        drop(next);

        assert_eq!(a.outbound_lag(), 0, "取消并排空后 outbound_lag 应精确归零");

        // 对端只收到第 1 片，紧接着就收到 FileCancel
        match b.recv().await.unwrap() {
            Frame::Chunk(ch) => assert_eq!(ch.offset, 0),
            other => panic!("首帧应为在飞的第 1 片，实际 {other:?}"),
        }
        assert_eq!(
            b.recv().await.unwrap(),
            Frame::Control(Control::FileCancel {
                transfer_id: "tid-cancel".into()
            })
        );
    }

    /// v1.5.3 回归二：正常文件传输中 FileOffer → FileChunk* → FileDone 严格 FIFO，
    /// FileDone 绝不得插队到同文件分片之前。
    #[tokio::test]
    async fn 普通文件传输_file_done绝不超越分片() {
        let (stream_a, ends_a) = channel_stream_with_depth(OUT_QUEUE_FRAMES);
        let (stream_b, ends_b) = channel_stream_with_depth(OUT_QUEUE_FRAMES);
        let mut a_out = ends_a.outgoing_rx;
        let b_in = ends_b.incoming_tx.clone();
        let a = Conn::new_channel(
            stream_a,
            "classic:AA:BB".into(),
            ends_a.out_queue,
            ends_a.aired_bytes,
        );
        let b = Conn::new_channel(
            stream_b,
            "classic:CC:DD".into(),
            ends_b.out_queue,
            ends_b.aired_bytes,
        );
        assert!(!a.is_ble());

        a.send(&Frame::Control(Control::FileOffer {
            transfer_id: "tid-ok".into(),
            msg_id: "m1".into(),
            name: "a.bin".into(),
            size: 16384,
            sha256: "0".repeat(64),
            mime: None,
            group: None,
            update_pkg: false,
        }))
        .await
        .unwrap();
        for off in [0u64, 8192] {
            a.send(&Frame::Chunk(bluelink_protocol::FileChunk {
                transfer_id: "tid-ok".into(),
                offset: off,
                compression: bluelink_protocol::COMP_NONE,
                data: vec![1u8; 8192],
            }))
            .await
            .unwrap();
        }
        a.send(&Frame::Control(Control::FileDone {
            transfer_id: "tid-ok".into(),
            sha256: None,
        }))
        .await
        .unwrap();

        for _ in 0..4 {
            let f = a_out.recv().await.unwrap();
            b_in.send(f.to_vec()).await.unwrap();
        }

        assert!(matches!(
            b.recv().await.unwrap(),
            Frame::Control(Control::FileOffer { .. })
        ));
        match b.recv().await.unwrap() {
            Frame::Chunk(ch) => assert_eq!(ch.offset, 0),
            other => panic!("期望 offset=0 分片，实际 {other:?}"),
        }
        match b.recv().await.unwrap() {
            Frame::Chunk(ch) => assert_eq!(ch.offset, 8192),
            other => panic!("期望 offset=8192 分片，实际 {other:?}"),
        }
        assert!(matches!(
            b.recv().await.unwrap(),
            Frame::Control(Control::FileDone { .. })
        ));
    }

    /// v1.5.3 回归三：高优先级控制帧（ChatText / FileCancel / FileAccept）插队到
    /// 排队文件分片之前，且高优控制帧之间严格保持 FIFO（保证拒收舞步顺序不变）。
    #[tokio::test]
    async fn 高优控制帧插队且同类保序() {
        let (stream_a, ends_a) = channel_stream_with_depth(OUT_QUEUE_FRAMES);
        let (stream_b, ends_b) = channel_stream_with_depth(OUT_QUEUE_FRAMES);
        let mut a_out = ends_a.outgoing_rx;
        let b_in = ends_b.incoming_tx.clone();
        let a = Conn::new_channel(
            stream_a,
            "ble:a".into(),
            ends_a.out_queue,
            ends_a.aired_bytes,
        );
        let b = Conn::new_channel(
            stream_b,
            "ble:b".into(),
            ends_b.out_queue,
            ends_b.aired_bytes,
        );

        // 先排队 2 个文件分片
        for off in [0u64, 8192] {
            a.send(&Frame::Chunk(bluelink_protocol::FileChunk {
                transfer_id: "tid-bg".into(),
                offset: off,
                compression: bluelink_protocol::COMP_NONE,
                data: vec![7u8; 8192],
            }))
            .await
            .unwrap();
        }
        // 后发 3 个高优控制帧
        a.send(&Frame::Control(Control::ChatText {
            msg_id: "c1".into(),
            text: "先到".into(),
            reply_to: None,
            ts: 1,
        }))
        .await
        .unwrap();
        a.send(&Frame::Control(Control::FileCancel {
            transfer_id: "tid-rej".into(),
        }))
        .await
        .unwrap();
        a.send(&Frame::Control(Control::FileAccept {
            transfer_id: "tid-rej".into(),
            received: vec![(0, 100)],
        }))
        .await
        .unwrap();

        for _ in 0..5 {
            let f = a_out.recv().await.unwrap();
            b_in.send(f.to_vec()).await.unwrap();
        }

        assert!(matches!(
            b.recv().await.unwrap(),
            Frame::Control(Control::ChatText { .. })
        ));
        assert!(matches!(
            b.recv().await.unwrap(),
            Frame::Control(Control::FileCancel { .. })
        ));
        assert!(matches!(
            b.recv().await.unwrap(),
            Frame::Control(Control::FileAccept { .. })
        ));
        assert!(matches!(b.recv().await.unwrap(), Frame::Chunk(_)));
        assert!(matches!(b.recv().await.unwrap(), Frame::Chunk(_)));
    }

    /// v1.5.3 回归四：同名设备合并时，陈旧 ID 即使缓存着更高 RSSI，也必须让位给新鲜地址；
    /// 若只有陈旧地址存在（设备未换地址），则保留该地址以支持原址重连。
    #[test]
    fn 同名合并避让陈旧id优先新鲜地址() {
        let mut stale = std::collections::HashSet::new();
        stale.insert("old-mac-uuid".to_string());

        // 场景 A：旧地址 RSSI=-40（强但已陈旧），新地址 RSSI=-68（新鲜）→ 必须选新地址
        let merged = merge_same_name_prefer_fresh(
            vec![
                dev("old-mac-uuid", "MacBook-Pro", Some(-40)),
                dev("new-mac-uuid", "MacBook-Pro", Some(-68)),
            ],
            &stale,
        );
        assert_eq!(merged.len(), 1);
        assert_eq!(merged[0].id, "new-mac-uuid");

        // 场景 B：反向顺序（新鲜在前、陈旧高 RSSI 在后）→ 陈旧不得反杀新鲜
        let merged2 = merge_same_name_prefer_fresh(
            vec![
                dev("new-mac-uuid", "MacBook-Pro", Some(-68)),
                dev("old-mac-uuid", "MacBook-Pro", Some(-40)),
            ],
            &stale,
        );
        assert_eq!(merged2.len(), 1);
        assert_eq!(merged2[0].id, "new-mac-uuid");

        // 场景 C：对端未换地址，只扫到原地址 → 保留原地址
        let merged3 = merge_same_name_prefer_fresh(
            vec![dev("old-mac-uuid", "MacBook-Pro", Some(-50))],
            &stale,
        );
        assert_eq!(merged3.len(), 1);
        assert_eq!(merged3[0].id, "old-mac-uuid");
    }

    /// v1.5.3 回归五：macOS 12–15 主广播包 8 字节上限安全裁剪（ASCII / 中文 / 混合 / 空格），
    /// 绝不撕裂 UTF-8 字符且长度恒 ≤ 8 字节。
    #[test]
    fn macos_ble广播名安全裁至八字节且不撕utf8() {
        assert_eq!(fit_macos_adv_local_name("M2-Air"), "M2-Air");
        assert_eq!(fit_macos_adv_local_name("MacBook Pro"), "MacBook");
        assert_eq!(fit_macos_adv_local_name("张三的MacBook Air"), "张三");
        assert_eq!(fit_macos_adv_local_name("zpc的Mac"), "zpc的Ma");
        assert_eq!(fit_macos_adv_local_name("  MyMac  "), "MyMac");
        assert_eq!(fit_macos_adv_local_name(""), "Mac");
        assert_eq!(fit_macos_adv_local_name("   \t\n "), "Mac");
        for sample in [
            "MacBook Pro",
            "张三的MacBook Air",
            "🚀火箭MacBook",
            "A非常长的名称",
        ] {
            let cut = fit_macos_adv_local_name(sample);
            assert!(
                cut.len() <= 8,
                "样本 {sample} 裁剪结果 {cut:?} 超出 8 字节（{}B）",
                cut.len()
            );
            assert!(!cut.is_empty());
        }
    }

    /// v1.5.3 回归六：BLE 扫描缓存自动淘汰离线（>30s）与上轮扫描残留僵尸 RPA（4s 后零活跃），
    /// 事件流未激活时绝不误杀合法设备。
    #[test]
    fn ble_扫描缓存自动淘汰离线与上轮僵尸rpa() {
        let now = std::time::Instant::now();
        let sec = std::time::Duration::from_secs;

        // 事件流未激活：永不误杀
        assert!(!is_ble_scan_entry_expired(
            None,
            Some(now - sec(10)),
            now,
            false
        ));
        // 刚收到广播（2s 前）且在本轮扫描（5s 前起）之后：活跃保留
        assert!(!is_ble_scan_entry_expired(
            Some(now - sec(2)),
            Some(now - sec(5)),
            now,
            true
        ));
        // 上轮扫描残留僵尸（10s 前见过，本轮扫描已跑 5s 从未再广播）：淘汰
        assert!(is_ble_scan_entry_expired(
            Some(now - sec(10)),
            Some(now - sec(5)),
            now,
            true
        ));
        // 刚开启本轮扫描 2s（未满 4s 宽限期），暂不淘汰
        assert!(!is_ble_scan_entry_expired(
            Some(now - sec(10)),
            Some(now - sec(2)),
            now,
            true
        ));
        // 超过 30 秒无任何广播（已离线或 RPA 已轮换）：直接淘汰
        assert!(is_ble_scan_entry_expired(
            Some(now - sec(35)),
            Some(now - sec(1)),
            now,
            true
        ));
    }
}
