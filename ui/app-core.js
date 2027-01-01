// BlueLink 前端逻辑：调用 Tauri 命令、订阅后端事件、渲染三栏界面。
// 定位链路全局只有一条：locateMessage（会话切换→加载→滚动→高亮），标签/收藏/搜索/置顶共用。
const { invoke } = window.__TAURI__.core;
const { listen } = window.__TAURI__.event;

const $ = (id) => document.getElementById(id);
const state = {
  identity: null,
  connected: false,
  peerName: null,
  view: "chat",
  peerConvId: null,
  peerConvTitle: "", // ㉛ 当前打开的设备会话标题（顶栏如实用）
  // 入口模型定版（v2.6.4，用户 2026-11-22 亲自复述确认）：会话详情只许由
  // 明确动作打开——会话列表点选、连接成功落点、定位/通知直达；本旗标
  // 记「详情已被打开过」，左栏「聊天」的分流（goChat）以它为恢复优先据。
  chatDetailOpen: false,
  connectedConvId: null, // ㉛ 实际连接的对端会话 id（落点规则用）
  linkState: "off", // #17 连接链路状态：off/connecting/on/reconnecting（断开钮显隐的唯一依据）
  aiConvId: "ai-default",
  replyTo: null,
  renderedChat: new Set(),
  renderedAi: new Set(),
  aiGenerating: false,
  pendingAskRef: null, // ㉒ 问AI 待发送的引用 { convId, msgId }
  locateInProgress: false, // ㉔ 定位期间抑制 loadAiMessages 并发重渲染
  streamEl: null,
  streamText: "",
  streamWaiting: false,
  streamRaf: 0,
  categories: [],
  catEditId: null,
  pendingFiles: [],
  aiPendingAtt: [], // AI 文本附件待发队列（v1.0.1）：{path, name, size, content}
  aiAttMap: {}, // 当前 AI 会话的附件清单（message_id → [{name,size,path}]）
  transferMap: {},
  // #2 传输权威记账（v2.6.6）：transfer_id → { msgId, received,
  // total, state }。事件先记账再上屏；气泡迟建（分页补页/重渲染）
  // 时按账回放进度与终态。旧版只有 transferMap 单向映射 + 事件
  // 到达时现查气泡 + lastFileBubble 单例兜底：连珠速发时事件先于
  // 气泡到达、或重渲染把单例换掉，进度就冻在半路（v2.6.5 验后
  // #2 真机实锤：文件 130ms 已达，前端双双冻在 66%）。
  transfers: {},
  // 滚动定版（v2.6.2，用户亲自收口）：每容器一个跟随开关——贴底时
  // 为 true；用户手势（滚轮/触摸/拖滚动条/键盘）一出立即置 false，
  // 不靠位置猜；恢复只由自滚回底/点回到最新/本人发送触发。
  follow: { chat: true, ai: true },
  // QA 359：每容器最后一次 scroll 事件时的滚动锚点 { top, height, client }
  // ——窗口恢复时判“真贴底”用。容差内上滑（follow 仍真）时锚点距底 >0，
  // 恢复须按锚点还原阅读位置、不许三拍贴底；真贴底时锚点距底约 0，
  // 恢复才贴底（新消息/图片定型仍贴得住，v1.0.4 #7 原用途不变）。
  scrollAnchor: { chat: null, ai: null },
  aiWaitRows: {}, // #3：各消息容器当前的 AI 等待行（按 container.id 登记），问题行落库渲染时锚定到其正下方
  quoteFrom: null,
  favIds: new Set(),
  pins: [],
  pinIds: new Set(),
  btDevice: null,
  btDeviceName: null,
  connectTransport: null, // 本次连接用的传输（自发起时记下，已连接卡副行用；被动连入时为 null）
  devMode: false,
};

function esc(s) {
  return String(s ?? "").replace(/[&<>"']/g, (c) => ({
    "&": "&amp;", "<": "&lt;", ">": "&gt;", '"': "&quot;", "'": "&#39;",
  }[c]));
}

/** 极简 Markdown：代码块、行内代码、加粗、换行（AI 回复用）。 */
// ---- AI 回复 Markdown 渲染（⑩⑫，v2.6.1）----
// AI 页与聊天 @AI 气泡共用。原则：先按行切分原始文本，代码块收原始
// 代码（显示时转义、复制时给原文），其余行先转义再套行内格式——原始
// HTML 永远进不了 DOM。流式中途的半截 Markdown 必须容错：未闭合的
// 围栏先按代码块渲染（等后续分片补上闭合围栏自然成型）。
// 代码块原文按全局序号暂存：渲染出的 HTML 只带序号，复制按钮按序号
// 取原文（塞进 HTML 属性一转义就对不回原文）。序号只增不复用，多条
// 消息同屏互不串扰；暂存达到 500 段时按 FIFO 淘汰最早条目，避免整表
// 清空导致正在浏览的历史气泡复制按钮一并失效。
const MD_CODE_BLOCKS = new Map();
// 流式渲染期间的代码块临时暂存（每次流式重渲清空重建），避免高频 token 撑爆 MD_CODE_BLOCKS 误清历史气泡。
const MD_STREAM_CODE_BLOCKS = new Map();
let MD_CODE_SEQ = 0;

function mdInline(t) {
  // t 必须已 esc；在此基础上套行内格式（代码/粗体/斜体/链接）
  // P1-3：裸 URL 自动链接的正则若在 Markdown 链接与行内代码转换之后跑，
  // 会把链接文本里的 URL 再包一层 <a>（嵌套链接）、把 <code> 里的 URL 也
  // 链化。先把行内代码与已生成的 <a> 用 NUL 占位符保护起来（NUL 无法由
  // 用户输入打出，不会与正文冲突），跑完裸 URL 正则再还原；<b>/<i> 里
  // 的裸 URL 不保护（仍应链化）。
  const held = [];
  const hold = (html) => {
    held.push(html);
    return "\u0000P1-3-HOLD-" + (held.length - 1) + "\u0000";
  };
  let s = t
    .replace(/`([^`\n]+)`/g, (_, c) => hold("<code>" + c + "</code>"))
    .replace(/\*\*([^*]+)\*\*/g, "<b>$1</b>")
    .replace(/(^|[^*\w])\*([^*\n]+)\*/g, "$1<i>$2</i>")
    .replace(/\[([^\]]+)\]\((https?:[^)\s]+)\)/g, (_, text, url) => hold('<a href="' + url + '" target="_blank" rel="noopener noreferrer">' + text + "</a>"))
    .replace(/(^|[\s（(])((?:https?:\/\/)[^\s<）)]+)/g, '$1<a href="$2" target="_blank" rel="noopener noreferrer">$2</a>');
  // 占位符可能嵌套（行内代码在 Markdown 链接文本里时，代码占位符被包进
  // 链接占位符）：单遍 replace 不重扫替换结果，须循环还原直到无占位符。
  let prev;
  do {
    prev = s;
    s = s.replace(/\u0000P1-3-HOLD-(\d+)\u0000/g, (_, i) => held[+i]);
  } while (s !== prev);
  return s;
}

function md(s, opts = null) {
  const streaming = !!(opts && opts.streaming);
  let streamCodeSeq = 0;
  if (streaming) MD_STREAM_CODE_BLOCKS.clear();
  const lines = String(s ?? "").split("\n");
  let out = "", listOpen = false;
  const closeList = () => { if (listOpen) { out += "</ul>"; listOpen = false; } };
  let i = 0;
  while (i < lines.length) {
    const line = lines[i];
    const fence = line.match(/^```([A-Za-z0-9+#-]*)\s*$/);
    if (fence) {
      closeList();
      const buf = [];
      i++;
      while (i < lines.length && !/^```\s*$/.test(lines[i])) { buf.push(lines[i]); i++; }
      i++; // 吃掉闭合围栏；流式未闭合时 i 已到尾，无妨
      const raw = buf.join("\n");
      let id;
      if (streaming) {
        id = "s-" + (++streamCodeSeq);
        MD_STREAM_CODE_BLOCKS.set(id, raw);
      } else {
        while (MD_CODE_BLOCKS.size >= 500) {
          MD_CODE_BLOCKS.delete(MD_CODE_BLOCKS.keys().next().value);
        }
        id = ++MD_CODE_SEQ;
        MD_CODE_BLOCKS.set(id, raw);
      }
      const lang = fence[1] || I18N.t("common.code");
      // #7 代码高亮（v2.6.2）：已闭合的代码块按围栏语言走查看器同一
      // 套 tokenizer 上色（浅/深同主题）；流式中未闭合的块先素色，
      // 收尾闭合后在下一片重渲染时自然补上高亮，不拖卡流式。
      const closedBlock = i <= lines.length && buf.length >= 0 && (i - 1 < lines.length) && /^```\s*$/.test(lines[i - 1] || "");
      let codeHtml = esc(raw);
      const fl = closedBlock && typeof langOfFence === "function" ? langOfFence(fence[1]) : null;
      if (fl && fl !== "text") {
        let st = { block: false, tpl: false };
        codeHtml = buf.map((ln) => {
          const r = tvTokenizeLine(ln, fl, st);
          st = r.st;
          return r.html;
        }).join("\n");
      }
      out += `<div class="md-code"><div class="md-code-head"><span>${esc(lang)}</span><button type="button" class="md-copy" data-mdcopy="${id}">${I18N.t("common.copy")}</button></div><pre><code>${codeHtml}</code></pre></div>`;
      continue;
    }
    const h = line.match(/^(#{1,6})\s+(.*)$/);
    if (h) {
      closeList();
      out += `<div class="md-h md-h${h[1].length}">${mdInline(esc(h[2]))}</div>`;
      i++;
      continue;
    }
    if (/^\s*(-{3,}|\*{3,}|_{3,})\s*$/.test(line)) {
      closeList();
      out += '<hr class="md-hr">';
      i++;
      continue;
    }
    const li = line.match(/^\s*(?:[-*+]|\d+[.、)])\s+(.*)$/);
    if (li) {
      if (!listOpen) { out += "<ul class=\"md-ul\">"; listOpen = true; }
      out += `<li>${mdInline(esc(li[1]))}</li>`;
      i++;
      continue;
    }
    closeList();
    if (/^\s*>\s?/.test(line)) {
      out += `<div class="md-q">${mdInline(esc(line.replace(/^\s*>\s?/, "")))}</div>`;
    } else if (line.trim() !== "") {
      out += `<div class="md-p">${mdInline(esc(line))}</div>`;
    }
    i++;
  }
  closeList();
  return out;
}

// 代码块「复制」按钮：事件委托一处接管（气泡是动态渲染的）
document.addEventListener("click", (e) => {
  const btn = e.target.closest ? e.target.closest("[data-mdcopy]") : null;
  if (!btn) return;
  const k = String(btn.dataset.mdcopy || "");
  const raw = k.startsWith("s-") ? MD_STREAM_CODE_BLOCKS.get(k) : MD_CODE_BLOCKS.get(Number(k));
  if (raw === undefined) { showToast(I18N.t("ai.thisCodeSnippetHasExpiredPleaseGenerateItAgain")); return; }
  copyText(raw);
});

// 日期/时间/大小一律走 I18N 的 Intl 封装（QA 323），跟随当前语言。
function fmtTime(ts) {
  return I18N.fmtTime(new Date(ts));
}
function fmtDay(ts) {
  const d = new Date(ts);
  const today = new Date();
  const sameDay = d.toDateString() === today.toDateString();
  return sameDay ? I18N.t("common.today") : I18N.fmtDate(d, { month: "long", day: "numeric" });
}
function fmtSize(n) {
  return I18N.fmtSize(n);
}
// 消息状态文案（QA 323：标签映射改函数，每次调用现取翻译，切换语言即生效）。
function statusText(status) {
  return { sending: I18N.t("file.sending"), sent: I18N.t("file.sent"), delivered: I18N.t("common.delivered"), received: "", failed: I18N.t("file.failedToSend"), cancelled: I18N.t("common.cancelled") }[status] || "";
}

function iconUse(name, cls = "ico ico-16") {
  return `<svg class="${cls}"><use href="#${name}"/></svg>`;
}

/* ---------- 标志双环数据流特效：左环=本机，右环=链接的机器 ----------
   本机发出数据 → 左环脉冲；对方数据进来 → 右环脉冲；文件传输进行中 → 对应环持续脉冲直到结束。 */
const ringState = { me: { count: 0, until: 0, timer: null }, peer: { count: 0, until: 0, timer: null } };
function ringApply() {
  const logo = $("nav-logo");
  if (!logo) return;
  for (const side of ["me", "peer"]) {
    const on = ringState[side].count > 0 || Date.now() < ringState[side].until;
    logo.classList.toggle(side === "me" ? "flow-me" : "flow-peer", on);
  }
}
function ringPulse(side) {
  const s = ringState[side];
  if (!s) return;
  s.until = Date.now() + 1500;
  ringApply();
  clearTimeout(s.timer);
  s.timer = setTimeout(ringApply, 1550);
}
function ringSet(side, on) {
  const s = ringState[side];
  if (!s) return;
  s.count = Math.max(0, s.count + (on ? 1 : -1));
  ringApply();
}
function ringClearAll() {
  ringState.me.count = 0;
  ringState.peer.count = 0;
  ringApply();
}

/* ---------- 输入框自适应高度：随内容向上长高，到上限（168px，约 7 行）后框内滚动，滚动条已美化 ---------- */
const COMPOSER_MAX_H = 168;
const COMPOSER_MIN_H = 35; // 一行：行高 21 + 上下内边距 14
function autoGrow(el) {
  if (!el) return;
  // 元素所在视图隐藏时没有布局，scrollHeight 为 0，量出来会把输入框压成一条缝；
  // 隐藏时跳过，等视图切回来再量（switchView 末尾会补调）。
  if (el.offsetParent === null) return;
  // #8 万行粘贴防冻：超长内容必然是多行，直接钉上限高度，跳过对
  // 整段文本的 scrollHeight 测量（那会触发整篇布局、冻住界面）。
  if (el.value.length > 3000) {
    el.style.height = COMPOSER_MAX_H + "px";
  } else {
    el.style.height = "auto";
    el.style.height = Math.min(Math.max(el.scrollHeight, COMPOSER_MIN_H), COMPOSER_MAX_H) + "px";
  }
  // #4 思考胶囊对齐：AI 输入行单行时居中、多行时与发送键同排（CSS
  // 按 .grown 切换对齐方式，与聊天输入框的底排逻辑一致）。
  if (el.id === "ai-input") {
    const row = el.closest(".composer-row");
    if (row) row.classList.toggle("grown", el.scrollHeight > COMPOSER_MIN_H + 4 || el.value.length > 3000);
  }
  // #21：输入框长高/缩回时，可见中的 toast 锚定其当前上沿实时跟随
  if (typeof toastVisible === "function" && toastVisible()) positionToast();
}
function wireAutoGrow(id) {
  const el = $(id);
  if (!el) return;
  el.addEventListener("input", () => autoGrow(el));
  autoGrow(el);
}
/** Windows 点击任务栏最小化时 innerWidth/innerHeight 会瞬变 0（恢复时再变回原尺寸）：
 *  最小化/隐藏态一律跳过 resize 重排，消除任务栏点击消失与出现时的 0×0 挤压抖动。 */
function isWindowMinimizedOrHidden() {
  return document.hidden || window.innerWidth < 80 || window.innerHeight < 80;
}
/** v1.4.4：将防标题栏按钮 :hover 残留的 no-hover 类限定在 #titlebar 上（而非根 <html>），
 *  并用布尔标记短路高频 pointermove，彻底避免最小化/恢复时触发整棵消息 DOM 全树样式重算。 */
let _tbNoHoverActive = false;
function setTitlebarNoHover(on) {
  const next = !!on;
  if (_tbNoHoverActive === next) return;
  _tbNoHoverActive = next;
  const target = $("titlebar") || document.documentElement;
  if (target && target.classList) {
    if (next) target.classList.add("no-hover");
    else target.classList.remove("no-hover");
  }
  if (!next && document.documentElement.classList.contains("no-hover")) {
    document.documentElement.classList.remove("no-hover");
  }
}
wireAutoGrow("input");
wireAutoGrow("ai-input");
let _lastResizeW = window.innerWidth;
let _lastResizeH = window.innerHeight;
window.addEventListener("resize", () => {
  if (!window.__VIEWER_REQ__ && !isWindowMinimizedOrHidden()) {
    const w = window.innerWidth;
    const h = window.innerHeight;
    if (w !== _lastResizeW || h !== _lastResizeH) {
      _lastResizeW = w;
      _lastResizeH = h;
      autoGrow($("input"));
      autoGrow($("ai-input"));
      syncBottomBtn();
      if (typeof syncAiBottomBtn === "function") syncAiBottomBtn();
    }
  }
});
/** 构建一条消息的 DOM（无头像，靠左右对齐与底色区分双方）。opts.ai 表示 AI 会话样式。 */
// ---------- #2 传输记账与气泡绘制（v2.6.6） ----------
/** 进度事件记账：先落账，再由调用方决定画到哪个气泡（账是唯一
 * 权威，气泡在不在场不影响记录完整性）。 */
function noteTransferProgress(transfer_id, msg_id, received, total) {
  let rec = state.transfers[transfer_id];
  if (!rec) rec = state.transfers[transfer_id] = { msgId: null, received: 0, total: 0, state: null };
  if (msg_id) { rec.msgId = msg_id; state.transferMap[msg_id] = transfer_id; }
  rec.received = received;
  rec.total = total;
  return rec;
}
/** 状态事件记账（终态以最后到达的为准）。 */
function noteTransferState(transfer_id, tstate, msgId) {
  // v1.0.7：后端给「从未真正启动的传输」补终态时 transfer_id 可能
  // 为空（组级联/断开结算的未到达成员）——按 msgId 单独记账，
  // 绝不把空 ID 写进 transferMap 污染按 ID 的反查。
  const key = transfer_id || (msgId ? "mid:" + msgId : "");
  let rec = state.transfers[key];
  if (!rec) rec = state.transfers[key] = { msgId: null, received: 0, total: 0, state: null };
  // 后端状态事件自带 msg_id（评审补强）：直接绑账，不再依赖
  // progress 事件先行到达——无进度先行的取消/失败也能落定气泡
  if (msgId && !rec.msgId) { rec.msgId = msgId; if (transfer_id) state.transferMap[msgId] = transfer_id; }
  if (!rec.msgId) {
    const mid = Object.keys(state.transferMap).find((k) => state.transferMap[k] === transfer_id);
    if (mid) rec.msgId = mid;
  }
  rec.state = tstate;
  return rec;
}
function transferRecordOf(msgId) {
  const tid = state.transferMap[msgId];
  return tid ? state.transfers[tid] : null;
}
function bubbleOfMsg(mid) {
  if (!mid) return null;
  const row = document.querySelector(`[data-mid="${mid}"]`);
  return row ? row.querySelector(".bubble") : null;
}
const TRANSFER_TERMINAL = ["done", "cancelled", "peer_cancelled", "verify_failed", "failed", "save_failed"];

// ---------- #8 传输圆环（v1.0.4，用户定版） ----------
// 进度从气泡内搬到气泡外侧的 32px 圆环：气泡本体尺寸全程不变。
// 环的模式（dataset.mode）：progress 传输中（绿弧+环心百分比，点环
// 取消）/ queue 排队等待（灰弧慢转）/ verify 校验中（绿弧快转）/
// failed 失败（红环+!，点环重试）/ done 完成动效中（对号描画→淡出）。
const TX_CIRC = 84.82; // 环周长：2π×13.5
/* 完成流转路径（用户定版「吸管液体」）：圆环在左上方（约十点半）开
 * 管口，连接段落在对号第一笔的延长线上（45°、与第一笔同线）直达
 * 左尖，再顺对号走到右尖。路径顺序 = 液体流向：自管口顺时针绕环
 * 一周回管口 → 连接段 → 对号。管口坐标 (3.84,10.14) 是第一笔延长
 * 线与环的交点（解圆方程得），连接段与第一笔同线、入口零拐弯。 */
const TX_FLOW_D = "M3.84 10.14 A13.5 13.5 0 0 1 29.5 16 A13.5 13.5 0 1 1 3.84 10.14 L10.5 16.8 L14.2 20.5 L21.8 12.2";
const TX_CHECK_D = "M10.5 16.8 L14.2 20.5 L21.8 12.2";
let TX_FLOW_LEN = 0, TX_CHECK_LEN = 0;
/** 流转路径总长与对号段长（实测优先；几何 API 不可用时用计算值兜底：
 * 环 84.82 + 连接段 9.42 + 对号 16.49 ≈ 110.73，对号段 16.49）。 */
function txFlowLens(flowEl) {
  if (!TX_FLOW_LEN) {
    try {
      const probe = document.createElementNS("http://www.w3.org/2000/svg", "path");
      probe.setAttribute("d", TX_CHECK_D);
      TX_FLOW_LEN = flowEl.getTotalLength();
      TX_CHECK_LEN = probe.getTotalLength();
      if (!TX_FLOW_LEN || !TX_CHECK_LEN) throw new Error("len0");
    } catch {
      TX_FLOW_LEN = 110.73; TX_CHECK_LEN = 16.49;
    }
  }
  return [TX_FLOW_LEN, TX_CHECK_LEN];
}
/** 停掉完成流转动画并把环元素复位（新状态绘制/收起前调用）。 */
function stopTxFlow(b) {
  if (b._flowRAF) { cancelAnimationFrame(b._flowRAF); b._flowRAF = 0; }
  const ring = b._txRing;
  if (!ring) return;
  const f = ring.querySelector(".tx-flow"), g = ring.querySelector(".tx-grayflow");
  if (f) { f.style.display = "none"; f.style.opacity = ""; }
  if (g) g.style.display = "none";
  const track = ring.querySelector(".tx-track");
  if (track) track.style.display = "";
  const arc = ring.querySelector(".tx-arc");
  if (arc) arc.style.display = "";
}
let txRingSeq = 0; // 等待环相位错开用（相邻环错半圈，不齐步走）
function makeTxRing() {
  const el = document.createElement("div");
  el.className = "tx-ring hidden";
  el.dataset.mode = "";
  el.innerHTML = `<svg class="tx-svg" width="32" height="32" viewBox="0 0 32 32">
    <circle class="tx-track" cx="16" cy="16" r="13.5" fill="none" stroke-width="3"/>
    <g transform="rotate(-90 16 16)"><g class="tx-spin"><circle class="tx-arc" cx="16" cy="16" r="13.5" fill="none" stroke-width="3" stroke-dasharray="${TX_CIRC}" stroke-dashoffset="${TX_CIRC}"/></g></g>
    <path class="tx-grayflow" d="${TX_FLOW_D}"/>
    <path class="tx-flow" d="${TX_FLOW_D}"/>
  </svg><span class="tx-num"></span><span class="tx-sym"></span>`;
  // 等待/校验的旋转相位按创建序错开（等待周期 2.4s，错半圈 = -1.2s）
  el.querySelector(".tx-spin").style.animationDelay = `${-(txRingSeq++ % 2) * 1.2}s`;
  // QA 368：流转路径初始隐藏改走 CSSOM——内联 style="display:none" 会被 P0-2 的 CSP
  //（style-src 含 <style> 哈希后 'unsafe-inline' 失效）拦截，路径默认可见；
  // 显隐仍由 CSSOM（stopTxFlow/completeTxRing 的 style.display）控制，不受 CSP 影响。
  el.querySelector(".tx-grayflow").style.display = "none";
  el.querySelector(".tx-flow").style.display = "none";
  return el;
}
/** 传输状态小字行（气泡之外）：已取消/校验失败的说明与重试入口。 */
function makeTxNote() {
  const el = document.createElement("div");
  el.className = "tx-note hidden";
  el.innerHTML = `<span class="tx-note-text"></span><button class="transfer-retry hidden">${I18N.t("common.retry")}</button>`;
  el._retryBtn = el.querySelector(".transfer-retry");
  return el;
}
/** 这条消息是不是本机发出的（状态文案与重发资格都按侧区分）。 */
function txMine(b) {
  const rowEl = b.closest ? b.closest(".msg-row") : null;
  return !rowEl || rowEl.dataset.sender !== "peer";
}

/** 取消文案（QA 240）：按起因（本机/对端）与本侧（发送/接收）给
 * 精确说法，不许一侧一句含糊的「已取消」包打天下。 */
function cancelNoteText(b, tstate) {
  const mine = txMine(b);
  if (tstate === "peer_cancelled") return mine ? I18N.t("conn.theOtherSideCancelledReceiving") : I18N.t("conn.theOtherSideCancelledSending");
  return mine ? I18N.t("common.cancelled") : I18N.t("file.receivingCancelled");
}

function paintTxNote(b, text, showRetry) {
  const note = b._txNote;
  if (!note) return;
  // QA 239：重试（重发）只对本机发出的消息成立——接收侧的失败/取消
  // 不许亮重试钮（收到一半的文件没法由接收方重发）。
  const canRetry = showRetry && txMine(b);
  if (!text && !canRetry) { note.classList.add("hidden"); return; }
  note.classList.remove("hidden");
  note.querySelector(".tx-note-text").textContent = text || "";
  if (note._retryBtn) note._retryBtn.classList.toggle("hidden", !canRetry);
}
/** 把圆环切到某个模式并按需设百分比（progress 模式传 0..100）。 */
function paintTxRing(b, mode, pct) {
  const ring = b._txRing;
  if (!ring) return;
  if (b._ringHideTimer) { clearTimeout(b._ringHideTimer); b._ringHideTimer = 0; }
  if (b._ringWaitTimer) { clearTimeout(b._ringWaitTimer); b._ringWaitTimer = 0; }
  if (b._flowRAF || ring.dataset.mode === "done") stopTxFlow(b);
  const prevMode = ring.dataset.mode;
  const arc = ring.querySelector(".tx-arc");
  const num = ring.querySelector(".tx-num");
  const sym = ring.querySelector(".tx-sym");
  ring.classList.remove("hidden", "tx-progress", "tx-queue", "tx-verify", "tx-failed", "tx-done");
  ring.classList.add("tx-" + mode);
  ring.dataset.mode = mode;
  if (!b._ringShownAt) b._ringShownAt = Date.now();
  if (mode === "progress") {
    const p = Math.max(0, Math.min(100, pct || 0));
    const off = TX_CIRC * (1 - p / 100);
    // QA 251：排队/校验模式的 dashoffset 是 0（满环相位），切回
    // 进度时若带着 0.18s 过渡从 0 扫到目标值，视觉上就是先满环
    // 再收回——用户实报的「先 100% 再回 0」。模式切换或进度回退
    // （重发/续传重新定位）一律瞬时落位，只有同模式连续前进才
    // 保留平滑过渡。上次落位值记在 JS 侧（b._ringLastOff），
    // 不解析 style 字符串（评审意见：外部改动会让解析值失真）。
    const prevOff = b._ringLastOff;
    const smooth = prevMode === "progress" && typeof prevOff === "number" && off <= prevOff;
    if (!smooth) arc.style.transition = "none";
    arc.style.strokeDasharray = `${TX_CIRC}`;
    arc.style.strokeDashoffset = `${off}`;
    b._ringLastOff = off;
    if (!smooth) { void arc.getBoundingClientRect(); arc.style.transition = ""; }
    num.textContent = `${p}%`;
    sym.textContent = "✕";
    ring.title = I18N.t("file.clickToCancelTheTransfer");
  } else if (mode === "queue") {
    arc.style.strokeDasharray = `${TX_CIRC * 0.25} ${TX_CIRC}`;
    arc.style.strokeDashoffset = "0";
    b._ringLastOff = 0;
    num.textContent = "";
    sym.textContent = "";
    ring.title = I18N.t("file.queuedWaitingToSend");
  } else if (mode === "verify") {
    arc.style.strokeDasharray = `${TX_CIRC * 0.7} ${TX_CIRC}`;
    arc.style.strokeDashoffset = "0";
    b._ringLastOff = 0;
    num.textContent = "";
    sym.textContent = "";
    ring.title = I18N.t("common.verifying");
  } else if (mode === "failed") {
    arc.style.strokeDasharray = `${TX_CIRC}`;
    arc.style.strokeDashoffset = "0";
    b._ringLastOff = 0;
    num.textContent = "";
    sym.textContent = "!";
    ring.title = I18N.t("file.transferFailedClickToRetry");
  }
}
function hideTxRing(b) {
  const ring = b._txRing;
  if (!ring) return;
  if (b._ringHideTimer) { clearTimeout(b._ringHideTimer); b._ringHideTimer = 0; }
  if (b._ringWaitTimer) { clearTimeout(b._ringWaitTimer); b._ringWaitTimer = 0; }
  stopTxFlow(b);
  ring.classList.add("hidden");
  ring.classList.remove("tx-done");
  ring.dataset.mode = "";
  b._ringShownAt = 0;
}
/** 完成动效（用户定版「吸管液体」）：满格瞬间，绿色液体从圆环左上方
 * 管口沿与对号第一笔同线的连接段流入对号（流转 780ms、起步即全速，
 * 液体尾巴扫过哪段、哪段灰环随即消失，环被一段段抽空）；只剩对号
 * 停留 870ms 后渐隐 600ms，全程约 2.3s，纯视觉不阻塞后续传输。
 * 小文件传得太快时先补足最小展示时长（450ms）再播，防一闪而过；
 * 回放（翻历史/重渲染）不播、直接收起。 */
function completeTxRing(b, replay) {
  const ring = b._txRing;
  if (!ring) return;
  if (replay || !b._ringShownAt || ring.classList.contains("hidden")) {
    hideTxRing(b);
    return;
  }
  const start = () => {
    b._ringWaitTimer = 0;
    // 已被 hideTxRing 收尾（取消/重发竞态）就不再强行播动效
    if (!ring.isConnected || !b._ringShownAt) return;
    const arc = ring.querySelector(".tx-arc");
    const track = ring.querySelector(".tx-track");
    const flow = ring.querySelector(".tx-flow");
    const gray = ring.querySelector(".tx-grayflow");
    ring.querySelector(".tx-num").textContent = "100%";
    ring.classList.remove("tx-progress", "tx-queue", "tx-verify", "tx-failed");
    ring.classList.add("tx-done");
    ring.dataset.mode = "done";
    ring.title = "";
    if (!flow || !gray) { // 兜底：流转路径缺失时按时收起，不留残环
      b._ringHideTimer = setTimeout(() => hideTxRing(b), 1450);
      return;
    }
    const [LTOT, LCHK] = txFlowLens(flow);
    const LC = TX_CIRC;
    // 切换到流转路径：液段先铺满整环（与满格弧同像素，无缝衔接），
    // 灰环改由流转路径的窗口呈现，随液尾推进分段消失
    arc.style.display = "none";
    track.style.display = "none";
    flow.style.display = "";
    gray.style.display = "";
    flow.style.opacity = "1";
    const setSlug = (tl, h) => {
      flow.style.strokeDasharray = `${Math.max(h - tl, 0.01)} ${LTOT}`;
      flow.style.strokeDashoffset = `${-tl}`;
      const gl = Math.max(LC - tl, 0);
      gray.style.strokeDasharray = `${gl} ${LTOT}`;
      gray.style.strokeDashoffset = `${-tl}`;
    };
    setSlug(0, LC);
    const FLOW_MS = 780, HOLD_MS = 870, FADE_MS = 600;
    const t0 = performance.now();
    const step = (now) => {
      const t = now - t0;
      if (t < FLOW_MS) {
        const e = 1 - Math.pow(1 - t / FLOW_MS, 3); // easeOut：起步即全速
        setSlug((LTOT - LCHK) * e, LC + (LTOT - LC) * e);
      } else if (t < FLOW_MS + HOLD_MS) {
        setSlug(LTOT - LCHK, LTOT);
      } else if (t < FLOW_MS + HOLD_MS + FADE_MS) {
        setSlug(LTOT - LCHK, LTOT);
        flow.style.opacity = `${1 - (t - FLOW_MS - HOLD_MS) / FADE_MS}`;
      } else {
        b._flowRAF = 0;
        hideTxRing(b);
        return;
      }
      b._flowRAF = requestAnimationFrame(step);
    };
    // 兜底：窗口隐藏等场景 rAF 被节流时，到点由定时器收尾
    b._ringHideTimer = setTimeout(() => hideTxRing(b), FLOW_MS + HOLD_MS + FADE_MS + 400);
    b._flowRAF = requestAnimationFrame(step);
  };
  const wait = Math.max(0, 450 - (Date.now() - b._ringShownAt));
  if (wait) b._ringWaitTimer = setTimeout(start, wait);
  else start();
}

/** 把一条传输记录的进度画到气泡上（事件实时绘制与气泡迟建回放共用）。 */
function paintTransferProgress(b, rec) {
  const { received, total } = rec;
  // #8 + QA 237：文件与单张图片进度统一走气泡外圆环（旧气泡内进度
  // 条/百分比行/取消按钮、图片贴底细条+胶囊已全撤——单张图片不再
  // 有下方长条，与文件完全同一套呈现，用户定版）
  paintTxRing(b, "progress", total ? Math.floor((received / total) * 100) : 0);
  if (received < total && !b.dataset.flowing) {
    const side = b.closest(".msg-row")?.dataset.sender === "me" ? "me" : "peer";
    b.dataset.flowing = side;
    ringSet(side, true);
  }
}

/** 把一条传输记录的状态画到气泡上（事件实时绘制与迟建回放共用；
 * 对已终态的传输再调用一次即「就地落定」，取消按钮处理用）。 */
function paintTransferState(b, rec, replay) {
  const tstate = rec.state;
  const mid = rec.msgId;
  if (!tstate) return;
  // 重试按钮在气泡外小字行里，由 paintTxNote(text, true) 亮出
  if (b.dataset.flowing) { ringSet(b.dataset.flowing, false); delete b.dataset.flowing; }
  // #1/#18 图片气泡的状态机：细条与胶囊承载全部状态，失败换失败卡
  if (b.classList.contains("img-bubble") && b._imgWrap) {
    // QA 237：单张图片状态呈现与文件气泡统一（圆环+小字行），贴底
    // 细条与胶囊已废除；本分支只管照片与失败卡的显隐。
    const wrap = b._imgWrap;
    const fail = wrap.querySelector(".img-fail");
    const photo = wrap.querySelector(".img-photo");
    if (tstate === "queued") {
      paintTxRing(b, "queue");
      paintTxNote(b, "", false);
    } else if (tstate === "verifying") {
      paintTxRing(b, "verify");
      paintTxNote(b, "", false);
    } else if (tstate === "done") {
      if (mid) attachImagePhoto(b, mid);
      if (fail) fail.classList.add("hidden");
      if (photo) photo.classList.remove("hidden");
      completeTxRing(b, replay);
      paintTxNote(b, "", false);
    } else if (tstate === "verify_failed" || tstate === "failed" || tstate === "save_failed") {
      // QA 240：失败文案按侧给——保存失败发生在接收端，发送侧要
      // 写明是对方没存下；通用失败发送侧是传输失败、接收侧是
      // 接收失败。失败卡与小字行同文。
      const mine = txMine(b);
      const ftext = tstate === "verify_failed" ? I18N.t("file.verificationFailedTheFileIsIncomplete")
        : tstate === "save_failed" ? (mine ? I18N.t("conn.theOtherSideFailedToSaveTheFile") : I18N.t("file.failedToSaveTheFile"))
        : (mine ? I18N.t("file.transferFailed") : I18N.t("file.failedToReceive"));
      if (photo) photo.classList.add("hidden");
      if (fail) {
        fail.classList.remove("hidden");
        const ft = fail.querySelector(".img-fail-text");
        if (ft) ft.textContent = ftext;
      }
      paintTxRing(b, "failed");
      paintTxNote(b, ftext, true);
    } else if (tstate === "cancelled" || tstate === "peer_cancelled") {
      hideTxRing(b);
      paintTxNote(b, cancelNoteText(b, tstate), true);
    }
    return;
  }
  // #8：文件气泡状态改走圆环 + 气泡外小字行（旧气泡内进度行/按钮全撤）
  if (tstate === "queued") {
    paintTxRing(b, "queue");
    paintTxNote(b, "", false);
  } else if (tstate === "done") {
    // 接收到的单张图片：完成时补挂照片（QA 237 后圆环不退场，
    // 完成动效照常在环上播）；其余文件走完成对号动效
    const fname = b.querySelector(".file-name");
    if (mid && fname && isImageExt(fileExt(fname.textContent || ""))) attachImagePreview(b, mid);
    completeTxRing(b, replay);
    paintTxNote(b, "", false);
  } else if (tstate === "verifying") {
    paintTxRing(b, "verify");
  } else if (tstate === "cancelled" || tstate === "peer_cancelled") {
    hideTxRing(b);
    paintTxNote(b, cancelNoteText(b, tstate), true);
  } else if (tstate === "verify_failed") {
    paintTxRing(b, "failed");
    paintTxNote(b, I18N.t("file.verificationFailedTheFileIsIncomplete"), true);
  } else if (tstate === "failed") {
    // 通用传输失败（断开结算等）：与校验失败分开措辞，不冒充
    // 校验问题；按侧给说法（QA 240）——发送侧传输失败、接收
    // 侧接收失败
    paintTxRing(b, "failed");
    paintTxNote(b, txMine(b) ? I18N.t("file.transferFailed") : I18N.t("file.failedToReceive"), true);
  } else if (tstate === "save_failed") {
    // 字节完整、落盘没存下去（跨盘/被杀软拦等）：保存发生在
    // 接收端，发送侧写明是对方没存下（QA 240）
    paintTxRing(b, "failed");
    paintTxNote(b, txMine(b) ? I18N.t("conn.theOtherSideFailedToSaveTheFile") : I18N.t("file.failedToSaveTheFile"), true);
  }
}

function buildMessageEl(m, opts = {}) {
  const row = document.createElement("div");
  row.className = "msg-row" + (m.sender === "me" ? " me" : "");
  row.dataset.mid = m.id;
  row.dataset.sender = m.sender;
  row.dataset.kind = m.kind;
  const wrap = document.createElement("div");
  wrap.className = "msg";
  const bubble = document.createElement("div");
  bubble.className = "bubble" + (m.kind === "file" ? " file-card" : "") + (m.kind === "imagegroup" ? " group-card" : "");
  // #8：文件/图组气泡预备外挂圆环与状态小字行（组气泡构建函数与各
  // 绘制函数都经 bubble._txRing/_txNote 找它们，须先于 kind 分支备好）
  if (m.kind === "file" || m.kind === "imagegroup") {
    bubble._txRing = makeTxRing();
    bubble._txNote = makeTxNote();
  }
  if (m.reply_to && m.kind === "text" && !opts.ai) {
    const q = document.createElement("div");
    q.className = "quote-block";
    q.textContent = I18N.t("viewer.loadingQuotedMessage");
    q.addEventListener("click", () => jumpToQuoted(m));
    bubble.appendChild(q);
    fillQuote(q, m);
  }
  if (m.kind === "imagegroup") {
    row.classList.add("img-row");
    buildGroupBubble(bubble, m, row);
  } else if (m.kind === "file") {
    const ft = fileTypeIcon(m.body);
    const icoHtml = ft
      ? `<span class="file-ico icon-tile fi-${ft.cls}"><span class="fi-label">${ft.label}</span></span>`
      : `<span class="file-ico icon-tile">${iconUse("i-file", "ico ico-20")}</span>`;
    bubble.innerHTML = `<div class="file-card-inner">${icoHtml}<span class="file-main"><span class="file-name" title="${esc(m.body)}">${fileNameHtml(m.body)}</span><span class="file-meta">${I18N.t("file.file")}</span></span></div>`;
    // ㉑ 单张图片在气泡里直接出预览（详见 attachImagePreview）
    if (isImageExt(fileExt(m.body))) attachImagePhoto(bubble, m.id);
    bubble.addEventListener("click", (e) => {
      if (e.target.closest("button")) return;
      openFileSmart(m, e.clientX, e.clientY);
    });
    // #8 重发（失败环点击与小字行重试按钮共用一条路径）
    const doResend = async () => {
      if (!isViewingConnectedPeer() || (m.conversation_id && m.conversation_id !== state.connectedConvId)) {
        showToast(I18N.t("conn.cannotResendForInactivePeer"));
        return;
      }
      try {
        await invoke("resend_message", { messageId: m.id });
        row.remove();
        state.renderedChat.delete(m.id);
      } catch (err) { showToast(I18N.t("file.failedToResend") + err); }
    };
    if (bubble._txNote) bubble._txNote._retryBtn.addEventListener("click", doResend);
    // #8 圆环点击：传输/排队/校验中 = 取消传输；失败 = 重发
    // v1.0.7：失败态重发先确认——同一个环、同一个手势，传输中是
    // 「取消」、失败后是「重发」，用户为停传输点下去却把整条又发
    // 一遍的陷阱必须拆掉（真机实锤）。小字行的「重试」是带字的
    // 明确按钮，不经确认。
    if (bubble._txRing) bubble._txRing.addEventListener("click", async () => {
      const mode = bubble._txRing.dataset.mode;
      if (mode === "failed") {
        // QA 240：接收侧点失败环不许装死（会以为按钮坏了）——给
        // 明确提示；重发只有发送方能做（QA 239）
        if (m.sender !== "me") { showToast(I18N.t("conn.thisFileWasSentByTheOtherSideAndCannotBeResentAskThemToSendIt")); return; }
        if (!isViewingConnectedPeer() || (m.conversation_id && m.conversation_id !== state.connectedConvId)) {
          showToast(I18N.t("conn.cannotResendForInactivePeer"));
          return;
        }
        if (await showConfirm(I18N.t("file.resendThisFile"), I18N.t("file.resend"))) await doResend();
        return;
      }
      if (mode !== "progress" && mode !== "queue" && mode !== "verify") return;
      // #2：对已终态的传输点取消 = 就地落定气泡（旧版把取消发给
      // 早已结束的传输、界面纹丝不动，用户以为取消失效）
      const rec = transferRecordOf(m.id);
      if (rec && TRANSFER_TERMINAL.includes(rec.state)) { paintTransferState(bubble, rec); return; }
      const tid = state.transferMap[m.id];
      if (tid) await invoke("cancel_transfer", { transferId: tid, msgId: m.id });
    });
    // #2 回放：气泡迟建（分页补页/整页重渲染）时按权威账补画
    // 进度与终态——事件比气泡先到也不丢、全部落定
    // ⑥ v1.0.2：已终态（TRANSFER_TERMINAL）回放不再画进度、直接落定——
    // 旧版无条件先画进度再由终态 400ms 后隐藏，连接成功整页重渲染时
    // 本次运行所有已完成气泡齐闪一下进度条。进行中/校验中照旧画进度。
    const trec = transferRecordOf(m.id);
    if (trec) {
      if (trec.total && !TRANSFER_TERMINAL.includes(trec.state)) paintTransferProgress(bubble, trec);
      if (trec.state) paintTransferState(bubble, trec, true);
    }
  } else if (m.sender === "ai") {
    bubble.innerHTML = md(m.body);
  } else if (m.body.length > 20000) {
    // #2 渲染保险（v2.6.5）：巨型正文（旧版本/对方发来的）整篇进 DOM
    // 布局同样冻死——显示截断到 2 万字并注明，全文不在气泡里展开。
    const textDiv = document.createElement("div");
    textDiv.className = "msg-text collapsed";
    textDiv.textContent = m.body.slice(0, 20000);
    const note = document.createElement("div");
    note.className = "muted small";
    note.textContent = I18N.t("file.fullTextCharactersTruncatedForDisplaySendTheFullContentAsAFile", { v: m.body.length.toLocaleString() });
    bubble.appendChild(textDiv);
    bubble.appendChild(note);
  } else if (m.body.length > 500 || m.body.split("\n").length > 10) {
    // 长文本默认折叠，避免单个气泡刷屏，需要时点开全文
    const textDiv = document.createElement("div");
    textDiv.className = "msg-text collapsed";
    textDiv.textContent = m.body;
    const tg = document.createElement("button");
    tg.className = "bubble-toggle";
    tg.textContent = I18N.t("chat.showFullText");
    tg.addEventListener("click", () => {
      const collapsed = textDiv.classList.toggle("collapsed");
      tg.textContent = collapsed ? I18N.t("chat.showFullText") : I18N.t("chat.collapse");
    });
    bubble.appendChild(textDiv);
    bubble.appendChild(tg);
  } else {
    const tspan = document.createElement("span");
    tspan.textContent = m.body;
    bubble.appendChild(tspan);
  }
  const meta = document.createElement("div");
  meta.className = "msg-meta";
  const tagsSpan = document.createElement("span");
  tagsSpan.className = "msg-tags";
  meta.appendChild(tagsSpan);
  const status = document.createElement("span");
  status.className = "msg-status";
  applyStatus(status, m.id, m.status, m.sender === "me");
  const time = document.createElement("span");
  time.textContent = fmtTime(m.created_at);
  const actions = document.createElement("span");
  actions.className = "msg-actions";
  const btns = [[I18N.t("tag.tag"), (e) => openCatPop(m.id, e.currentTarget)], [I18N.t("tag.favorite"), () => toggleMark(m.id, "favorite")], [I18N.t("tag.pin"), () => toggleMark(m.id, "pin")]];
  // 图片组的正文是清单 JSON，引用/问AI 对它无意义，不给这两个入口
  if (!opts.ai && m.kind !== "imagegroup") btns.push([I18N.t("chat.quote"), () => setReply(m)], [I18N.t("ai.askAi"), () => askAiAbout(m)]);
  if (opts.ai && m.sender === "ai") btns.push([I18N.t("common.copy"), () => copyText(m.body)], [I18N.t("ai.regenerate"), () => regenerateAi()]);
  // 聊天里的 @AI 回答同样给复制/重新生成（v2.6.1 ⑭：此前只有 AI 页有，
  // 聊天侧点了没反应/没入口）；重新生成走 chat_regenerate_ai 按原问题重答
  if (!opts.ai && m.sender === "ai") btns.push([I18N.t("common.copy"), () => copyText(m.body)], [I18N.t("ai.regenerate"), () => chatRegenerateAi(m)]);
  // #10 AI 回复收起（v2.6.2）：长回复看过一遍可折成收缩条，状态按
  // 消息 id 持久化（localStorage，重启不丢），两处（AI 页/聊天）同效。
  if (m.sender === "ai") btns.push([aiCollapsed(m.id) ? I18N.t("chat.expand") : I18N.t("chat.collapse"), (e) => toggleAiCollapse(m, bubble, e.currentTarget)]);
  for (const [label, fn] of btns) {
    const b = document.createElement("button");
    b.textContent = label;
    if (label === I18N.t("tag.favorite")) { b.classList.add("fav-btn"); paintFavBtn(b, state.favIds.has(m.id)); }
    if (label === I18N.t("tag.pin")) { b.classList.add("pin-btn"); paintPinBtn(b, state.pinIds.has(m.id)); }
    if (m.sender === "ai" && (label === I18N.t("chat.expand") || label === I18N.t("chat.collapse"))) b.classList.add("ai-collapse-btn");
    b.addEventListener("click", fn);
    actions.appendChild(b);
  }
  if (m.sender === "ai" && aiCollapsed(m.id)) applyAiCollapse(bubble, m);
  meta.appendChild(status); meta.appendChild(time); meta.appendChild(actions);
  // 聊天里的 AI 回答（@AI 提问产生）加一个「AI 回答」标记，与对方消息区分
  if (!opts.ai && m.sender === "ai") {
    const badge = document.createElement("div");
    badge.className = "ai-badge";
    badge.textContent = I18N.t("ai.aiAnswer");
    wrap.appendChild(badge);
  }
  // #8：文件/图组气泡与圆环并排成一行（环与气泡本体垂直居中、不含
  // 下方 meta 行——用户点验口径），状态小字行挂在行下方、气泡之外
  if (bubble._txRing) {
    const line = document.createElement("div");
    line.className = "bubble-line";
    line.appendChild(bubble);
    line.appendChild(bubble._txRing);
    wrap.appendChild(line);
    wrap.appendChild(bubble._txNote);
  } else {
    wrap.appendChild(bubble);
  }
  wrap.appendChild(meta);
  row.appendChild(wrap);
  row.addEventListener("contextmenu", (e) => { e.preventDefault(); openMsgMenu(m, e.clientX, e.clientY, !!opts.ai); });
  // v1.4.1：后端 SQL 查询已 LEFT JOIN message_category 带回 category_color/category_note，
  // 建行时直接同步画片，消灭打开会话与翻页时的 100 次 N+1 IPC 洪峰与小片迟到抖动。
  if (m.category_color !== undefined && m.category_color !== null) {
    paintMessageCategoryChip(m.id, tagsSpan, m.category_color, m.category_note ?? null);
  }
  return row;
}

// ---------- #10 AI 回复收起 ----------
function aiCollapsedSet() {
  try { return new Set(JSON.parse(localStorage.getItem("bl-collapsed-msgs") || "[]")); }
  catch (_) { return new Set(); }
}
function aiCollapsed(mid) { return aiCollapsedSet().has(mid); }
function applyAiCollapse(bubble, m) {
  const first = (m.body || "").split("\n").map((l) => l.replace(/[#>*`\-]/g, "").trim()).find((l) => l) || I18N.t("ai.aiReply");
  bubble.innerHTML = "";
  const bar = document.createElement("div");
  bar.className = "ai-collapsed-bar";
  bar.innerHTML = `<span class="ai-collapsed-text">${esc(first.slice(0, 48))}</span><span class="ai-collapsed-hint">${I18N.t("chat.collapsedClickToExpand")}</span>`;
  bar.addEventListener("click", () => toggleAiCollapse(m, bubble, null));
  bubble.appendChild(bar);
}
function toggleAiCollapse(m, bubble, _btn) {
  const set = aiCollapsedSet();
  if (set.has(m.id)) set.delete(m.id); else set.add(m.id);
  localStorage.setItem("bl-collapsed-msgs", JSON.stringify([...set].slice(-500)));
  const collapsed = set.has(m.id);
  if (collapsed) {
    applyAiCollapse(bubble, m);
  } else {
    bubble.innerHTML = md(m.body);
  }
  // #9 单一状态源（v2.6.5）：状态只认持久化集合，切换后把这条消息的
  // 全部收起/展开控件统一回写——旧版只改被点的那个按钮，从收缩条
  // 展开后动作列按钮还停在「展开」（真机实锤）。展开态只许出现
  // 「收起」、收起态只许出现「展开」，两处入口永远一致。
  const row = bubble.closest(".msg-row");
  if (row) {
    row.querySelectorAll(".ai-collapse-btn").forEach((b) => {
      b.textContent = collapsed ? I18N.t("chat.expand") : I18N.t("chat.collapse");
    });
  }
}

/** 消息状态展示：失败时标红可点重试（文本原地重发；文件重发会生成新气泡并移除旧的）。 */
function applyStatus(el, mid, status, mine) {
  // QA 239：「发送失败」标与点标重发只给本机发出的消息——接收侧
  // 消息的失败/取消由传输小字行说明，状态位保持空白（与 received 同）
  const asFail = status === "failed" && mine !== false;
  // 「已取消」只在发送侧的状态位显示（QA 242）：接收侧保持空白
  // ——取消的具体说法在传输小字行（对方已取消发送/已取消接收）
  // QA 310：sent/delivered 同样是发送侧确认——接收侧消息入库时即
  // 存为 delivered，前端原样渲染会让接收方看到「已送达/已发送」，
  // 语义错误；接收侧与 failed/cancelled 同按 received（空白）处理
  const receiverBlank = mine === false && ["failed", "cancelled", "sent", "delivered"].includes(status);
  el.textContent = asFail ? statusText("failed") : (receiverBlank ? "" : statusText(status));
  el.classList.toggle("failed", asFail);
  el.title = asFail ? I18N.t("file.failedToSendClickToRetry") : "";
  el.onclick = asFail ? async () => {
    if (!isViewingConnectedPeer()) {
      showToast(I18N.t("conn.cannotResendForInactivePeer"));
      return;
    }
    try {
      const rowEl = document.querySelector(`[data-mid="${mid}"]`);
      await invoke("resend_message", { messageId: mid });
      if (rowEl && rowEl.dataset.kind === "file") {
        rowEl.remove();
        state.renderedChat.delete(mid);
      }
    } catch (err) { showToast(I18N.t("common.retryFailed") + err); }
  } : null;
}

// ---------- 引用 ----------
const quoteCache = new Map();

/** #11 统一消息摘要（v2.6.5）：凡是把一条消息压成一行展示的地方都
 * 走这里——按消息类型生成人话摘要，内部载荷（图片组正文是 JSON
 * 清单）一律不许原样上屏（v2.6.4 在置顶条/收藏/彩签弹层三处实锤）。
 * max 是文本节选的字数上限。 */
function msgSummary(m, max = 60) {
  if (!m) return "";
  if (m.kind === "imagegroup") {
    // 清单体是对象 {v, items:[…]}（不是数组）：取 items 长度
    let n = 0;
    try {
      const g = JSON.parse(m.body);
      const arr = Array.isArray(g) ? g : (g && g.items);
      n = arr ? arr.length : 0;
    } catch (_) { n = 0; }
    return n > 0 ? I18N.t("file.imageGroupImages2", { n: n }) : I18N.t("file.imageGroup");
  }
  if (m.kind === "file") {
    return isImageExt(fileExt(m.body || "")) ? I18N.t("file.image2", { body: m.body }) : I18N.t("file.file2", { body: m.body });
  }
  const t = (m.body || "").replace(/\s+/g, " ").trim();
  return t.length > max ? t.slice(0, max) + "…" : t;
}

async function fillQuote(el, m) {
  try {
    let orig = quoteCache.get(m.reply_to);
    if (!orig) {
      orig = await invoke("get_message", { messageId: m.reply_to });
      if (orig) quoteCache.set(m.reply_to, orig);
    }
    if (!orig) { el.textContent = I18N.t("chat.theOriginalMessageWasDeleted"); return; }
    const who = orig.sender === "me" ? I18N.t("common.me") : orig.sender === "ai" ? "AI" : I18N.t("conn.peer");
    el.textContent = `${who}：${msgSummary(orig, 80)}`;
  } catch (_) { el.textContent = I18N.t("chat.quotedMessage"); }
}

/** 「回到底部」与「回到回复」互斥（v2.5.1）：待返回状态（quoteFrom）存在时
 * 回到回复优先，回到底部不显示（两钮同角上下叠，用户实测撞车）；待返回
 * 清除后回到底部按原规矩（离底 >400px）恢复。两钮各自原行为不动。 */
function syncBottomBtn() {
  const c = $("messages");
  // QA 362 / v1.4.5：最小化塌陷期（0×0 / 1×1，clientHeight<40）内容换行拉高会导致
  // dist 虚高 >400，此时不得更新按钮显隐，防止恢复后虽已在底部却残留「回到底部」按钮。
  if (!c || (typeof isWindowMinimizedOrHidden === "function" && isWindowMinimizedOrHidden())
      || c.offsetParent === null || c.clientHeight < 40 || c.scrollHeight <= 0) return;
  const dist = c.scrollHeight - c.scrollTop - c.clientHeight;
  // QA 333：挂载底不是真底——chatHasNewer 时即使贴着挂载底边也要亮出
  // 「回到底部」（点它跳到真最新）。
  $("btn-bottom").classList.toggle("hidden", (dist <= 400 && !state.chatHasNewer) || !!state.quoteFrom);
}

/** 点引用块跳到原消息，并亮出「回到回复」按钮一键跳回。 */
function jumpToQuoted(m) {
  state.quoteFrom = m.id;
  locateMessage(m.conversation_id, m.reply_to);
  const btn = $("back-to-reply");
  btn.classList.remove("hidden");
  syncBottomBtn();
  btn.onclick = () => {
    btn.classList.add("hidden");
    if (state.quoteFrom) locateMessage(m.conversation_id, state.quoteFrom);
    state.quoteFrom = null;
    syncBottomBtn();
  };
}

// 彩签分类：颜色即分类，序号 0–8 与存储层 categories.color 对应
const CAT_COLORS = ["#6B7280", "#E11D48", "#EA580C", "#CA8A04", "#059669", "#0891B2", "#2563EB", "#7C3AED", "#DB2777"];
// 彩签默认分类名（QA 323：改函数，现取翻译；用户自定义名是用户数据，不翻译）。
function catDefaultName(color) {
  return [I18N.t("common.gray"), I18N.t("common.red"), I18N.t("common.orange"), I18N.t("common.yellow"), I18N.t("common.green"), I18N.t("common.cyan"), I18N.t("common.blue"), I18N.t("common.purple"), I18N.t("common.pink")].map((n) => I18N.t(n))[color] || I18N.t("tag.category");
}
function catName(color) {
  const c = state.categories.find((x) => x.color === color);
  return c ? c.name : catDefaultName(color);
}
async function loadCategories() {
  try { state.categories = await invoke("list_categories"); } catch (_) { state.categories = []; }
  return state.categories;
}

/** 刷新一条消息的彩签小片：小片只显示分类名，备注不在小片上常驻，
 * 鼠标悬浮小片时才以提示形式出现（用户 2026-11-18 裁定）；点小片改分类，右键给分类改名。 */
/** 画一条彩签小片（同步，不调后端）：颜色与备注由调用方给。
 * 与 refreshMessageCategory 共用——单条刷新仍走后端取分类，批量补画
 * 直接用列表返回的分类信息。 */
function paintMessageCategoryChip(mid, span, color, note) {
  span.innerHTML = "";
  const hex = CAT_COLORS[color] || CAT_COLORS[0];
  const chip = document.createElement("span");
  chip.className = "tag-chip";
  chip.textContent = catName(color);
  chip.style.borderColor = hex;
  chip.style.color = hex;
  chip.dataset.color = String(color);
  chip.dataset.note = note || "";
  chip.title = note
    ? I18N.t("tag.noteClickToChangeTheCategoryRightClickToRenameTheCategory", { note })
    : I18N.t("tag.categoryClickToEditRightClickToRename", { v: catName(color) });
  chip.addEventListener("click", (e) => openCatPop(mid, e.currentTarget));
  chip.addEventListener("contextmenu", (e) => { e.preventDefault(); e.stopPropagation(); openRenamePop(color, e.currentTarget); });
  span.appendChild(chip);
}

async function refreshMessageCategory(mid, span) {
  try {
    const mc = await invoke("get_message_category", { messageId: mid });
    if (!mc) { span.innerHTML = ""; return; }
    paintMessageCategoryChip(mid, span, mc.color, mc.note);
  } catch (_) { /* 忽略 */ }
}

function appendMessage(container, m, renderedSet, opts) {
  if (renderedSet.has(m.id)) return;
  // 日期分隔：基准行必须是真消息行——AI 等待行没有时间戳，拿它当基准
  // 会算出假的「新的一天」、把分隔线插到等待气泡和问题之间（#3 实锤）。
  // QA 312：末行改倒序直取——旧版每条消息都全表 querySelectorAll，
  // 定位整段重铺 2000 条时是平方级开销；行按时间正序追加，末行必在尾部。
  let last = null;
  for (let n = container.lastElementChild; n; n = n.previousElementSibling) {
    if (n.classList && n.classList.contains("msg-row") && !n.dataset.waiting) { last = n; break; }
  }
  const lastTs = last ? Number(last.dataset.ts || 0) : 0;
  const newDay = !lastTs || fmtDay(lastTs) !== fmtDay(m.created_at);
  if (newDay) {
    const sep = document.createElement("div");
    sep.className = "date-sep";
    sep.innerHTML = `<span>${fmtDay(m.created_at)}</span>`;
    container.appendChild(sep);
  }
  const el = buildMessageEl(m, opts);
  el.dataset.ts = m.created_at;
  el.dataset.seq = m.seq || 0;
  // v1.0.1：AI 页用户消息的附件文件片（数据来自 state.aiAttMap，
  // loadAiMessages/发送后都会刷新；实时到达时 map 可能还没刷新，
  // fillAiAttChips 无数据即跳过，发送方 finally 的重渲染会补上）
  if (opts.ai && m.sender === "me") fillAiAttChips(el, m);
  // 消息分组：同日、同发送者、间隔 < 5 分钟时压缩间距
  if (!newDay && last && last.dataset.sender === m.sender && m.created_at - lastTs < 5 * 60 * 1000) {
    el.classList.add("grouped");
  }
  container.appendChild(el);
  renderedSet.add(m.id);
  // #3 等待行锚定（v2.6.5 重做，聊天与 AI 页同机制）：等待/流式行创建
  // 时问题可能还没落库渲染，只能先挂末尾；问题行一到，立刻把等待行
  // 挪到问题行正下方——等待→流式→完成全生命周期不许跳位。旧版只给
  // 聊天容器做了锚定且 AI 页全无，等待气泡永远停在问题上方、完成时
  // 靠整页重渲染「弹回」正确位置（v2.6.4 真机实锤）。
  const wr = state.aiWaitRows && state.aiWaitRows[container.id];
  if (wr && wr.isConnected && m.sender === "me") {
    // 锚点按消息 id 绑定（第三方评审采纳）：未绑定时第一条到达的
    // 「我」的消息就是提问、绑定它；绑定后只有锚点消息本身到达才
    // 挪行——等待期间用户再发普通消息，等待行不许被新消息「拐走」。
    if (!wr.dataset.anchorId) {
      wr.dataset.anchorId = m.id;
      el.after(wr);
    } else if (wr.dataset.anchorId === m.id) {
      el.after(wr);
    }
  }
  // 滚动定版：跟随开着才贴底；关着时 scrollTop 分毫不动。
  // QA 312：定位整段重铺期间不逐条贴底——scrollTop/scrollHeight
  // 每读一次都强制同步布局，2000 条就是 2000 次，定位完由
  // locateMessage 一次 scrollIntoView 落点。
  if (!state.locateInProgress && !(opts && opts.bulk)) {
    const fkey = container.id === "ai-messages" ? "ai" : "chat";
    if (state.follow[fkey]) container.scrollTop = container.scrollHeight;
    if (container.id === "messages") syncBottomBtn();
    if (container.id === "ai-messages") syncAiBottomBtn();
  }
}

/** 唯一的定位链路：切会话→加载消息→滚动到目标→高亮闪烁两次。
 *  colorHex 可选：从某个彩签分类发起的定位（点彩签、悬停列表、分类总览）传该分类颜色，
 *  脉冲高亮就用分类色；引用/搜索/收藏/置顶发起的定位不传，仍用默认蓝色。 */
// v1.4.1：后端 SQL 查询已 LEFT JOIN message_category 带回 category_color/category_note，
// 建行时同步画片，不再需要旧版冷定位后的 9 次全库分类扫描（refreshBulkCategoryChips）。

// QA 325：定位先挂窗口——目标前后各 60 行（约 121 行，够一屏加滚动余量），
// 挂到目标行立刻跳过去，其余行后台补。整段铺完再滚是卡顿主因（2000 条分片
// 铺 0.75 秒/4x 节流 3.8 秒，期间界面纹丝不动）。
const LOCATE_WIN = 60;
// QA 325：分片 10 条——4x 节流下单片建行约 52ms，加前插布局仍在 100ms 内。
// QA 328：最大量（2000 条全带彩签）下 10 条一片在 4x 节流时单片帧约
// 100–150ms（建行约 34ms + 前插布局约 23ms，均为节流后实测），窗口挂载、
// 窗下、窗上三段都超；改 5 条一片，单片帧约 45–70ms，留足余量。
// 代价是片数翻倍、补行总耗时略增（4x 下约 +3 秒），落点与窗口行不受影响
// （目标行仍在窗口内优先挂上）。
const LOCATE_CHUNK = 5;
// v1.4.0：冷定位先挂到目标下方足量行再居中（避免目标排在末尾、下方无内容被迫卡底再弹回）
const LOCATE_BELOW_READY = 14;
// v1.4.0：预热目标行前后各 N 行（覆盖落点视口及上沿缓冲，消除 content-visibility 估高漂移）
const LOCATE_WARM_RADIUS = 16;

function locateCenterGoal(container, el) {
  const er = el.getBoundingClientRect();
  const cr = container.getBoundingClientRect();
  const maxTop = Math.max(0, container.scrollHeight - container.clientHeight);
  const raw = container.scrollTop + (er.top + er.height / 2) - (cr.top + cr.height / 2);
  return Math.max(0, Math.min(maxTop, raw));
}

function locatePreserveAnchor(container, anchor, fn) {
  if (!anchor || !anchor.isConnected) { fn(); return; }
  const y0 = anchor.getBoundingClientRect().top;
  fn();
  const y1 = anchor.getBoundingClientRect().top;
  const diff = y1 - y0;
  if (Math.abs(diff) > 0.5) container.scrollTop += diff;
}

function locateFindViewportAnchor(container) {
  const cr = container.getBoundingClientRect();
  if (cr.height <= 0) return null;
  for (const row of container.children) {
    if (!row.classList || !row.classList.contains("msg-row")) continue;
    const r = row.getBoundingClientRect();
    if (r.height > 0 && r.bottom > cr.top + 1) return row;
  }
  return null;
}

function locateWarmNeighborhood(container, el, radius = LOCATE_WARM_RADIUS, anchor = null) {
  const rows = [];
  let cur = el;
  for (let i = 0; i < radius && cur; i++) {
    cur = cur.previousElementSibling;
    while (cur && (!cur.classList || !cur.classList.contains("msg-row"))) cur = cur.previousElementSibling;
    if (cur) rows.push(cur);
  }
  rows.push(el);
  cur = el;
  for (let i = 0; i < radius && cur; i++) {
    cur = cur.nextElementSibling;
    while (cur && (!cur.classList || !cur.classList.contains("msg-row"))) cur = cur.nextElementSibling;
    if (cur) rows.push(cur);
  }
  const added = [];
  locatePreserveAnchor(container, anchor || locateFindViewportAnchor(container), () => {
    for (const r of rows) {
      if (!r.classList.contains("locate-warm")) {
        r.classList.add("locate-warm");
        added.push(r);
      }
    }
  });
  return added;
}

function locateReleaseWarm(container, added, anchorEl) {
  if (!added || !added.length) return;
  locatePreserveAnchor(container, anchorEl, () => {
    for (const r of added) r.classList.remove("locate-warm");
  });
}

// v1.4.4：跨窗口远距离历史定位的离屏组片大小与时空滑入位移上限（px）
const LOCATE_STAGE_CHUNK = 32;
const LOCATE_PORTAL_TRAVEL_SAME = 340;
const LOCATE_PORTAL_TRAVEL_CROSS = 200;

/** v1.4.4：远距离历史跳转的合成器淡入过渡（纯 opacity / 极窄容器兜底微位移，零重排）：
 *  与方向一致的平滑滚动叠加，彻底消除跨数月历史瞬移的生硬感。 */
function locatePlayPortalFade(container, dir, useTranslateFallback) {
  if (!container || typeof container.animate !== "function") return;
  const reduced = window.matchMedia && window.matchMedia("(prefers-reduced-motion: reduce)").matches;
  if (reduced) return;
  try {
    const frames = useTranslateFallback
      ? [
          { opacity: 0.24, transform: `translateY(${dir < 0 ? 18 : -18}px)` },
          { opacity: 1, transform: "translateY(0)" },
        ]
      : [
          { opacity: 0.24 },
          { opacity: 1 },
        ];
    container.animate(frames, {
      duration: useTranslateFallback ? 260 : 190,
      easing: "cubic-bezier(0.22, 1, 0.36, 1)",
    });
  } catch (_) { /* 个别旧环境或测试桩不支持 Web Animations API 时静默降级 */ }
}

/** v1.4.0 / v1.4.4：实时跟踪目标中心的单程平滑滚动，根除“先滚动过一点，再滚动回来”：
 * 1) 滚动前预热目标及前后 16 行真实高度（.locate-warm，锚定当前视口不闪）；
 * 2) 滚动期临时关闭 overflowAnchor，避免浏览器原生锚定中途抢 scrollTop；
 * 3) 每帧按实时残余距离 dy = clampedGoal - scrollTop 推进 step = dy * (1 - sCur/sPrev)
 *    （s(u) = (1-u)^3 三次 ease-out），沿途跳过行解跳过变矮/变高时实时收敛，绝不过冲回弹。
 * 返回 true 表示平稳抵达目标，false 表示被用户滚轮/触控或新一轮定位中断。 */
async function smoothCenterElement(container, el, myGen, opts = {}) {
  if (!el || !el.isConnected || myGen !== state.locateGen) return false;
  const prevAnchor = container.style.overflowAnchor;
  container.style.overflowAnchor = "none";
  const warmed = locateWarmNeighborhood(container, el, LOCATE_WARM_RADIUS);
  let aborted = false;
  const onUserScroll = () => { aborted = true; };
  container.addEventListener("wheel", onUserScroll, { passive: true });
  container.addEventListener("touchstart", onUserScroll, { passive: true });
  container.addEventListener("pointerdown", onUserScroll, { passive: true });
  try {
    const initGoal = locateCenterGoal(container, el);
    const absInit = Math.abs(initGoal - container.scrollTop);
    const reduced = window.matchMedia && window.matchMedia("(prefers-reduced-motion: reduce)").matches;
    if (absInit <= 1 || reduced || container.clientHeight <= 0) {
      if (absInit > 0.5) container.scrollTop = initGoal;
      return !aborted && myGen === state.locateGen;
    }
    const dur = opts.duration || Math.max(240, Math.min(420, 200 + Math.sqrt(absInit) * 4.5));
    const t0 = performance.now();
    let sPrev = 1;
    await new Promise((resolve) => {
      const step = (now) => {
        if (aborted || myGen !== state.locateGen || !el.isConnected) { resolve(); return; }
        const u = Math.max(0, Math.min(1, (now - t0) / dur));
        const rem = 1 - u;
        const sCur = rem * rem * rem;
        const goal = locateCenterGoal(container, el);
        const dy = goal - container.scrollTop;
        if (u >= 1 || Math.abs(dy) <= 0.8) {
          container.scrollTop = goal;
          resolve();
          return;
        }
        const alpha = sPrev > 1e-6 ? Math.max(0, Math.min(1, 1 - sCur / sPrev)) : 1;
        sPrev = sCur;
        container.scrollTop += dy * alpha;
        requestAnimationFrame(step);
      };
      requestAnimationFrame(step);
    });
    if (!aborted && myGen === state.locateGen && el.isConnected) {
      await new Promise((r) => requestAnimationFrame(r));
      if (!aborted && myGen === state.locateGen && el.isConnected) {
        const finalGoal = locateCenterGoal(container, el);
        if (Math.abs(finalGoal - container.scrollTop) > 1) container.scrollTop = finalGoal;
      }
    }
    return !aborted && myGen === state.locateGen && el.isConnected;
  } finally {
    container.removeEventListener("wheel", onUserScroll);
    container.removeEventListener("touchstart", onUserScroll);
    container.removeEventListener("pointerdown", onUserScroll);
    const releaseAnchor = (aborted || myGen !== state.locateGen)
      ? locateFindViewportAnchor(container)
      : el;
    locateReleaseWarm(container, warmed, releaseAnchor);
    container.style.overflowAnchor = prevAnchor;
  }
}

/** QA 328：去掉 chunk 片段领头的假日期分隔——片段是脱离文档的临时容器，
 * 首行前面总会多出一个“新的一天”分隔；若首行与容器末行同日，这个分隔
 * 是假的（真分隔只在换日时出现）。首片（容器还空着）不动，领头分隔由
 * 窗上补行的接缝复核。窗上补行不用调这里：它的接缝在前插前已处理。 */
function stripChunkLeadingSep(frag, container) {
  const firstRow = frag.querySelector(".msg-row");
  if (!firstRow) return;
  let lastRow = null;
  for (let n = container.lastElementChild; n; n = n.previousElementSibling) {
    if (n.classList && n.classList.contains("msg-row") && !n.dataset.waiting) { lastRow = n; break; }
  }
  if (!lastRow) return;
  if (fmtDay(Number(lastRow.dataset.ts)) !== fmtDay(Number(firstRow.dataset.ts))) return;
  const leading = frag.firstElementChild;
  if (leading && leading.classList.contains("date-sep")) leading.remove();
}

/** QA 331：落点闪烁须在落点确认后才启动——旧实现在定位开始时就加类，
 * 动画 1.2 秒在窗口搭建/落点复核/平滑补滚里播完，落点定下来时已看不到
 * （冷启动实测：闪烁结束于 +1226ms，落点却在 +1741ms）。共用入口：
 * 先清旧类再挂（重播须先摘，否则加类是空操作），连点同一条时旧的摘类
 * 定时器先清掉，不许提前截断新闪；1600ms 后摘类。 */
function flashLocateTarget(el, colorHex) {
  if (el._flashTimer) { clearTimeout(el._flashTimer); el._flashTimer = 0; }
  el.classList.remove("flash");
  void el.offsetWidth; // 强制重排，动画重新起播
  if (colorHex) el.style.setProperty("--flash-ring", colorHex);
  el.classList.add("flash");
  el._flashTimer = setTimeout(() => {
    el.classList.remove("flash");
    el.style.removeProperty("--flash-ring");
    el._flashTimer = 0;
  }, 1600);
}

async function locateMessage(conversationId, messageId, colorHex) {
  const isAi = conversationId === state.aiConvId || conversationId.startsWith("ai");
  const targetView = isAi ? "ai" : "chat";
  const wasSameView = state.view === targetView;
  // ㉔：定位期间置旗，switchView 触发的 loadAiMessages 不得并发重渲染
  // 同一容器——旧实现两边赛跑：整段加载刚滚到目标，分页加载随后完成
  // 又把容器清空重铺，滚动落点被冲掉（AI 页落点不准的主因）。
  // QA 312：代号防并发——两次定位连点时旧一轮的分片循环须静默退出，
  // 不许把旧片段盖到新一轮之上；finally 只由最新一轮落旗。
  const myGen = (state.locateGen = (state.locateGen || 0) + 1);
  state.locateInProgress = true;
  try {
    // ㉕ / v1.4.1：定位到非当前打开的会话时先认领它（AI 与设备会话同口径），
    // 否则界面显示的是目标会话的消息，顶栏标题、草稿、置顶栏与后续发送却仍指着旧会话（串话）。
    let peerSwitched = false;
    if (isAi && conversationId !== state.aiConvId) {
      state.aiConvId = conversationId;
      state.renderedAi.clear();
    } else if (!isAi && conversationId && conversationId !== state.peerConvId) {
      const prevConvId = state.peerConvId;
      if (typeof flushPeerDraft === "function") flushPeerDraft(prevConvId);
      state.peerConvId = conversationId;
      state.peerConvTitle = "";
      state.renderedChat.clear();
      state.replyTo = null;
      const rbar = $("reply-bar");
      if (rbar) rbar.classList.add("hidden");
      if (typeof pendingAiRoute !== "undefined") pendingAiRoute = null;
      const abar = $("ai-route-bar");
      if (abar) abar.classList.add("hidden");
      peerSwitched = true;
    }
    // 入口模型定版：定位直达同样是「明确打开详情」，置旗供切回恢复
    if (!isAi) state.chatDetailOpen = true;
    switchView(targetView);
    if (isAi) loadAiConversations();
    if (peerSwitched) {
      try {
        const convs = await invoke("list_conversations");
        if (myGen !== state.locateGen) return;
        const conv = Array.isArray(convs) ? convs.find((c) => c.id === conversationId) : null;
        if (conv) state.peerConvTitle = conv.title || "";
        const inp = $("input");
        if (inp) {
          inp.value = (conv && conv.draft) ? conv.draft : "";
          if (typeof autoGrow === "function") autoGrow(inp);
          if (typeof updateDocBar === "function") updateDocBar();
        }
      } catch (_) { /* 忽略：标题稍后由 loadConversations 补齐 */ }
      if (typeof syncOfflineUI === "function") syncOfflineUI();
      else if (typeof syncPeerHead === "function") syncPeerHead();
      if (typeof loadConversations === "function") loadConversations();
    }
    // v1.4.0：等置顶栏显隐落定再定位滚动，避免跳转途中 #pin-bar 撑开/收起改变容器高度
    await Promise.all([
      refreshPinBar(),
      (typeof refreshFavIds === "function" && (!state.favIds || state.favIds.size === 0))
        ? refreshFavIds()
        : Promise.resolve(),
      (isAi && typeof refreshAiAttMap === "function")
        ? refreshAiAttMap()
        : Promise.resolve(),
    ]);
    if (myGen !== state.locateGen) return;
    const container = isAi ? $("ai-messages") : $("messages");
    const set = isAi ? state.renderedAi : state.renderedChat;
    if (!set.has(messageId)) {
      // v1.4.1：按目标消息 seq 窗口直查，突破旧版 limit: 2000 冷定位上限，
      // 只把前后 LOCATE_WIN 行搬进前端，不再一次性序列化整段数千条历史。
      let win = null;
      try {
        win = await invoke("list_messages_around", {
          conversationId,
          messageId,
          before: LOCATE_WIN,
          after: LOCATE_WIN,
        });
      } catch (_) {
        // 兼容未实现 list_messages_around 的旧桩：回落到 list_messages 本地切片
        const legacyMsgs = await invoke("list_messages", { conversationId, limit: 2000 });
        if (myGen !== state.locateGen) return;
        const lti = Array.isArray(legacyMsgs) ? legacyMsgs.findIndex((m) => m.id === messageId) : -1;
        if (lti >= 0) {
          const lw0 = Math.max(0, lti - LOCATE_WIN);
          const lw1 = Math.min(legacyMsgs.length, lti + LOCATE_WIN + 1);
          win = {
            messages: legacyMsgs.slice(lw0, lw1),
            target_index: lti - lw0,
            has_more: lw0 > 0,
            has_newer: lw1 < legacyMsgs.length,
          };
        }
      }
      if (myGen !== state.locateGen) return;
      if (!win || !Array.isArray(win.messages) || !win.messages.length) return;
      const msgs = win.messages;
      const ti = typeof win.target_index === "number"
        ? win.target_index
        : msgs.findIndex((m) => m.id === messageId);
      if (ti < 0 || ti >= msgs.length) return;

      // v1.4.4：在替换旧画面前先测量时间穿梭方向（-1=向更早历史向上滑入，+1=向更新消息向下滑入），
      // 并在离屏 DocumentFragment 中一次性构建目标窗口（约 121 行），彻底消灭原先
      // `container.innerHTML = ""` 后空屏 15 帧、再硬切瞬移的突兀感。
      const oldViewportRow = !peerSwitched
        ? (locateFindViewportAnchor(container) || container.querySelector(".msg-row"))
        : null;
      const oldSeq = oldViewportRow ? Number(oldViewportRow.dataset.seq || 0) : 0;
      const oldTs = oldViewportRow ? Number(oldViewportRow.dataset.ts || 0) : 0;
      const targetSeq = Number(msgs[ti].seq || 0);
      const targetTs = Number(msgs[ti].created_at || 0);
      let portalDir = -1;
      if (oldViewportRow) {
        if (targetSeq && oldSeq && targetSeq !== oldSeq) {
          portalDir = targetSeq < oldSeq ? -1 : 1;
        } else if (targetTs && oldTs && targetTs !== oldTs) {
          portalDir = targetTs < oldTs ? -1 : 1;
        } else {
          // 双方均缺少可比序号与时间戳时，不猜方向，直接原地落定
          portalDir = 0;
        }
      }

      const w0 = 0;
      const w1 = msgs.length;
      const warmFrom = Math.max(w0, ti - LOCATE_WARM_RADIUS);
      const warmTo = Math.min(w1 - 1, ti + LOCATE_WARM_RADIUS);
      const coldWarmed = [];
      const stagedFrag = document.createDocumentFragment();
      const stagedSet = new Set();
      for (let i = w0; i < w1; i += LOCATE_STAGE_CHUNK) {
        if (myGen !== state.locateGen) return;
        const chunkEnd = Math.min(i + LOCATE_STAGE_CHUNK, w1);
        for (let j = i; j < chunkEnd; j++) {
          appendMessage(stagedFrag, msgs[j], stagedSet, { ai: isAi, bulk: true });
          if (j >= warmFrom && j <= warmTo) {
            const row = stagedFrag.lastElementChild;
            if (row && row.classList && row.classList.contains("msg-row")) {
              row.classList.add("locate-warm");
              coldWarmed.push(row);
            }
          }
        }
        if (chunkEnd < w1) {
          await new Promise((r) => requestAnimationFrame(r));
        }
      }
      if (myGen !== state.locateGen) return;

      let el = null;
      let landed = false;
      const prevAnchor = container.style.overflowAnchor;
      container.style.overflowAnchor = "none";
      try {
        // ① 单帧原子替换 DOM，0 空白闪烁
        set.clear();
        for (const id of stagedSet) set.add(id);
        container.innerHTML = "";
        container.appendChild(stagedFrag);
        el = container.querySelector(`[data-mid="${messageId}"]`);
        if (!el) return;
        closeDrawer();

        // ② 日期点列 + 彩签条异步刷新（不阻塞入场滑行）
        if (!isAi && typeof rebuildDateRailFromServer === "function") rebuildDateRailFromServer(conversationId);
        if (!isAi && typeof refreshRibbon === "function") refreshRibbon();

        // ③ 时空滑入（Portal Glide）：从时间来向偏移半屏处淡入并沿三次 ease-out 曲线丝滑停靠至中心
        const goal = locateCenterGoal(container, el);
        const maxTop = Math.max(0, container.scrollHeight - container.clientHeight);
        const reduced = window.matchMedia && window.matchMedia("(prefers-reduced-motion: reduce)").matches;
        if (reduced || container.clientHeight <= 0 || portalDir === 0) {
          container.scrollTop = goal;
          landed = true;
        } else {
          const maxTravel = (!peerSwitched && wasSameView)
            ? LOCATE_PORTAL_TRAVEL_SAME
            : LOCATE_PORTAL_TRAVEL_CROSS;
          const travel = Math.round(Math.min(container.clientHeight * 0.58, maxTravel));
          const startTop = Math.max(0, Math.min(maxTop, goal - portalDir * travel));
          container.scrollTop = startTop;
          const actualDist = Math.abs(goal - startTop);
          locatePlayPortalFade(container, portalDir, actualDist < 32);
          if (actualDist >= 2) {
            landed = await smoothCenterElement(container, el, myGen, { duration: 360 });
          } else {
            container.scrollTop = goal;
            await new Promise((r) => requestAnimationFrame(r));
            landed = myGen === state.locateGen && el.isConnected;
          }
        }
      } finally {
        const releaseAnchor = (landed && myGen === state.locateGen && el && el.isConnected)
          ? el
          : locateFindViewportAnchor(container);
        locateReleaseWarm(container, coldWarmed, releaseAnchor);
        container.style.overflowAnchor = prevAnchor;
      }
      // QA 331：滑行平稳落点后才启动双脉冲光环，视觉节奏自然衔接。
      if (landed && myGen === state.locateGen && el && el.isConnected) {
        flashLocateTarget(el, colorHex);
      }
      // ⑤ 后台补行（AI 页）：先按页补窗下（直接追，不动滚动条），再按页补窗上
      // （临时容器建片、接缝修正、前插加位置补偿；用户滚走了就停）。
      // QA 333：聊天页不补行——窗口即全部挂载（目标前后各 LOCATE_WIN 行），
      // 窗外行留给上下翻页按需取；AI 页没有上下翻页，仍分页补全。
      if (isAi) {
        let expectedTop = container.scrollTop;
        let afterSeq = Number(msgs[msgs.length - 1].seq || 0);
        let moreNewer = !!win.has_newer && afterSeq > 0;
        while (moreNewer) {
          if (myGen !== state.locateGen) return;
          let page = [];
          try {
            page = await invoke("list_messages_after", { conversationId, after: afterSeq, limit: 200 });
          } catch (_) { break; }
          if (myGen !== state.locateGen) return;
          if (!Array.isArray(page) || !page.length) break;
          const nextAfter = Number(page[page.length - 1].seq || 0);
          if (nextAfter <= afterSeq) break;
          afterSeq = nextAfter;
          moreNewer = page.length >= 200;
          for (let i = 0; i < page.length; i += LOCATE_CHUNK) {
            if (myGen !== state.locateGen) return;
            const frag = document.createDocumentFragment();
            for (let j = i; j < Math.min(i + LOCATE_CHUNK, page.length); j++) {
              appendMessage(frag, page[j], set, { ai: true, bulk: true });
            }
            stripChunkLeadingSep(frag, container);
            container.appendChild(frag);
            if (i + LOCATE_CHUNK < page.length || moreNewer) {
              await new Promise((r) => requestAnimationFrame(r));
            }
          }
        }
        // QA 328：目标行是否还在视口附近，用 IntersectionObserver 跟踪——
        // 每片调 getBoundingClientRect 会强制整树布局，4x 下单次即可超 100ms，
        // 且漂移每片都发生时 144 片的布局代价会把补行拖到 20 秒以上。
        // 观察器只在窗上补行期间存活，结束后断开；回调是异步的，用户滚走后
        // 最多多补一片才停，无妨。
        let beforeSeq = Number(msgs[0].seq || 0);
        let moreOlder = !!win.has_more && beforeSeq > 0;
        let targetNearViewport = true;
        let targetObserver = null;
        if (moreOlder && el && typeof IntersectionObserver !== "undefined") {
          targetObserver = new IntersectionObserver((entries) => {
            for (const en of entries) targetNearViewport = en.isIntersecting;
          }, { root: container, rootMargin: "100% 0px", threshold: 0 });
          targetObserver.observe(el);
        }
        try {
          while (moreOlder) {
            if (myGen !== state.locateGen) return;
            let page = [];
            try {
              page = await invoke("list_messages", { conversationId, before: beforeSeq, limit: 200 });
            } catch (_) { break; }
            if (myGen !== state.locateGen) return;
            if (!Array.isArray(page) || !page.length) break;
            const nextBefore = Number(page[0].seq || 0);
            if (nextBefore <= 0 || nextBefore >= beforeSeq) break;
            beforeSeq = nextBefore;
            moreOlder = page.length >= 200;
            let stoppedByUser = false;
            for (let i = page.length - 1; i >= 0; i -= LOCATE_CHUNK) {
              if (myGen !== state.locateGen) return;
              if (Math.abs(container.scrollTop - expectedTop) > 4) {
                if (!targetNearViewport) { stoppedByUser = true; break; }
                expectedTop = container.scrollTop;
              }
              const lo = Math.max(0, i - LOCATE_CHUNK + 1);
              const tmp = document.createElement("div");
              for (let j = lo; j <= i; j++) appendMessage(tmp, page[j], set, { ai: true, bulk: true });
              // 接缝：与 loadOlderChat 同口径——新片末行与现有首行同日时，摘掉现有多余
              // 的日期分隔；同发送者 5 分钟内则首行加 grouped。
              const nextRow = container.querySelector(".msg-row");
              const rows = tmp.querySelectorAll(".msg-row");
              const lastNewRow = rows.length ? rows[rows.length - 1] : null;
              if (lastNewRow && nextRow) {
                const prevSep = nextRow.previousElementSibling;
                if (fmtDay(Number(lastNewRow.dataset.ts)) === fmtDay(Number(nextRow.dataset.ts))) {
                  if (prevSep && prevSep.classList.contains("date-sep")) prevSep.remove();
                  if (nextRow.dataset.sender === lastNewRow.dataset.sender
                    && Number(nextRow.dataset.ts) - Number(lastNewRow.dataset.ts) < 5 * 60 * 1000) {
                    nextRow.classList.add("grouped");
                  }
                }
              }
              const h0 = container.scrollHeight, top0 = container.scrollTop;
              container.prepend(...tmp.childNodes);
              expectedTop = top0 + (container.scrollHeight - h0);
              container.scrollTop = expectedTop;
              if (lo > 0 || moreOlder) await new Promise((r) => requestAnimationFrame(r));
            }
            if (stoppedByUser) break;
          }
        } finally {
          if (targetObserver) targetObserver.disconnect();
        }
      } else {
        // QA 333 / v1.4.1：窗口边界直接由后端 list_messages_around 给出
        state.chatHasMore = !!win.has_more;
        state.chatHasNewer = !!win.has_newer;
        if (typeof syncBottomBtn === "function") syncBottomBtn();
      }
      return;
    }
    // 目标已在渲染集合里：等布局落定后单程实时跟踪平滑滚动至正中（零过冲回弹）。
    const el = container.querySelector(`[data-mid="${messageId}"]`);
    if (el) {
      await new Promise((r) => requestAnimationFrame(() => requestAnimationFrame(r)));
      if (myGen !== state.locateGen || !el.isConnected) return;
      const landed = await smoothCenterElement(container, el, myGen);
      // QA 331：落点确认后才启动闪烁（与冷启动同口径）；已被新一轮接管或被用户手滚打断时不闪旧目标。
      if (landed && myGen === state.locateGen && el.isConnected) flashLocateTarget(el, colorHex);
    }
  } finally {
    // QA 312：只由最新一轮落旗——旧一轮被接管后提前返回，不许把
    // 新一轮的定位保护旗也清掉。
    if (myGen === state.locateGen) {
      state.locateInProgress = false;
      // QA 346：定位落点定后，按实际位置同步跟随——用户点引用是主
      // 动离开最新，落在旧消息上时跟随须关；否则跟随仍为真，随后新
      // 消息到达、迟加载图片定型、窗口恢复都会把视图抢回最新。
      // 落在底部（回到回复到最新）时跟随保持开，新消息照常跟随。
      const lc = isAi ? $("ai-messages") : $("messages");
      if (lc) {
        const ldist = lc.scrollHeight - lc.scrollTop - lc.clientHeight;
        state.follow[isAi ? "ai" : "chat"] = ldist <= followTolerancePx(lc);
      }
    }
  }
  closeDrawer();
}

/** ㉛ 未连接态的聊天页形态（含 v1.5.3 已连设备 A 但正在翻看设备 B 历史会话）：
 * 输入行及关联工具条换成提示带（同一位置），顶栏状态如实。浏览路径（会话列表/
 * 消息加载/分页/跳转）一律不看连接状态——历史是本地数据。 */
function isViewingConnectedPeer() {
  return !!(
    state.connected
    && state.connectedConvId
    && state.peerConvId
    && state.peerConvId === state.connectedConvId
  );
}

function syncOfflineUI() {
  const canSend = isViewingConnectedPeer();
  const viewingOtherPeer = !!(
    state.connected
    && state.connectedConvId
    && state.peerConvId
    && state.peerConvId !== state.connectedConvId
  );
  const off = !canSend;
  const band = $("offline-band");
  if (band) {
    band.classList.toggle("hidden", !off);
    const bandText = band.querySelector("span");
    if (bandText) {
      bandText.textContent = viewingOtherPeer
        ? I18N.t("conn.connectedOtherPeerViewHistoryOnly", { v: state.peerName || I18N.t("conn.otherDevice") })
        : I18N.t("conn.notConnectedYouCanOnlyViewHistory");
    }
  }
  const goBtn = $("btn-go-connect");
  if (goBtn) {
    goBtn.textContent = viewingOtherPeer
      ? I18N.t("conn.backToActiveChat")
      : I18N.t("conn.goToConnect");
  }
  const row = document.querySelector("#composer .composer-row");
  if (row) row.classList.toggle("hidden", off);
  const attachBar = $("attach-bar");
  if (attachBar) attachBar.classList.toggle("hidden", off || !state.pendingFiles.length);
  const replyBar = $("reply-bar");
  if (replyBar) replyBar.classList.toggle("hidden", off || !state.replyTo);
  const aiRouteBar = $("ai-route-bar");
  if (aiRouteBar) {
    const hasRoute = typeof pendingAiRoute !== "undefined" && !!pendingAiRoute;
    aiRouteBar.classList.toggle("hidden", off || !hasRoute);
  }
  const aiPick = $("ai-pick");
  if (aiPick && off) aiPick.classList.add("hidden");
  const docBar = $("doc-bar");
  if (docBar) {
    const hasDoc = typeof docSuggestion !== "undefined" && !!docSuggestion;
    docBar.classList.toggle("hidden", off || !hasDoc);
  }
  if (off && typeof clearPeerTyping === "function") clearPeerTyping();
  // #17 断开钮随连接状态走（v2.6.5）：未连接时根本不显示（旧版只是
  // 禁用、还摆在顶栏——状态写着未连接却挂着「断开」，真机两度实锤）；
  // 连接中/已连接/重连中才出现，可点断开/取消。
  const showDisc = state.linkState && state.linkState !== "off";
  $("btn-disconnect").classList.toggle("hidden", !showDisc);
  $("btn-disconnect").disabled = false;
  syncPeerHead();
}

/** ㉛ 聊天顶栏如实：标题是当前打开会话的设备名；状态点/文案——
 * 未连接=灰点「未连接」；连的就是本会话=绿点「已连接」；连的是别的
 * 设备=绿点并写明「当前连接：X」，不假装本会话可发。 */
function syncPeerHead() {
  // #2：没有打开任何会话时不摆名为「未连接」的假会话标题
  $("peer-name").textContent = state.peerConvTitle || I18N.t("chat.noConversationsYet");
  const dot = $("peer-dot");
  const txt = $("peer-state-text");
  if (!state.connected) {
    dot.className = "status-dot";
    txt.textContent = I18N.t("conn.notConnected");
  } else if (state.connectedConvId && state.peerConvId && state.connectedConvId !== state.peerConvId) {
    dot.className = "status-dot on";
    txt.textContent = I18N.t("conn.connectedTo2", { v: state.peerName || I18N.t("conn.otherDevice") });
  } else {
    dot.className = "status-dot on";
    txt.textContent = I18N.t("conn.connected");
  }
  $("nav-conn-dot").classList.toggle("on", !!state.connected);
  // 连接状态变化时顺手刷新开发者区的协商 MTU 展示（QA 266）
  refreshDevMtu();
}
$("btn-go-connect").addEventListener("click", async () => {
  if (state.connected && state.connectedConvId && state.peerConvId !== state.connectedConvId) {
    const prevConvId = state.peerConvId;
    if (typeof flushPeerDraft === "function") flushPeerDraft(prevConvId);
    state.peerConvId = state.connectedConvId;
    state.peerConvTitle = state.peerName || "";
    state.replyTo = null;
    const rbar = $("reply-bar");
    if (rbar) rbar.classList.add("hidden");
    if (typeof pendingAiRoute !== "undefined") pendingAiRoute = null;
    const abar = $("ai-route-bar");
    if (abar) abar.classList.add("hidden");
    try {
      const convs = await invoke("list_conversations");
      const cur = Array.isArray(convs) ? convs.find((c) => c.id === state.connectedConvId) : null;
      if (cur && cur.title) state.peerConvTitle = cur.title;
    } catch (_) { /* 标题已有 peerName 兜底 */ }
    state.chatDetailOpen = true;
    switchView("chat");
    loadChatMessages();
    syncOfflineUI();
    return;
  }
  switchView("connect");
});
document.querySelector(".capsule").addEventListener("click", () => switchView("connect"));

// ---------- 视图切换 ----------
function switchView(view) {
  state.view = view;
  // 左栏目的地各自高亮；连接页是独立模块、不进左栏（v2.6.3 用户裁定），
  // 身处连接页时没有任何左栏项匹配，天然无高亮——进入路径只有冷启动落点、
  // 未连接提示带「去连接」按钮与顶栏状态胶囊，都直接调 switchView("connect")。
  document.querySelectorAll(".nav-item").forEach((b) =>
    b.classList.toggle("active", b.dataset.view === view));
  $("chat-view").classList.toggle("hidden", view !== "chat");
  $("connect-view").classList.toggle("hidden", view !== "connect");
  $("ai-view").classList.toggle("hidden", view !== "ai");
  $("tags-view").classList.toggle("hidden", view !== "tags");
  $("fav-view").classList.toggle("hidden", view !== "favorites");
  $("settings-view").classList.toggle("hidden", view !== "settings");
  closePinList();
  applyAside(true); // 切页是程序性跟随：立即到位，不播展开/收起动画（QA 300，同 QA 287 口径）
  syncDrawer(true); // 切页是程序性跟随：立即到位，不播滑入滑出（QA 287）
  if (view === "chat") {
    syncOfflineUI();
    // 首次进聊天页且尚未渲染任何消息时才加载历史；已渲染过则保持
    // 浏览位置（导航互切不丢在看的会话与滚动位置）。
    if (state.peerConvId && state.renderedChat.size === 0) loadChatMessages();
  }
  // 视图刚变可见时补量一次输入框高度（隐藏期间 autoGrow 会跳过）
  autoGrow($("input"));
  autoGrow($("ai-input"));
  if (view === "tags") loadCategoryList();
  if (view === "favorites") loadFavList();
  if (view === "ai") { loadAiConversations(); loadAiMessages(); loadGatewaySettings(); }
  if (view === "settings") loadSettings();
  syncSettingsLiveTimer();
  // 置顶栏按视图各一份（⑲）：进聊天/AI 页时都刷新到本会话的置顶
  if (view === "ai" || view === "chat") refreshPinBar();
  // 进设置页时刷新开发者区的协商 MTU 展示（QA 266，非开发者模式内部会跳过）
  if (view === "settings") refreshDevMtu();
  // #21：切页后可见中的 toast 按新页面的输入框重新锚定
  if (typeof toastVisible === "function" && toastVisible()) positionToast();
  // QA 307：非聊天/AI 页期间收到的消息，追加时的贴底落在隐藏容器
  // 上是空操作（display:none 无布局、scrollHeight 为 0），跟随开关
  // 本身没丢、落点丢了——切回时按 resnapIfFollowing 三拍重贴底；
  // follow 为 false（上滑钉住）时它内部跳过，位置分毫不动。
  if (view === "chat" || view === "ai") resnapIfFollowing();
}

document.querySelectorAll(".nav-item").forEach((b) =>
  b.addEventListener("click", () => {
    // 「聊天」不直达视图：按入口模型定版分流（见 goChat）；其余页签直达。
    if (b.dataset.view === "chat") goChat();
    else switchView(b.dataset.view);
  }));

/** 入口模型定版（v2.6.4，用户 2026-11-22 亲自复述确认）——左栏「聊天」
 * （及命令面板/连接页「进入聊天」等同义入口）的分流，判定顺序：
 * ① 恢复优先：已打开过会话详情 → 回到刚才那个详情（切去别页再切回不丢）；
 * ② 已连接 → 当前连接对端的会话（「有连接了，那么就是这个会话」）；
 * ③ 未连接 → 一律落连接页（不分有无会话），不许落到「进聊天页但没选
 * 会话」的空态。进详情的手动路径唯一：展开会话列表点某个具体会话。
 * QA161 裁定（v2.6.6）：①只在已连接时成立——未连接（含刚断开、含
 * 刚手动看过离线详情）点「聊天」永远落连接页，恢复资格进未连接即清。 */
async function goChat() {
  // QA161 语义裁定（v2.6.6，用户 2026-11-22 拍板）：「切回恢复」只在
  // 已连接 regime 成立——未连接时点「聊天」一律落连接页，哪怕刚手动
  // 打开过离线详情（离线详情不进恢复资格）；顺手清掉恢复资格，进
  // 未连接状态即作废（断开事件处亦有清零，双保险）。
  if (!state.connected) {
    state.chatDetailOpen = false;
    switchView("connect");
    return;
  }
  if (state.chatDetailOpen && state.peerConvId) { switchView("chat"); return; }
  if (state.connected) {
    if (state.connectedConvId) {
      const switching = state.peerConvId !== state.connectedConvId;
      state.peerConvId = state.connectedConvId;
      if (switching) {
        const cur = (await invoke("list_conversations").catch(() => []))
          .find((c) => c.id === state.connectedConvId);
        if (cur) state.peerConvTitle = cur.title || "";
      }
      state.chatDetailOpen = true;
      switchView("chat");
      if (switching) loadChatMessages();
      syncPeerHead();
      return;
    }
    switchView("chat");
    return;
  }
  switchView("connect");
}

// ---------- 会话列表收起/展开（列表为应用级组件：聊天页与连接页可用；收起即整列消失，不留残条） ----------
// 默认收起（用户裁定，两次确认）：每次启动程序都以收起状态进入，不沿用上次退出时的展开状态；
// 本次运行内用户展开/收起的选择照常生效，重启后回到收起。
// 状态只许由悬浮开关改：页面切换永不自动弹开（v2.4.1 修——旧版导航点「聊天」时
// 会强制把收起状态改成展开，用户反馈一切换菜单列表就自己弹开）。
// 开关形态（v2.4.1 用户定版）：唯一的展开/收起入口是骑在左导航/列表与内容区分界线上的
// 圆形悬浮按钮（原页头 » 展开按钮与列表头 « 收起按钮已收敛删除），
// 聊天页与连接页出现（v2.6.4 入口模型定版：身处连接页也要能展开列表、
// 点会话进详情——未连接时进详情的手动路径唯一就是列表点选）。
let asideBootDone = false;
let asideHideTimer = null;
// 侧栏显隐（QA 300 双形态，QA 304 修订宽窗）：窄窗（≤1100px）覆盖
// 式抽屉，侧栏 transform 平移、聊天区不动；宽窗保留并排占位走连续
// 宽度推动——侧栏滑入的同时聊天区 margin 同步连续让位、内容随之
// 连续重排（QA 300 的 transform 让位 + 落位切 margin 已被真机否决：
// 落位单帧重构顿挫，用户 2026-12-11 实测裁定）。形态由 CSS 媒体
// 查询门控，JS 只切状态类、与窗口宽度无关。动画可打断——反向切换
// 先清在途定时器再切状态类，CSS 过渡自当前位置平滑反向（侧栏与
// margin 同参数，贴合不破）。切页与启动等程序性跟随传 immediate：
// .anim-off 关过渡立即到位、不播动画（同 QA 287 口径，状态语义
// 不变）。关闭动画结束（190ms，略长于收起 180ms）才落 hidden 做
// display:none 收尾。
function applyAside(immediate = false) {
  if (!asideBootDone) {
    asideBootDone = true;
    localStorage.setItem("bl-aside", "collapsed");
  }
  const collapsed = localStorage.getItem("bl-aside") === "collapsed";
  // 列表可用页：聊天页与连接页（v2.6.4 起连接页同列）；其余页整列隐藏。
  const onListView = state.view === "chat" || state.view === "connect";
  const want = onListView && !collapsed;
  const el = $("aside");
  const main = $("main");
  const fb = $("btn-aside-float");
  if (immediate) {
    if (asideHideTimer) { clearTimeout(asideHideTimer); asideHideTimer = null; }
    for (const n of [el, main, fb]) n.classList.add("anim-off");
    el.classList.toggle("hidden", !want);
    el.classList.toggle("aside-collapsed", !want);
    main.classList.toggle("main-aside-open", want);
    fb.classList.toggle("aside-open", want);
    void el.offsetWidth;
    for (const n of [el, main, fb]) n.classList.remove("anim-off");
  } else if (want) {
    if (asideHideTimer) { clearTimeout(asideHideTimer); asideHideTimer = null; }
    if (el.classList.contains("hidden")) {
      el.classList.remove("hidden");
      el.classList.add("aside-collapsed");
      void el.offsetWidth; // 先提交收起态位置，随后摘类才有过渡
      el.classList.remove("aside-collapsed");
    } else if (el.classList.contains("aside-collapsed")) {
      // 收起途中反向展开：自当前位置平滑展开，聊天区同步反向推动
      el.classList.remove("aside-collapsed");
    }
    // QA 304：宽窗 margin 与侧栏同步连续让位（窄窗此类无样式、无效）
    main.classList.add("main-aside-open");
  } else if (!el.classList.contains("hidden") && !el.classList.contains("aside-collapsed")) {
    el.classList.add("aside-collapsed");
    // QA 304：宽窗 margin 同步连续收回，聊天区随侧栏滑回连续重排
    main.classList.remove("main-aside-open");
    if (asideHideTimer) clearTimeout(asideHideTimer);
    asideHideTimer = setTimeout(() => {
      asideHideTimer = null;
      el.classList.add("hidden");
    }, 190);
  }
  // 已在收起途中再收到关闭：交给在途定时器收尾，不掐断动画
  // 悬浮开关定位（QA 300）：left 固定导航右缘，展开靠 .aside-open 的
  // transform 平移 288px 跟到列表右缘（与侧栏同参数过渡、动画期间贴
  // 着分界线跟随，z 高于侧栏完整可见）；图标随状态翻转。
  fb.classList.toggle("hidden", !onListView);
  if (onListView) {
    if (!immediate) fb.classList.toggle("aside-open", want);
    fb.querySelector(".float-ico-open").classList.toggle("hidden", !collapsed);
    fb.querySelector(".float-ico-close").classList.toggle("hidden", collapsed);
    fb.title = collapsed ? I18N.t("chat.expandConversationList") : I18N.t("chat.collapseConversationList");
  }
}
$("btn-aside-float").addEventListener("click", () => {
  const collapsed = localStorage.getItem("bl-aside") === "collapsed";
  localStorage.setItem("bl-aside", collapsed ? "open" : "collapsed");
  applyAside();
});
// 跨 1100px 断点缩放（QA 300，DeepSeek 评审点）：形态切换瞬间取消在途
// 动画、按目标形态静止态立即到位（一次重排可接受），防 transform/margin
// 残留错位；启动未完成前不抢跑（首个 applyAside 负责落位）。
window.matchMedia("(max-width: 1100px)").addEventListener("change", () => {
  if (asideBootDone) applyAside(true);
});

// ---------- 会话列表 ----------
async function loadConversations() {
  // ⑲ 加固：拉取失败时保留现有列表、只记日志，绝不先清空再渲染——
  // 旧写法 invoke 一失败列表就整体变空，看起来像「会话不见了」；
  // 单条渲染异常也只跳过该条，不连累整表。
  let convs;
  try {
    convs = await invoke("list_conversations");
  } catch (e) {
    invoke("log_frontend", { msg: "会话列表加载失败（保留现有列表）：" + String(e) }).catch(() => {});
    return;
  }
  const list = $("conv-list");
  list.innerHTML = "";
  const peerConvs = convs.filter((c) => c.kind === "peer");
  // ㉛ 当前打开的会话不被列表刷新顶掉（落点/浏览位置保持）；只有它
  // 不存在了才回落到最近一条设备会话
  if (!peerConvs.some((c) => c.id === state.peerConvId)) {
    state.peerConvId = peerConvs.length ? peerConvs[peerConvs.length - 1].id : null;
  }
  const cur = peerConvs.find((c) => c.id === state.peerConvId);
  state.peerConvTitle = cur ? (cur.title || "") : state.peerConvTitle;
  for (const c of peerConvs) {
    try {
      const item = document.createElement("div");
      item.className = "list-item conv-item";
      item.innerHTML = `<span class="li-main"><span class="li-title"><span>${esc(c.title || "")}</span></span><span class="li-sub">${I18N.t("chat.deviceConversations")}</span></span>`;
      // ㉛ 点开会话即加载本地历史（与连接状态无关）；点已打开的会话
      // 不重载——浏览位置保持不重置
      item.addEventListener("click", () => {
        const switching = state.peerConvId !== c.id;
        if (switching) {
          const prevConvId = state.peerConvId;
          if (typeof flushPeerDraft === "function") flushPeerDraft(prevConvId);
          state.replyTo = null;
          const rbar = $("reply-bar");
          if (rbar) rbar.classList.add("hidden");
          if (typeof pendingAiRoute !== "undefined") pendingAiRoute = null;
          const abar = $("ai-route-bar");
          if (abar) abar.classList.add("hidden");
        }
        state.peerConvId = c.id;
        state.peerConvTitle = c.title || "";
        state.chatDetailOpen = true; // 入口模型定版：进详情的手动路径唯一就是列表点选
        switchView("chat");
        if (switching) loadChatMessages();
        syncOfflineUI();
      });
      list.appendChild(item);
    } catch (_) { /* 单条坏数据跳过，不打断整表 */ }
  }
  syncOfflineUI();
}

// ---------- 聊天 ----------
/* 分页懒加载（2026-11-18 用户问性能后补）：打开会话只渲染最近 CHAT_PAGE 条，
   向上滚到接近顶部时再按页往前补，DOM 数量始终跟着「实际看过多少」走，
   消息再多也不会一打开就把成千上万个节点全铺出来。定位（搜索/彩签/引用）
   走 locateMessage 的窗口加载，窗外行由上下翻页按需取。 */
const CHAT_PAGE = 100;
// QA 333：窗口化挂载——#messages 里最多挂 CHAT_WIN_MAX 行，超了就从两端裁，
// 视口上下各留 CHAT_WIN_PAD 行。滑块长度只认挂载行数：定位全量补行/深翻页
// 会把挂载顶到 2000 行，滑块压到约 2px 且不再恢复（实测见 qa333/analysis.md）。
const CHAT_WIN_MAX = 400;
const CHAT_WIN_PAD = 150;
async function loadChatMessages(opts = {}) {
  if (!state.peerConvId) return;
  // QA 312：与 loadAiMessages 同口径——定位期间不并发重铺。分片前
  // locate 的整段重铺是同步块，loadChatMessages 的 100 行插不进来；
  // 分片后 rAF 间隙里它会先清 set 再铺 100 行，locate 的循环去重
  // （appendMessage 首行）就把最新 100 条跳过、最后整段挂回时这
  // 100 行又被清掉——定位完最新消息凭空消失（jsdom 复现：1900/2000）。
  // 定位链路自己管加载（重铺分支渲染整段 2000 条），这里直接让行。
  if (state.locateInProgress) return;
  const convId = state.peerConvId;
  const [, , msgs, convs] = await Promise.all([
    refreshFavIds(),
    refreshRibbon(),
    invoke("list_messages", { conversationId: convId, limit: CHAT_PAGE }),
    invoke("list_conversations").catch(() => []),
  ]);
  if (state.locateInProgress || state.peerConvId !== convId) return;
  const container = $("messages");
  const frag = document.createDocumentFragment();
  const nextRendered = new Set();
  for (const m of msgs) appendMessage(frag, m, nextRendered, { bulk: true });
  container.innerHTML = "";
  state.renderedChat.clear();
  for (const id of nextRendered) state.renderedChat.add(id);
  container.appendChild(frag);
  state.chatHasMore = msgs.length >= CHAT_PAGE;
  state.chatLoadingOlder = false;
  // QA 333：打开即最新页，尾部已挂载（chatHasNewer=false）；向下翻页旗标复位
  state.chatHasNewer = false;
  state.chatLoadingNewer = false;
  if (!opts.skipResnap && state.follow.chat) container.scrollTop = container.scrollHeight;
  if (typeof syncBottomBtn === "function") syncBottomBtn();
  // 恢复本会话草稿（切离旧会话前已通过 flushPeerDraft 落盘，不会跨会话串写）
  const conv = Array.isArray(convs) ? convs.find((c) => c.id === state.peerConvId) : null;
  if (!state.peerConvTitle && conv && conv.title) {
    state.peerConvTitle = conv.title;
    syncPeerHead();
  }
  $("input").value = (conv && conv.draft) ? conv.draft : "";
  autoGrow($("input"));
  updateDocBar();
  refreshPinBar();
  rebuildDateRail();
  // QA 307：同 loadAiMessages——异步整表渲染落定后补重贴底（动画回底时由 jumpToLatestChat 接管）
  if (!opts.skipResnap) resnapIfFollowing();
}

/** 向上翻页：取当前最旧一条之前的一页，拼到顶部并保持阅读位置不动。 */
async function loadOlderChat() {
  const container = $("messages");
  // QA 312：定位平滑滚动途中 scrollTop 会经过 <120 区间，翻页前插会
  // 与滚动动画抢位置——定位期间不翻页，落点定后再由用户滚动触发。
  if (!state.peerConvId || !state.chatHasMore || state.chatLoadingOlder || state.locateInProgress) return;
  const first = container.querySelector(".msg-row");
  if (!first) return;
  state.chatLoadingOlder = true;
  try {
    // 游标只认本机入账序号 seq（v2.5.1）：旧版按 created_at 严格小于翻页，
    // 与游标同毫秒的消息会被永久吞掉，且双机时钟差下墙钟序本身就是乱序。
    const beforeSeq = Number(first.dataset.seq || 0);
    const convId = state.peerConvId;
    const older = await invoke("list_messages", { conversationId: state.peerConvId, before: beforeSeq > 0 ? beforeSeq : null, limit: CHAT_PAGE });
    // QA 333：等待期间切了会话或被定位接管，不再往当前容器里拼
    if (state.peerConvId !== convId || state.locateInProgress) return;
    const fresh = older.filter((m) => !state.renderedChat.has(m.id));
    if (!fresh.length) { state.chatHasMore = false; return; }
    if (older.length < CHAT_PAGE) state.chatHasMore = false;
    // 先在临时容器里按正常顺序渲染（复用日期分隔/分组逻辑），再处理与现有第一条的接缝
    const tmp = document.createElement("div");
    for (const m of fresh) appendMessage(tmp, m, state.renderedChat, {});
    const nextRow = container.querySelector(".msg-row");
    if (nextRow) {
      const lastNew = tmp.querySelectorAll(".msg-row");
      const lastNewRow = lastNew.length ? lastNew[lastNew.length - 1] : null;
      const prevSep = nextRow.previousElementSibling;
      if (lastNewRow && fmtDay(Number(lastNewRow.dataset.ts)) === fmtDay(Number(nextRow.dataset.ts))) {
        // 同一天：现有第一条上方那条日期分隔成了多余的（新批次里已有同日分隔或同属一天）
        if (prevSep && prevSep.classList.contains("date-sep")) prevSep.remove();
        if (nextRow.dataset.sender === lastNewRow.dataset.sender && Number(nextRow.dataset.ts) - Number(lastNewRow.dataset.ts) < 5 * 60 * 1000) {
          nextRow.classList.add("grouped");
        }
      }
    }
    const h0 = container.scrollHeight;
    const top0 = container.scrollTop;
    container.prepend(...tmp.childNodes);
    container.scrollTop = top0 + (container.scrollHeight - h0);
    // QA 333：前插一页后可能超窗口上限，从底边裁（视口上下各留 150 行）
    trimChatRows();
    rebuildDateRail();
  } catch (_) {
    /* 翻页失败不打断阅读，下次滚到顶再试 */
  } finally {
    state.chatLoadingOlder = false;
  }
}

/** 裁剪挂载行（QA 333）：#messages 里行数超 CHAT_WIN_MAX 时，从两端裁掉
 * 远离视口的行，只留视口上下各 CHAT_WIN_PAD 行。锚定行定位补偿 scrollTop，
 * 被裁行同步移出 renderedChat（否则定位暖启动查不到行、翻页去重永久跳过）。
 * 裁掉哪边、哪边的旗标（chatHasMore/chatHasNewer）置 true；只在翻页落定后
 * 调用，定位期间不裁（locate 自己管窗口）。 */
function trimChatRows() {
  const c = $("messages");
  if (!c || state.locateInProgress) return;
  const rows = c.querySelectorAll(".msg-row");
  if (rows.length <= CHAT_WIN_MAX) return;
  const top = c.scrollTop, bottom = top + c.clientHeight;
  // 视口内首末行下标（纯读一遍：读与写不交错，只触发一次布局）
  let first = rows.length, last = -1;
  for (let i = 0; i < rows.length; i++) {
    const ot = rows[i].offsetTop, oh = rows[i].offsetHeight;
    if (ot + oh >= top && ot <= bottom) { if (i < first) first = i; if (i > last) last = i; }
  }
  if (last < 0) { first = rows.length - CHAT_WIN_PAD; last = rows.length - 1; } // 视口内无行：保尾部
  const keepFrom = Math.max(0, first - CHAT_WIN_PAD);
  const keepTo = Math.min(rows.length - 1, last + CHAT_WIN_PAD);
  if (keepFrom === 0 && keepTo === rows.length - 1) return;
  // 锚定行：裁后把它写回同一视口位置，阅读位置不动
  const anchor = rows[keepFrom];
  const anchorRel = anchor.offsetTop - top;
  let removedAbove = 0, removedBelow = 0;
  // 顶部：删掉锚定行之前的所有节点——但紧贴它前面的日期分隔是它的
  // （标的就是锚定行那天的日期），留着。
  if (keepFrom > 0) {
    const before = [];
    for (let n = c.firstChild; n && n !== anchor; n = n.nextSibling) before.push(n);
    for (let k = 0; k < before.length; k++) {
      const node = before[k];
      if (k === before.length - 1 && node.classList && node.classList.contains("date-sep")) continue;
      if (node.classList && node.classList.contains("msg-row")) { state.renderedChat.delete(node.dataset.mid); removedAbove++; }
      node.remove();
    }
  }
  // 底部：保留末行之后的所有节点全删（行与悬空日期分隔一起走）
  const keepLast = rows[keepTo];
  let node = keepLast.nextSibling;
  while (node) {
    const next = node.nextSibling;
    if (node.classList && node.classList.contains("msg-row")) { state.renderedChat.delete(node.dataset.mid); removedBelow++; }
    node.remove();
    node = next;
  }
  c.scrollTop = anchor.offsetTop - anchorRel;
  if (removedAbove > 0) state.chatHasMore = true;
  if (removedBelow > 0) state.chatHasNewer = true;
  syncBottomBtn();
}

/** 向下翻页（QA 333）：与 loadOlderChat 镜像——取当前最末一条之后的一页，
 * 拼到底部；窗口化挂载下，定位/上翻后被裁的尾部就靠它翻回来。 */
async function loadNewerChat() {
  const container = $("messages");
  if (!state.peerConvId || !state.chatHasNewer || state.chatLoadingNewer || state.locateInProgress) return;
  const rows = container.querySelectorAll(".msg-row");
  const last = rows.length ? rows[rows.length - 1] : null;
  if (!last) return;
  state.chatLoadingNewer = true;
  try {
    // 游标只认本机入账序号 seq（与 loadOlderChat 同口径）
    const afterSeq = Number(last.dataset.seq || 0);
    const convId = state.peerConvId;
    const newer = await invoke("list_messages_after", { conversationId: state.peerConvId, after: afterSeq > 0 ? afterSeq : 0, limit: CHAT_PAGE });
    // 等待期间切了会话或被定位接管，不再往当前容器里拼
    if (state.peerConvId !== convId || state.locateInProgress) return;
    const fresh = newer.filter((m) => !state.renderedChat.has(m.id));
    if (!fresh.length) { state.chatHasNewer = false; return; }
    if (newer.length < CHAT_PAGE) state.chatHasNewer = false;
    // 先在临时容器里按正常顺序渲染（复用日期分隔/分组逻辑），再处理与现有
    // 最末一条的接缝；整片追加，不逐条贴底（翻页是阅读动作，不抢滚动条）。
    // 注意：appendChild 只接受一个节点，展开 childNodes 只会追加第一个——
    // 须用 DocumentFragment 整片追加（prepend 可展开多节点，不受此限）。
    const tmp = document.createDocumentFragment();
    for (const m of fresh) appendMessage(tmp, m, state.renderedChat, {});
    const firstNew = tmp.querySelector(".msg-row");
    if (firstNew) {
      const firstSep = firstNew.previousElementSibling;
      if (fmtDay(Number(firstNew.dataset.ts)) === fmtDay(Number(last.dataset.ts))) {
        // 同一天：新片打头的日期分隔是多余的（现有末行那天已有分隔）
        if (firstSep && firstSep.classList.contains("date-sep")) firstSep.remove();
        if (firstNew.dataset.sender === last.dataset.sender && Number(firstNew.dataset.ts) - Number(last.dataset.ts) < 5 * 60 * 1000) {
          firstNew.classList.add("grouped");
        }
      }
    }
    // 追加到底部不挪 scrollTop（新内容在视口下方）；超窗后从顶部裁
    container.appendChild(tmp);
    trimChatRows();
    rebuildDateRail();
  } catch (_) {
    /* 翻页失败不打断阅读，下次滚到底再试 */
  } finally {
    state.chatLoadingNewer = false;
  }
}

/** 跳到真最新（QA 333 / v1.4.4）：窗口化挂载下挂载底不等于真最新——重载最新页再贴底；
 *  用户从远古历史主动点击「回到底部」时传 animate=true，沿向下时间方向淡入滑落到底部，消除瞬移突兀感。 */
async function jumpToLatestChat(animate = false) {
  if (state.chatJumpingLatest || state.locateInProgress) return;
  state.chatJumpingLatest = true;
  try {
    state.follow.chat = true;
    await loadChatMessages(animate ? { skipResnap: true } : {});
    // 加载期间可能被定位接管：不再抢滚动条
    if (state.locateInProgress) return;
    const c = $("messages");
    if (!c) return;
    const reduced = window.matchMedia && window.matchMedia("(prefers-reduced-motion: reduce)").matches;
    if (!animate || reduced || c.clientHeight <= 0) {
      c.scrollTop = c.scrollHeight;
      if (typeof syncBottomBtn === "function") syncBottomBtn();
      return;
    }
    const prevAnchor = c.style.overflowAnchor;
    c.style.overflowAnchor = "none";
    const warmed = [];
    for (let cur = c.lastElementChild; cur && warmed.length < LOCATE_WARM_RADIUS; cur = cur.previousElementSibling) {
      if (cur.classList && cur.classList.contains("msg-row")) {
        cur.classList.add("locate-warm");
        warmed.push(cur);
      }
    }
    let aborted = false;
    const onUserScroll = () => { aborted = true; state.follow.chat = false; };
    c.addEventListener("wheel", onUserScroll, { passive: true });
    c.addEventListener("touchstart", onUserScroll, { passive: true });
    c.addEventListener("pointerdown", onUserScroll, { passive: true });
    try {
      const maxTop = Math.max(0, c.scrollHeight - c.clientHeight);
      const travel = Math.round(Math.min(c.clientHeight * 0.58, LOCATE_PORTAL_TRAVEL_SAME));
      const startTop = Math.max(0, maxTop - travel);
      c.scrollTop = startTop;
      const dist = maxTop - startTop;
      locatePlayPortalFade(c, 1, dist < 32);
      if (dist >= 2) {
        const dur = 300;
        const t0 = performance.now();
        let sPrev = 1;
        await new Promise((resolve) => {
          const step = (now) => {
            if (aborted || state.locateInProgress) { resolve(); return; }
            const u = Math.max(0, Math.min(1, (now - t0) / dur));
            const rem = 1 - u;
            const sCur = rem * rem * rem;
            const goal = Math.max(0, c.scrollHeight - c.clientHeight);
            const dy = goal - c.scrollTop;
            if (u >= 1 || dy <= 0.8) {
              c.scrollTop = goal;
              resolve();
              return;
            }
            const alpha = sPrev > 1e-6 ? Math.max(0, Math.min(1, 1 - sCur / sPrev)) : 1;
            sPrev = sCur;
            c.scrollTop += dy * alpha;
            requestAnimationFrame(step);
          };
          requestAnimationFrame(step);
        });
      } else {
        c.scrollTop = maxTop;
      }
    } finally {
      c.removeEventListener("wheel", onUserScroll);
      c.removeEventListener("touchstart", onUserScroll);
      c.removeEventListener("pointerdown", onUserScroll);
      for (const n of warmed) n.classList.remove("locate-warm");
      c.style.overflowAnchor = prevAnchor;
      if (!aborted && !state.locateInProgress && state.follow.chat) {
        c.scrollTop = c.scrollHeight;
      }
      if (typeof syncBottomBtn === "function") syncBottomBtn();
    }
  } finally {
    state.chatJumpingLatest = false;
  }
}

/* 聊天区滚动：接近顶部自动翻页；离底部够远时亮出「回到底部」。 */
$("messages").addEventListener("scroll", () => {
  const c = $("messages");
  // QA 362 / v1.4.5：最小化塌陷期（0×0 / 1×1，clientHeight<40）浏览器触发的假 scroll
  // 不得误触发上下翻页（loadOlderChat/loadNewerChat）或亮出「回到底部」按钮。
  if (isWindowMinimizedOrHidden() || c.offsetParent === null || c.clientHeight < 40 || c.scrollHeight <= 0) return;
  if (c.scrollTop < 120) loadOlderChat();
  // QA 333：接近挂载底边时向下翻页（与近顶翻页对称）；尾部已挂载完时
  // chatHasNewer 为 false，loadNewerChat 直接让行。
  if (c.scrollHeight - c.scrollTop - c.clientHeight < 120) loadNewerChat();
  syncBottomBtn();
});
$("btn-bottom").addEventListener("click", () => {
  // QA 333 / v1.4.4：尾部被裁时（chatHasNewer）挂载底不是真底，丝滑穿梭回真最新；
  // 否则现行平滑滚动到底。
  if (state.chatHasNewer) { jumpToLatestChat(true); return; }
  state.follow.chat = true;
  const c = $("messages");
  c.scrollTo({ top: c.scrollHeight, behavior: "smooth" });
});

/** 日期点列定位（复测 #2）：排在彩签条下方分段——起点按彩签条
 * 实测高度动态算（彩签有几行就让几行），高度封顶到输入框上沿；
 * 彩签条与日期点任一重画、窗口尺寸变化都要重对一次位置。 */
function layoutDateRail() {
  if (typeof window !== "undefined" && (window.__VIEWER_REQ__ || isWindowMinimizedOrHidden())) return;
  const rail = $("date-rail");
  const view = $("chat-view");
  if (!rail || !view) return;
  const ribbon = $("tag-ribbon");
  const ribbonH = ribbon ? ribbon.offsetHeight : 0;
  const top = 76 + (ribbonH ? ribbonH + 10 : 44);
  rail.style.top = `${top}px`;
  // QA 332：底缘须让出浮钮带——旧式固定留 96px 只够到输入框顶上 20px，
  // 按钮（现锚在输入框顶上 12px、带高 32px）正好卡在栏底缘里：40 天拉满
  // 时与按钮交叠 9×32，悬浮展开标签后 58×32。留量跟输入框实高走：
  // 输入框高 + 浮钮带 44px（钮高 32 + 间隙 12）+ 12px 裕量。
  const composer = $("composer");
  const composerH = composer && composer.offsetParent !== null ? composer.offsetHeight : 76;
  rail.style.maxHeight = `${Math.max(60, view.clientHeight - top - composerH - 56)}px`;
}

// QA 332：输入框长高/缩回时日期栏底缘跟着重算（按钮随输入框上移，栏底缘
// 不跟进又会伸进浮钮带）。ResizeObserver 只在高度真变时触发一次。
if (typeof ResizeObserver !== "undefined") {
  const _composerForRail = $("composer");
  if (_composerForRail) new ResizeObserver(() => layoutDateRail()).observe(_composerForRail);
}

/** 日期锚点栏：当前会话出现过的日期，常态小点、悬浮展开成签，
 * 点击滚到当天第一条消息。 */
/** QA 325：日期点列绘制（重建与按消息建共用）：按去重后的日期画点列按钮。 */
function paintDateRail(seen) {
  const rail = $("date-rail");
  if (!rail) return;
  rail.innerHTML = "";
  // QA 345：倒叙画点——最新日期在最上面、最旧在最下面；点按仍跳到
  // 当天第一条消息（mid 不变）。两条建栏路径（DOM 行 / 全量消息）
  // 都汇到此处，一处改即全覆盖。
  if (seen.size >= 2) {
    for (const { ts, mid } of [...seen.values()].reverse()) {
      const b = document.createElement("button");
      b.className = "rail-item";
      const dot = document.createElement("span");
      dot.className = "rail-dot";
      const label = document.createElement("span");
      label.className = "rail-label";
      label.textContent = fmtDay(ts);
      b.append(dot, label);
      b.addEventListener("click", () => {
        if (state.peerConvId) locateMessage(state.peerConvId, mid);
      });
      rail.appendChild(b);
    }
  }
  layoutDateRail();
}

let dateRailGen = 0;

function rebuildDateRailFromDom() {
  const rail = $("date-rail");
  if (!rail) return;
  const seen = new Map();
  for (const row of document.querySelectorAll("#messages .msg-row")) {
    const ts = Number(row.dataset.ts || 0);
    if (!ts) continue;
    const key = new Date(ts).toDateString();
    if (!seen.has(key)) seen.set(key, { ts, mid: row.dataset.mid });
  }
  paintDateRail(seen);
}

/** v1.4.1：按后端轻量自然日锚点建全历史日期点列（不再受窗口裁剪或 2000 条限制）。 */
async function rebuildDateRailFromServer(conversationId) {
  const rail = $("date-rail");
  const convId = conversationId || state.peerConvId;
  if (!rail || !convId) return;
  const myGen = ++dateRailGen;
  try {
    const anchors = await invoke("list_conversation_day_anchors", { conversationId: convId });
    if (myGen !== dateRailGen || convId !== state.peerConvId) return;
    if (!Array.isArray(anchors)) { rebuildDateRailFromDom(); return; }
    const seen = new Map();
    for (const a of anchors) {
      const ts = Number(a.ts || 0);
      if (!ts || !a.mid) continue;
      const key = new Date(ts).toDateString();
      if (!seen.has(key)) seen.set(key, { ts, mid: a.mid });
    }
    paintDateRail(seen);
  } catch (_) {
    if (myGen === dateRailGen && convId === state.peerConvId) rebuildDateRailFromDom();
  }
}

function rebuildDateRail() {
  if (state.peerConvId) {
    rebuildDateRailFromServer(state.peerConvId);
  } else {
    rebuildDateRailFromDom();
  }
}
window.addEventListener("resize", () => layoutDateRail());

/** 置顶钮的已置顶态绘制（与收藏同口径：文案 + 强调色，CSS .marked）。 */
function paintPinBtn(b, on) {
  b.classList.toggle("marked", !!on);
  b.textContent = on ? I18N.t("tag.pinned") : I18N.t("tag.pin");
}

/** 同步全部置顶 id 集（按钮态/菜单文案据此画，不按会话过滤）。 */
async function refreshPinIds() {
  try {
    const pins = await invoke("list_marked", { kind: "pin" });
    state.pinIds = new Set(pins.map((m) => m.id));
    return pins;
  } catch (_) { return null; }
}

/** 当前视图对应的置顶上下文（会话 + 栏/列表元素）。
 * ⑲ 定案：置顶的写入与单条状态读取一直是全局的（message_marks +
 * pinIds，显示「已置顶」没问题），但置顶栏/置顶列表此前只按设备会话
 * 过滤、且只存在于聊天页——在 AI 页置顶的消息在任何列表里都看不到，
 * 重启也不会恢复（结构性分叉，非数据丢失）。修法：两个视图各一份
 * 置顶栏/列表，各收录本会话的置顶。 */
function pinCtx() {
  return state.view === "ai"
    ? { conv: state.aiConvId, bar: $("ai-pin-bar"), list: $("ai-pin-list") }
    : { conv: state.peerConvId, bar: $("pin-bar"), list: $("pin-list") };
}

async function refreshPinBar() {
  try {
    const pins = await refreshPinIds();
    if (!pins) return;
    renderPinBar(pins, state.peerConvId, $("pin-bar"));
    renderPinBar(pins, state.aiConvId, $("ai-pin-bar"));
    const ctx = pinCtx();
    state.pins = pins.filter((m) => m.conversation_id === ctx.conv);
    if (!state.pins.length) closePinList();
  } catch (_) { /* 忽略 */ }
}

function renderPinBar(pins, convId, bar) {
  if (!bar) return;
  const mine = pins.filter((m) => m.conversation_id === convId);
  if (!mine.length) { bar.classList.add("hidden"); return; }
  bar.classList.remove("hidden");
  // 1 条：保持现行文案与点击直跳；≥2 条：文案提示可多选，点击先弹列表
  bar.innerHTML = mine.length === 1
    ? `${iconUse("i-pin", "ico ico-14")}<span>${I18N.t("tag.pinned2", { v: esc(msgSummary(mine[0], 40)) })}</span>`
    : `${iconUse("i-pin", "ico ico-14")}<span>${I18N.t("tag.pinnedMessages", { length: mine.length })} ${I18N.t("common.itemsClickToSelect")}</span>`;
  bar.onclick = () => {
    state.pins = mine;
    if (mine.length === 1) locateMessage(mine[0].conversation_id, mine[0].id);
    else togglePinList();
  };
  // ㉖ 单条时置顶栏本身就是那条置顶的条目：右键同样可取消置顶；
  // 多条时右键先展开列表，再在条目上操作
  bar.oncontextmenu = (e) => {
    e.preventDefault();
    if (mine.length === 1) openUnpinMenu(mine[0], e.clientX, e.clientY);
    else { state.pins = mine; openPinList(); }
  };
}

// ---------- 弹出菜单统一定位（v1.0.3 验后 #2） ----------
// 旧实现按写死数字猜菜单尺寸（高 240/160/120、宽 190），项数一多就
// 溢出窗口底边、末项被切（用户截图实证：底部文件消息 7 项菜单约
// 290px > 猜的 240px）。统一改为实测：菜单内容填充完毕后调用，
// 先以 visibility:hidden 显示量出真实宽高，再把左上角钳进视口
// （四边留 4px）；下方放不下自然贴底上移，右侧同理。
function placeMenuAt(menu, x, y) {
  menu.style.visibility = "hidden";
  menu.classList.remove("hidden");
  // QA 343：量自然宽——菜单若已贴在右缘，offsetWidth 会被视口剩余宽
  // 夹住（比内容窄），文案变长后重定位仍量不到自然宽；先把 left/top
  // 归零再量，可用量即内容自然宽，定位时再按自然宽钳回视口内。
  menu.style.left = "0px";
  menu.style.top = "0px";
  const w = menu.offsetWidth, h = menu.offsetHeight;
  menu.style.left = Math.max(4, Math.min(x, window.innerWidth - w - 4)) + "px";
  menu.style.top = Math.max(4, Math.min(y, window.innerHeight - h - 4)) + "px";
  menu.style.visibility = "";
}
// 锚点弹出层（彩签层/改名层/置顶列表/彩签悬停列表）收尾钳位：
// 调用方先按锚点设好 top/left 并显示，本函数按实测矩形把探出视口
// 的部分往回挪。矩形差值与 offsetTop/offsetLeft 同为像素偏移，
// 与 offsetParent 无关，可直接相加。
function clampPopIntoView(el) {
  const r = el.getBoundingClientRect();
  let dy = 0, dx = 0;
  if (r.bottom > window.innerHeight - 4) dy = window.innerHeight - 4 - r.bottom;
  if (r.top + dy < 4) dy = 4 - r.top;
  if (r.right > window.innerWidth - 4) dx = window.innerWidth - 4 - r.right;
  if (r.left + dx < 4) dx = 4 - r.left;
  if (dy) el.style.top = (el.offsetTop + dy) + "px";
  if (dx) el.style.left = (el.offsetLeft + dx) + "px";
}

/** ㉖ 取消置顶菜单（置顶列表条目/单条置顶栏共用）：点「取消置顶」先
 * 弹确认，确认才真取消；取消/关弹窗保持置顶不动。 */
function openUnpinMenu(m, x, y) {
  const menu = $("file-menu");
  menu.innerHTML = "";
  const b = document.createElement("button");
  b.textContent = I18N.t("tag.unpin");
  b.addEventListener("click", async () => {
    menu.classList.add("hidden");
    const ok = await showConfirm(I18N.t("tag.unpinThisMessage"), I18N.t("tag.unpin"));
    if (!ok) return;
    await toggleMark(m.id, "pin");
    // 列表开着时按最新置顶集重渲染（refreshPinBar 已在无置顶时关列表）
    if (pinListOpen) {
      if (state.pins && state.pins.length) openPinList();
      else closePinList();
    }
  });
  menu.appendChild(b);
  placeMenuAt(menu, x, y);
}

// ---------- 置顶消息列表（≥2 条时点置顶栏弹出，点哪条跳哪条） ----------
let pinListOpen = false;
function togglePinList() { pinListOpen ? closePinList() : openPinList(); }
function openPinList() {
  const { list, bar } = pinCtx();
  if (!list || !bar) return;
  list.innerHTML = "";
  const head = document.createElement("div");
  head.className = "rl-head";
  head.innerHTML = `<b>${I18N.t("tag.pinnedMessages", { length: state.pins.length })} ${I18N.t("common.items")}</b>`;
  list.appendChild(head);
  for (const m of state.pins) {
    const item = document.createElement("div");
    item.className = "rl-item";
    const main = msgSummary(m, 80);
    item.innerHTML = `<div class="rl-note">${esc(main)}</div><div class="rl-sub">${fmtDay(m.created_at)} ${fmtTime(m.created_at)}</div>`;
    item.title = main;
    // 回跳复用 locateMessage：目标不在已加载首屏时它会整段加载兜底定位
    item.addEventListener("click", () => { closePinList(); locateMessage(m.conversation_id, m.id); });
    // ㉖ 右键就地取消置顶（带二次确认）
    item.addEventListener("contextmenu", (e) => { e.preventDefault(); e.stopPropagation(); openUnpinMenu(m, e.clientX, e.clientY); });
    list.appendChild(item);
  }
  list.style.top = (bar.offsetTop + bar.offsetHeight + 4) + "px";
  list.classList.remove("hidden");
  clampPopIntoView(list); // v1.0.3 #2：矮窗口下实测钳位防探底（高度另有 46vh 上限）
  pinListOpen = true;
}
function closePinList() {
  pinListOpen = false;
  for (const id of ["pin-list", "ai-pin-list"]) {
    const list = $(id);
    if (list) list.classList.add("hidden");
  }
}
document.addEventListener("mousedown", (e) => {
  if (!pinListOpen) return;
  const { list, bar } = pinCtx();
  if (list && bar && !list.contains(e.target) && !bar.contains(e.target)) closePinList();
});
document.addEventListener("keydown", (e) => { if (e.key === "Escape") closePinList(); });

function setReply(m) {
  if (!isViewingConnectedPeer() || (m && m.conversation_id && m.conversation_id !== state.connectedConvId)) {
    showToast(I18N.t(state.connected ? "conn.cannotSendToInactivePeer" : "conn.notConnectedYouCanOnlyViewHistory"));
    return;
  }
  state.replyTo = m.id;
  const bar = $("reply-bar");
  bar.classList.remove("hidden");
  bar.innerHTML = `<span>${I18N.t("chat.quote2", { v: esc(msgSummary(m, 50)) })}</span><button class="btn small-btn" id="reply-cancel">${I18N.t("common.cancel")}</button>`;
  $("reply-cancel").addEventListener("click", () => {
    state.replyTo = null;
    bar.classList.add("hidden");
  });
  $("input").focus();
}

// ---------- 代码/长文本识别：自动转成对应后缀的文档发送 ----------
let docSuggestion = null; // {name, kind: "code" | "long"}
let docDismissed = false; // 用户对当前内容选择了「仍按文本发送」

const FENCE_EXT = { rust: "rs", rs: "rs", python: "py", py: "py", javascript: "js", js: "js", typescript: "ts", ts: "ts", go: "go", java: "java", c: "c", cpp: "cpp", "c++": "cpp", json: "json", html: "html", css: "css", markdown: "md", md: "md", shell: "sh", bash: "sh", sh: "sh", text: "txt", txt: "txt", sql: "sql", magicapi: "ms", magic: "ms", magicscript: "ms", ms: "ms", csharp: "cs", "c#": "cs", cs: "cs" };

/** 识别输入内容是否应转文档：围栏代码块 / 全文强特征打分 / 超长
 * 纯文本。返回 {name, kind} 或 null。
 * 语言判定自 v2.6.6（#5）起走 classify.js 的全文权重打分（旧版只
 * 看头几行的特征表把 Java 判成 Python，用户实报）：打分有置信
 * 门槛，判不准就退纯文本——长文走长文.txt，短的按普通文字发。 */
function detectDocument(text) {
  const t = text.trim();
  if (t.length < 60) return null;
  const fence = t.match(/^```([a-zA-Z0-9+#-]*)\s*\n/);
  if (fence) {
    const ext = FENCE_EXT[(fence[1] || "txt").toLowerCase()] || "txt";
    return { name: I18N.t("common.codeSnippet") + ext, kind: "code" };
  }
  if (window.Classify) {
    const r = Classify.classifyText(text);
    if (r.confident) return { name: I18N.t("common.codeSnippet") + r.ext, kind: "code" };
  } else if (!window.__classifyWarned) {
    window.__classifyWarned = 1;
    console.warn("classify.js 未加载，语言识别降级为长文.txt");
  }
  if (t.length > 1000) return { name: I18N.t("common.longTextTxt"), kind: "long" };
  return null;
}

let docBarTimer = 0;
function updateDocBar() {
  // 粘贴/输入事件高频触发：实际检测合并到 120ms 尾沿，主线程不被
  // 逐键检测堵住（#8：发送点击永远有响应）。
  if (docBarTimer) return;
  docBarTimer = setTimeout(() => { docBarTimer = 0; updateDocBarNow(); }, 120);
}
function updateDocBarNow() {
  docSuggestion = docDismissed ? null : detectDocument($("input").value);
  if (docSuggestion && isViewingConnectedPeer()) {
    $("doc-bar-text").textContent = docSuggestion.kind === "code"
      ? I18N.t("file.codeDetectedItWillBeSentAsAFile", { name: docSuggestion.name })
      : I18N.t("file.contentIsLongItWillBeSentAsADocument", { name: docSuggestion.name });
    $("doc-bar").classList.remove("hidden");
  } else {
    $("doc-bar").classList.add("hidden");
  }
}
$("doc-bar-cancel").addEventListener("click", () => { docDismissed = true; updateDocBar(); });
// 粘贴格式优先级（重要）：Excel 等复制时剪贴板同时带文字与图片两种格式，
// 必须优先取文字——粘进来就是文字，不超限直接按文字发送，绝不能变成图片；
// 将来做图片粘贴时，图片分支也只处理剪贴板里没有文字的纯图片（如截图）。
$("input").addEventListener("paste", () => { if (isViewingConnectedPeer()) setTimeout(updateDocBar, 0); });

// ---------- 待发文件队列（多文件批量发送，用户 2026-11-20 定版） ----------
// 附件按钮多选、输入框粘贴文件、拖放文件三个入口都汇入这条队列；
// 点发送时按顺序逐个传（每个文件一条文件消息、各自进度），单个失败
// 提示并跳过、不堵住后面。发送前可在附件条逐个移除、也可一键清空。
/** 待发队列里的图片数（按扩展名判定，与查看器/图片组共用同一口径）。 */
function pendingImageCount() {
  return state.pendingFiles.filter((f) => isImageExt(fileExt(f.name))).length;
}

function renderAttachBar() {
  const bar = $("attach-bar");
  const list = $("attach-list");
  list.innerHTML = "";
  for (const f of state.pendingFiles) {
    const chip = document.createElement("span");
    chip.className = "attach-chip";
    const label = document.createElement("span");
    label.className = "attach-name";
    label.textContent = `${f.name} · ${fmtSize(f.size)}`;
    label.title = f.path;
    const x = document.createElement("button");
    x.className = "attach-x";
    x.textContent = "×";
    x.title = I18N.t("common.remove");
    x.addEventListener("click", () => {
      state.pendingFiles = state.pendingFiles.filter((q) => q.path !== f.path);
      renderAttachBar();
    });
    chip.appendChild(label);
    chip.appendChild(x);
    list.appendChild(chip);
  }
  // 图片组开关：队列里图片超过 3 张才出现（定版口径），默认开启；
  // 用户手动改过就尊重其选择，直到队列清空才复位默认。
  const grow = $("attach-group-row");
  const nImg = pendingImageCount();
  if (!state.pendingFiles.length) state.attachGroupTouched = false;
  if (nImg > 3) {
    if (grow.classList.contains("hidden") && !state.attachGroupTouched) {
      $("attach-group-toggle").checked = true;
    }
    $("attach-group-label").textContent = I18N.t("file.sendImagesAsOneGroup", { nImg: nImg });
    grow.classList.remove("hidden");
  } else {
    grow.classList.add("hidden");
  }
  $("attach-count").textContent = state.pendingFiles.length ? I18N.t("file.filesQueuedToSend", { length: state.pendingFiles.length }) : "";
  bar.classList.toggle("hidden", state.pendingFiles.length === 0 || !isViewingConnectedPeer());
}
$("attach-group-toggle").addEventListener("change", () => { state.attachGroupTouched = true; });
$("attach-clear").addEventListener("click", () => {
  state.pendingFiles = [];
  renderAttachBar();
});

/** 把一批路径逐个校验入队（不存在/不是文件 → 提示并跳过，不连累其余）；
 * 同路径重复添加自动去重。返回实际入队数量。 */
async function stageFilePaths(paths) {
  let added = 0;
  for (const path of paths || []) {
    if (!path || state.pendingFiles.some((q) => q.path === path)) continue;
    try {
      const info = await invoke("file_attach_info", { path });
      state.pendingFiles.push({ path, name: info.name, size: info.size });
      added++;
    } catch (err) {
      const base = String(path).split(/[\\/]/).pop() || path;
      showToast(I18N.t("common.couldNotAdd", { base: base, err: humanizeWsaError(err) }));
    }
  }
  if (added) renderAttachBar();
  return added;
}

/** 粘贴的图片位图落盘入队（截图粘贴的老路径，行为与旧版一致）。 */
async function stagePastedImageFile(file) {
  try {
    const buf = await file.arrayBuffer();
    const bytes = new Uint8Array(buf);
    let bin = "";
    for (let i = 0; i < bytes.length; i += 0x8000) {
      bin += String.fromCharCode.apply(null, bytes.subarray(i, i + 0x8000));
    }
    const ext = (file.type.split("/")[1] || "png").replace("jpeg", "jpg");
    const path = await invoke("stage_pasted_image", { dataBase64: btoa(bin), ext });
    state.pendingFiles.push({ path, name: I18N.t("file.pastedImage", { ext: ext }), size: file.size });
    renderAttachBar();
  } catch (err) { showToast(I18N.t("file.failedToPasteImage") + err); }
}

// 粘贴分流（定版规则，2026-11-18 + 2026-11-20 合并）：
// ①剪贴板带普通文字 → 文字优先，永远按文字粘（Excel 等场景），不处理；
// ②带文件对象 → 文件优先：向系统剪贴板要真实路径（文件管理器里复制
//   的文件），逐个入待发队列，绝不把文件路径当文字粘进输入框；
// ③没有文件对象路径但剪贴板里有图片位图 → 截图粘贴，落盘入队：
//   先试 DataTransfer 的图片项，拿不到再向后端直读系统剪贴板图像
//   （v1.0.1 回落，Windows 截图在 WebView2 里只有这条路通）；
// ④其余（平台读不到文件列表/虚拟文件）→ 诚实提示，不粘任何东西。
// 注意：文件对象在各 WebView 的 DataTransfer 里暴露程度不一（WebKitGTK
// 对 uri-list 剪贴板甚至既不给 text 也不给 files），故分流的权威来源是
// 后端读到的系统剪贴板文件列表；同步先 preventDefault 掐掉默认粘贴
// （防 uri 文本被塞进输入框），再异步定性。文字若长得纯像路径列表，
// 也先拦下核对：剪贴板真有文件对象才按文件走，否则按文字粘回。
function insertTextAtCursor(text) {
  const ta = $("input");
  const s = ta.selectionStart ?? ta.value.length;
  const e2 = ta.selectionEnd ?? ta.value.length;
  ta.value = ta.value.slice(0, s) + text + ta.value.slice(e2);
  ta.selectionStart = ta.selectionEnd = s + text.length;
  ta.dispatchEvent(new Event("input", { bubbles: true }));
  autoGrow(ta);
}
/** 草稿总量闸值：点发送时草稿超过这个字数，整体转成一个文件
 * 发送（文字路径要全文落库 + 渲染巨气泡，两头都是冻死源）。
 * 注意只是「发送瞬间」的闸——输入过程中不做任何转换（#4 定版，
 * 见下方粘贴处理）。 */
const PASTE_FILE_THRESHOLD = 100000;

/** 发送瞬间把整份草稿转成一个文件入队：采样分类 → 后端落盘 →
 * 进待发队列。只在 sendCurrent 里调用（#4 定版：转换时机=点击
 * 发送那一刻，按草稿总量整体判定，分批输入的内容合并成一份）。 */
async function stageHugeTextAsFile(text) {
  const det = detectDocument(text.slice(0, 20000));
  const name = det ? det.name : I18N.t("common.longTextTxt");
  try {
    const path = await invoke("stage_text_document", { name, content: text });
    const added = await stageFilePaths([path]);
    if (!added) throw new Error(I18N.t("file.failedToQueueTheFile"));
    showToast(I18N.t("file.contentIsTooLongCharactersAndHasBeenConvertedToTheFileForSending", { v: text.length.toLocaleString(), name: name }));
    return true;
  } catch (err) {
    showToast(I18N.t("file.contentIsTooLongFailedToConvertToAFile") + err);
    return false;
  }
}

$("input").addEventListener("paste", async (e) => {
  if (!isViewingConnectedPeer()) {
    e.preventDefault();
    showToast(I18N.t(state.connected ? "conn.cannotSendToInactivePeer" : "conn.notConnectedYouCanOnlyViewHistory"));
    return;
  }
  const cd = e.clipboardData;
  if (!cd) return;
  const text = cd.getData("text/plain") || "";
  // #4 草稿整体化（v2.6.6，用户定版）：粘贴一律以文字形态进输入
  // 框累积——不管分几批、每批多大，输入过程中绝不做任何转文件
  // 动作（旧版单批超限即单独转文件，把一份草稿拆成两半，用户实
  // 报）。是否转文件、何种后缀，只在点发送的那一刻按草稿总量
  // 整体判定（sendCurrent 的闸）。防冻靠既有机制兜底：autoGrow
  // 对长内容跳过测量、识别打分有采样上限、草稿不存超限内容。
  const lines = text.split(/\r?\n/).map((s) => s.trim()).filter(Boolean);
  const pathListOnly = lines.length > 0
    && lines.every((l) => /^([a-zA-Z]:[\\/]|\\\\|\/)/.test(l));
  if (text.trim() && !pathListOnly) return; // 普通文字：原样粘贴
  const fileItems = Array.from(cd.items || []).filter((i) => i.kind === "file");
  // 无文字（或纯路径样文字）一律先同步拦下默认粘贴，再异步定性：
  // DataTransfer 对文件对象的暴露各引擎不一（WebKitGTK 对 uri-list
  // 剪贴板甚至什么都不给），权威来源是后端读到的系统剪贴板。
  e.preventDefault();
  let paths = null;
  try { paths = await invoke("clipboard_file_list"); } catch (_) { paths = null; }
  if (paths && paths.length) { await stageFilePaths(paths); return; }
  if (pathListOnly) { insertTextAtCursor(text); return; } // 只是像路径的文字
  const img = fileItems.find((i) => i.type.startsWith("image/"));
  if (img) {
    const f = img.getAsFile();
    if (f) { await stagePastedImageFile(f); return; }
  }
  // ③的回落（v1.0.1）：WebView 没把剪贴板图片交出来时，向后端要系统
  // 剪贴板里的原始图像。Windows 截图（Win+Shift+S）在 WebView2 的
  // DataTransfer 里只有一个取不到数据的 file 占位，getAsFile 拿不到
  // 图，旧版走到这里就直接报「未能读取」——但截图在剪贴板里是位图
  // 数据、本就没有文件形态，只有后端直读剪贴板这条路能拿到。
  // 文件路线与图像路线都确实没有，才落到下面的提示。
  try {
    const staged = await invoke("clipboard_take_image");
    if (staged && staged.path) {
      state.pendingFiles.push({
        path: staged.path,
        name: staged.path.split(/[\\/]/).pop() || I18N.t("file.pastedImagePng"),
        size: staged.size,
      });
      renderAttachBar();
      return;
    }
  } catch (_) { /* 回落失败不单独报错，与下方统一提示合并 */ }
  if (fileItems.length || (cd.files && cd.files.length)) {
    showToast(paths === null ? I18N.t("file.pastingFilesIsNotSupportedOnThisSystemYetUseTheAttachmentButton") : I18N.t("file.couldNotReadThePastedFileItWasIgnored"));
  }
});

async function sendCurrent() {
  const raw = $("input").value;
  let text = raw.trim();
  if (!text && !state.pendingFiles.length) return;
  // v1.5.3 跨会话硬锁：已连接设备 A 却打开了设备 B 的历史会话时，
  // 绝不允许把消息/文件/文档发给 A（后端也同口径校验 conversationId）。
  if (!isViewingConnectedPeer()) {
    showToast(I18N.t(state.connected ? "conn.cannotSendToInactivePeer" : "conn.notConnectedYouCanOnlyViewHistory"));
    return;
  }
  const targetConvId = state.peerConvId;
  // #2 发送侧同闸（v2.6.5）：不管内容是怎么进输入框的，超限一律先转
  // 文件入队、再走文件队列发送——文字发送路径要全文分类、落库后还要
  // 渲染成巨气泡，30 万行级两头都是冻死源。转文件后 text 清空，下方
  // 文件队列流程接管。
  if (raw.length > PASTE_FILE_THRESHOLD) {
    // 转文件成功后才清输入框（第三方评审采纳）：先清后转一旦失败，
    // 输入框与草稿都已清空、文件又没入队，内容会静默丢失。失败时
    // 输入框原样保留，用户可改走选文件等方式重试。
    const ok = await stageHugeTextAsFile(raw);
    if (!ok) return;
    $("input").value = ""; autoGrow($("input"));
    docDismissed = false;
    updateDocBar();
    invoke("save_draft", { conversationId: targetConvId, text: "" }).catch(() => {});
    text = "";
    if (!state.pendingFiles.length) return;
  }
  // 滚动定版：本人点发送 = 主动回到当前，立即贴底并恢复跟随
  state.follow.chat = true;
  // 待发文件队列先逐个发（文件气泡由后端事件回推，与选文件发送一致；
  // 每个文件一条消息、各自进度；单个失败提示并跳过、不堵住后面）
  if (state.pendingFiles.length) {
    const queue = state.pendingFiles;
    if (!isViewingConnectedPeer()) {
      // 未连接或已切会话时保留队列，只提示不清空
      showToast(I18N.t(state.connected ? "conn.cannotSendToInactivePeer" : "conn.noDeviceConnectedTheFileWasNotSent"));
    } else {
      // 图片组（v2.6.0 定版）：队列里图片超过 3 张且合并开关开着时，
      // 图片子集整体走一组发送（保持相对顺序，在第一张图片的位置
      // 整组发出）；其余文件仍逐个发。开关状态要在清队列前读。
      const groupOn = pendingImageCount() > 3 && $("attach-group-toggle").checked;
      state.pendingFiles = [];
      renderAttachBar();
      let groupSent = false;
      // #8：普通文件攒批整批交给后端（send_files_batch）——后端先把
      // 整批落库上屏、未轮到的标「排队」，再逐个真传；图片组在队列
      // 中的位置语义不变：攒批在组位置前后各 flush 一次。
      let batch = [];
      const flushBatch = async () => {
        if (!batch.length) return;
        const paths = batch;
        batch = [];
        try {
          const fails = await invoke("send_files_batch", { paths, conversationId: targetConvId });
          for (const msg of fails || []) showToast(msg);
        } catch (e) { showToast(I18N.t("file.failedToSendTheFile", { e: humanizeWsaError(e) })); }
      };
      for (const f of queue) {
        if (groupOn && isImageExt(fileExt(f.name))) {
          if (groupSent) continue;
          groupSent = true;
          await flushBatch();
          const paths = queue.filter((q) => isImageExt(fileExt(q.name))).map((q) => q.path);
          try { await invoke("send_image_group", { paths, conversationId: targetConvId }); }
          catch (e) { showToast(I18N.t("file.failedToSendTheImageGroup", { e: humanizeWsaError(e) })); }
          continue;
        }
        batch.push(f.path);
      }
      await flushBatch();
    }
    if (!text) {
      $("input").value = ""; autoGrow($("input"));
      docDismissed = false;
      updateDocBar();
      return;
    }
  }
  // @AI 路由：这条消息是问 AI 的，不发给对方；问答经事件回推落到当前聊天里
  if (pendingAiRoute && text) {
    if (!(await aiReadyOrRemind())) return;
    if (chatAiBusy) { showToast(I18N.t("ai.aiIsStillAnsweringThePreviousQuestionPleaseWait")); return; }
    const src = pendingAiRoute;
    pendingAiRoute = null;
    $("ai-route-bar").classList.add("hidden");
    $("input").value = ""; autoGrow($("input"));
    docDismissed = false;
    updateDocBar();
    invoke("save_draft", { conversationId: targetConvId, text: "" }).catch(() => {});
    chatAiBusy = true;
    // ④ 发出即挂等待气泡：回答经事件回推落库前界面必须有动静，
    // 否则走对方转发时十几秒空白像卡死。路由决定等待文案。
    const waitRow = appendChatAiWaiting(src === "peer" || (src === "default" && aiRouteIsPeer()), { bindNext: true });
    try {
      await invoke("chat_ask_ai", { conversationId: targetConvId, source: src, text, thinking: currentThinking() });
    } catch (e) {
      showToast(I18N.t("ai.failedToAskAi2") + e);
    } finally { waitRow.remove(); delete state.aiWaitRows["messages"]; chatAiBusy = false; }
    return;
  }
  if (docBarTimer) { clearTimeout(docBarTimer); docBarTimer = 0; updateDocBarNow(); }
  const asDoc = docSuggestion;
  const replyTo = state.replyTo;
  $("input").value = ""; autoGrow($("input"));
  docDismissed = false;
  updateDocBar();
  state.replyTo = null;
  $("reply-bar").classList.add("hidden");
  invoke("save_draft", { conversationId: targetConvId, text: "" }).catch(() => {});
  try {
    if (asDoc) {
      // 转文档发送：文件气泡由后端事件回推，与选文件发送一致
      await invoke("send_document", { name: asDoc.name, content: raw, conversationId: targetConvId });
      ringPulse("me");
    } else {
      const m = await invoke("send_text", { text, replyTo, conversationId: targetConvId });
      ringPulse("me");
      if (m && m.conversation_id === state.peerConvId) {
        appendMessage($("messages"), m, state.renderedChat, {});
      }
    }
  } catch (e) {
    showToast(I18N.t("file.failedToSend2") + e);
  }
}

$("btn-send").addEventListener("click", sendCurrent);
$("input").addEventListener("keydown", (e) => {
  if (e.isComposing || e.keyCode === 229) return; // 输入法组字回车不发送（与 AI 页对齐，⑦）
  handleComposerKey(e, $("input"), sendCurrent);
});
let typingTimer = null, draftTimer = null;
/** 切离当前活跃会话前，落盘未防抖完成的草稿并清掉正在输入状态，防止草稿串写入新会话。 */
function flushPeerDraft(convId) {
  if (typingTimer) {
    clearTimeout(typingTimer);
    typingTimer = null;
    if (convId && state.connected && convId === state.connectedConvId) {
      invoke("send_typing", { typing: false, conversationId: convId }).catch(() => {});
    }
  }
  if (draftTimer) {
    clearTimeout(draftTimer);
    draftTimer = null;
    if (convId && state.connected && convId === state.connectedConvId) {
      const val = $("input").value;
      if (val.length <= PASTE_FILE_THRESHOLD) {
        invoke("save_draft", { conversationId: convId, text: val }).catch(() => {});
      }
    }
  }
}
$("input").addEventListener("input", () => {
  if (!isViewingConnectedPeer()) return;
  const convId = state.peerConvId;
  updateDocBar();
  invoke("send_typing", { typing: true, conversationId: convId }).catch(() => {});
  clearTimeout(typingTimer);
  typingTimer = setTimeout(() => {
    typingTimer = null;
    invoke("send_typing", { typing: false, conversationId: convId }).catch(() => {});
  }, 1500);
  clearTimeout(draftTimer);
  draftTimer = setTimeout(() => {
    draftTimer = null;
    // #2：超大内容不存草稿（每次输入都整篇搬运过 IPC 本身就是负担，
    // 且超限内容发送时一律转文件、草稿恢复也没有意义）
    if (!convId || state.peerConvId !== convId || $("input").value.length > PASTE_FILE_THRESHOLD) return;
    invoke("save_draft", { conversationId: convId, text: $("input").value }).catch(() => {});
  }, 400);
});

$("btn-file").addEventListener("click", async () => {
  if (!isViewingConnectedPeer()) {
    showToast(I18N.t(state.connected ? "conn.cannotSendToInactivePeer" : "conn.noDeviceConnectedTheFileWasNotSent"));
    return;
  }
  // #17 防重入：选择器开着时连点不叠开第二个（叠开时后一个结果会
  // 把前一个吞掉，表现为「选了没入队」）。
  if (state.pickingFiles) return;
  state.pickingFiles = true;
  try {
    // 多选入待发队列（与粘贴/拖放同一条队列，点发送键统一逐个发）
    const picked = await window.__TAURI__.dialog.open({ multiple: true, directory: false });
    if (!picked) return;
    const paths = Array.isArray(picked) ? picked : [picked];
    const added = await stageFilePaths(paths);
    // 选了却一个都没新增必须明示原因，不许静默（多半是已在队列里）
    if (paths.length && added === 0) showToast(I18N.t("file.theSelectedFileIsAlreadyInTheSendQueue"));
    $("input").focus();
  } catch (e) { showToast(I18N.t("file.failedToSelectAFile") + e); }
  finally { state.pickingFiles = false; }
});

$("btn-disconnect").addEventListener("click", async () => {
  // 连接进行中点断开要连带作废连接令牌（评审补强）：只调 disconnect
  // 时无会话可断、令牌不失效，进行中的尝试可能随后接管成已连接
  await invoke("cancel_connect").catch(() => {});
  await invoke("disconnect");
  $("reconnect-banner").classList.add("hidden");
});
// 重连横幅的「停止重连」：走断开命令——无会话时后端同样会作废
// 重连代号并清目标（见 services disconnect 的无会话分支）。
$("reconnect-stop").addEventListener("click", async () => {
  await invoke("disconnect");
  $("reconnect-banner").classList.add("hidden");
});
$("btn-connected-disconnect").addEventListener("click", async () => { await invoke("disconnect"); $("reconnect-banner").classList.add("hidden"); });
$("btn-goto-chat").addEventListener("click", () => goChat());

// ---------- 连接（蓝牙） ----------
// 传输选择（仅开发者模式可用，存设置键 bt_transport）：
// "classic" 经典蓝牙 / "ble" BLE / "simpleble" SimpleBLE（第三套实现，实验）。
// 普通模式连接页不出现选择，固定走经典蓝牙（用户 2026-11-18 定版）；
// 非 Windows 没有经典通道（classic_available 为假）时一律回落 BLE。
// SimpleBLE 未编译进当前版本时，后端会如实回落经典蓝牙并在状态文案里写明。
let btTransport = "classic"; // 开发者模式里选定的传输（启动时从设置读回）
let btClassicAvailable = false;
let btStateLoaded = false;

function syncTransportSeg() {
  $("seg-classic").classList.toggle("active", btTransport === "classic");
  $("seg-ble").classList.toggle("active", btTransport === "ble");
  $("seg-simpleble").classList.toggle("active", btTransport === "simpleble");
  $("seg-classic").disabled = !btClassicAvailable;
}

/** 本次扫描/连接实际用的传输：开发者模式选了 SimpleBLE 就直传（后端负责未编译回落）；
 * 经典不可用时恒 BLE；普通模式恒经典；开发者模式用所选。 */
function effectiveTransport() {
  if (state.devMode && btTransport === "simpleble") return "simpleble";
  if (!btClassicAvailable) return "ble";
  return state.devMode ? btTransport : "classic";
}

async function switchTransport(t) {
  if (t === btTransport) { syncTransportSeg(); return; }
  btTransport = t;
  syncTransportSeg();
  invoke("set_bt_transport", { transport: t }).catch(() => {});
  refreshBtState();
  // 正在扫描时切换通道：停掉旧扫描、用新通道重扫
  if (scanning) {
    await invoke("bt_stop_scan").catch(() => {});
    try {
      await invoke("bt_start_scan", { transport: effectiveTransport() });
    } catch (e) {
      scanning = false;
      setScanningUI();
      $("connect-error").textContent = humanizeWsaError(e);
    }
  }
}
$("seg-classic").addEventListener("click", () => switchTransport("classic"));
$("seg-ble").addEventListener("click", () => switchTransport("ble"));
$("seg-simpleble").addEventListener("click", () => switchTransport("simpleble"));

/** 传输的中文名（设备行副行、已连接卡、上次连接卡共用）。 */
function transportName(t) {
  return t === "classic" ? I18N.t("conn.classicBluetooth") : t === "simpleble" ? "SimpleBLE" : t === "lan" ? I18N.t("common.lan") : "BLE";
}

let lastBtState = null;

/** 顶部状态胶囊：已连接 > 扫描中 > 生效传输的服务状态（短文案，详状看右侧状态卡）。 */
function updateCapsule() {
  const dot = $("capsule-dot");
  const txt = $("capsule-text");
  if (state.connected) {
    dot.className = "status-dot on";
    txt.textContent = I18N.t("conn.connectedTo", { v: state.peerName || "" }).trim();
    return;
  }
  if (scanning) {
    dot.className = "status-dot on";
    txt.textContent = I18N.t("conn.scanning");
    return;
  }
  const s = lastBtState;
  if (!s) {
    dot.className = "status-dot";
    txt.textContent = I18N.t("conn.detectingBluetooth");
    return;
  }
  const t = effectiveTransport();
  if (t === "classic") {
    if (s.classic_serving) { dot.className = "status-dot on"; txt.textContent = I18N.t("conn.classicBluetoothOnServiceRunning"); }
    else if (!s.classic_available) { dot.className = "status-dot off"; txt.textContent = I18N.t("conn.classicBluetoothUnavailable"); }
    else if (String(s.classic_message).includes("服务启动失败") || String(s.classic_message).includes("服务未能启动")) { dot.className = "status-dot warn"; txt.textContent = I18N.t("conn.failedToStartTheClassicBluetoothService"); }
    else { dot.className = "status-dot warn"; txt.textContent = I18N.t("conn.classicBluetoothOnServiceNotStarted"); }
  } else if (t === "simpleble") {
    if (s.simpleble_serving) { dot.className = "status-dot on"; txt.textContent = I18N.t("common.simplebleOnServiceRunning"); }
    else if (!s.simpleble_compiled) { dot.className = "status-dot warn"; txt.textContent = I18N.t("conn.simplebleNotCompiledInFellBackToClassicBluetooth"); }
    else if (String(s.simpleble_message).includes("启动失败")) { dot.className = "status-dot warn"; txt.textContent = I18N.t("conn.simplebleFailedToStartFellBackToClassicBluetooth"); }
    else if (!s.simpleble_available) { dot.className = "status-dot off"; txt.textContent = I18N.t("conn.noBluetoothDetected"); }
    else { dot.className = "status-dot warn"; txt.textContent = I18N.t("common.simplebleOnBroadcastingNotStarted"); }
  } else {
    if (s.advertising) { dot.className = "status-dot on"; txt.textContent = I18N.t("conn.bluetoothOnDiscoverable"); }
    // QA 270：门控未启动且适配器本身正常（经典可用）时如实说未启动；
    // 适配器真不在时仍报「未检测到蓝牙」，不许让门控文案盖掉真故障
    else if (!s.available && s.ble_deferred && s.classic_available) { dot.className = "status-dot"; txt.textContent = I18N.t("common.bleNotStartedNormalMode"); }
    else if (!s.available) { dot.className = "status-dot off"; txt.textContent = I18N.t("conn.noBluetoothDetected"); }
    else { dot.className = "status-dot warn"; txt.textContent = I18N.t("conn.bluetoothOnBroadcastingNotStarted"); }
  }
}

/** 右侧「连接状态」卡：每个传输一行（圆点+人话文案），异常行橙色并附说明小字。
 * 原型常态两行（经典 + BLE）；开发者模式下多一行 SimpleBLE。 */
function renderStatusCard(s) {
  const lines = [];
  const line = (dot, text, warn = false, note = "") =>
    `<div class="status-line${warn ? " warn" : ""}"><span class="status-dot ${dot}"></span><span>${esc(text)}</span></div>${note ? `<p class="status-note">${esc(note)}</p>` : ""}`;
  // 经典蓝牙行
  if (s.classic_serving && String(s.classic_message).includes("可被附近设备发现")) {
    lines.push(line("on", I18N.t("conn.classicBluetoothOnServiceRunning2")));
  } else if (s.classic_serving) {
    lines.push(line("warn", I18N.t("conn.classicBluetoothServiceStartedButSdpRegistrationFailedTheOther"), true));
  } else if (String(s.classic_message).includes("服务启动失败") || String(s.classic_message).includes("服务未能启动")) {
    // 服务启动失败的人话说明：端口占用（WSA 10048）是最常见的一种，给出可操作解释。
    // v2.3.1 后端对 10048 已直接给出人话整句（「经典蓝牙服务未能启动：端口被其他程序占用…」），
    // 优先取其冒号后的说明原文（与后端文案保持一致）；后端未人话时按同一句式兜底。
    const raw = String(s.classic_message);
    const note = raw.includes("端口被其他程序占用")
      ? raw.slice(raw.indexOf("端口被其他程序占用"))
      : raw.includes("10048")
        ? I18N.t("update.thePortIsInUseByAnotherProgramMostLikelyAnotherBluelinkOrAnOlder")
        : raw.replace(/^经典蓝牙已开启，但服务启动失败：?/, "").replace(/^经典蓝牙服务未能启动：?/, "");
    lines.push(line("warn", I18N.t("conn.classicBluetoothFailedToStartTheService"), true, note));
  } else if (!s.classic_available) {
    // 后端文案本身已带「经典蓝牙」前缀时（如「经典蓝牙仅支持 Windows」）不重复加前缀
    lines.push(line("off", String(s.classic_message).startsWith("经典蓝牙") ? s.classic_message : I18N.t("conn.classicBluetooth2", { classic_message: s.classic_message })));
  } else {
    lines.push(line("warn", I18N.t("conn.classicBluetoothOnButTheServiceIsNotStarted"), true));
  }
  // BLE 行
  if (s.advertising) {
    lines.push(line("on", I18N.t("common.bleOn")));
  } else if (s.ble_deferred) {
    // QA 270：普通模式门控未启动是故意而非故障——灰点 + 如实文案，
    // 不许显示成「未检测到适配器」
    lines.push(line("", I18N.t("common.bleNotStartedNormalMode2"), false, I18N.t("common.availableAfterEnablingDeveloperModeAndRestartingTheApp")));
  } else if (!s.available) {
    lines.push(line("off", I18N.t("conn.bleNoBluetoothAdapterDetectedOrBluetoothIsOff")));
  } else {
    lines.push(line("warn", `BLE：${String(s.message).replace(/^蓝牙/, "")}`, true));
  }
  // SimpleBLE 行（仅开发者模式）
  if (state.devMode) {
    if (s.simpleble_serving) lines.push(line("on", I18N.t("common.simplebleOn")));
    else if (!s.simpleble_compiled) lines.push(line("warn", I18N.t("update.simplebleNotCompiledIntoThisBuildFellBackToClassicBluetooth"), true));
    else if (String(s.simpleble_message).includes("启动失败")) lines.push(line("warn", I18N.t("conn.simplebleFailedToStartFellBackToClassicBluetooth2"), true, s.simpleble_message));
    else if (s.ble_deferred) lines.push(line("warn", I18N.t("common.simplebleNotStartedNormalMode"), true, s.simpleble_message));
    else if (!s.simpleble_available) lines.push(line("off", I18N.t("conn.simplebleNoBluetoothAdapterDetectedOrBluetoothIsOff")));
    else lines.push(line("warn", I18N.t("common.simplebleBroadcastingNotStarted"), true, s.simpleble_message));
  }
  $("status-lines").innerHTML = lines.join("");
}

async function refreshBtState() {
  try {
    const s = await invoke("bt_state");
    lastBtState = s;
    btClassicAvailable = !!s.classic_available;
    btStateLoaded = true;
    syncTransportSeg();
    renderStatusCard(s);
    updateCapsule();
    // 生效传输不可用时禁用扫描按钮（点了也必然失败，不如一开始就明示）
    const t = effectiveTransport();
    $("btn-scan").disabled = (t === "classic" && !s.classic_available) || (t === "ble" && !s.available);
    if (t === "ble" && !s.available) {
      $("bt-empty").textContent = s.ble_deferred
        ? I18N.t("common.bleNotStartedNormalModeEnableDeveloperModeAndRestartTheAppToUse")
        : I18N.t("conn.noUsableBluetoothDetectedMakeSureThisDeviceHasBluetoothAndItIs");
    }
  } catch (_) { btStateLoaded = true; }
}

let scanning = false;
let hasScanned = false; // 本次运行扫过至少一轮（决定空列表显示「没有发现设备」还是初始提示）
let lastDevices = []; // 最近一次 bt_devices 快照（选中行重渲染、上次连接徽标刷新用）

/** 扫描按钮与胶囊随 scanning 状态同步（全页统一入口，别再各处改按钮文案）。 */
function setScanningUI() {
  $("btn-scan").textContent = scanning ? I18N.t("common.stop") : I18N.t("conn.scan");
  updateCapsule();
  updateDevicePanelState();
}

/** 左面板空态区：有设备时全收；扫描中给提示；扫过且为空给大空态；初始给一行提示。 */
function updateDevicePanelState() {
  const emptyState = $("bt-empty-state");
  const hint = $("bt-empty");
  if (lastDevices.length > 0) {
    emptyState.classList.add("hidden");
    if (!lastBtState || effectiveTransport() !== "ble" || lastBtState.available) hint.textContent = "";
    return;
  }
  if (scanning) {
    emptyState.classList.add("hidden");
    hint.textContent = I18N.t("conn.scanningForNearbyDevices");
  } else if (hasScanned) {
    emptyState.classList.remove("hidden");
    hint.textContent = "";
  } else {
    emptyState.classList.add("hidden");
    if (!lastBtState || effectiveTransport() !== "ble" || lastBtState.available) {
      hint.textContent = I18N.t("conn.tapScanToFindNearbyDevicesRunningBluelink");
    }
  }
}

async function toggleScan() {
  $("connect-error").textContent = "";
  try {
    if (scanning) {
      await invoke("bt_stop_scan");
      scanning = false;
      hasScanned = true;
      setScanningUI();
    } else {
      if (!btStateLoaded) await refreshBtState();
      await invoke("bt_start_scan", { transport: effectiveTransport() });
      scanning = true;
      hasScanned = true;
      setScanningUI();
    }
  } catch (e) { $("connect-error").textContent = humanizeWsaError(e); }
}
$("btn-scan").addEventListener("click", toggleScan);
$("btn-rescan").addEventListener("click", toggleScan);

/** 信号格数图标：按 RSSI 分 4 格（原型裁定，不用 dBm 文字）。 */
function sigBars(rssi) {
  const n = rssi >= -55 ? 4 : rssi >= -65 ? 3 : rssi >= -75 ? 2 : rssi >= -85 ? 1 : 0;
  let bars = "";
  for (let i = 1; i <= 4; i++) bars += `<i class="${i <= n ? "on" : ""}"></i>`;
  return `<span class="sig" title="${I18N.t("common.signal", { rssi: rssi })} dBm">${bars}</span>`;
}

/** 渲染扫描到的设备列表（bt_devices 事件推送快照）。
 * 行结构（定版原型）：蓝牙图标 / 设备名（+上次连接或已连接徽标）/ 副行「传输 · 已配对」/
 * 信号格（仅有 RSSI 时渲染，经典扫描没有就不画、不造假）/ 连接或断开按钮。
 * 扫描中在列表尾部挂骨架行，表示还在找。 */
let lastRenderSig = "";
function renderBtDevices(devices) {
  lastDevices = devices;
  if (scanning) hasScanned = true;
  // 「上次连接」自动连检查必须每次快照都跑（不许被下面的渲染节流跳过：
  // 目标已在列表里时，快照可能与上次完全相同）
  if (pendingRemembered) {
    // #19 按名匹配优先（v2.6.5）：BLE 家族的设备 id 随重启/地址轮换
    // 变化，存下的旧 id 永远命不中——旧版因此必须手动重扫、在新鲜
    // 结果里点连接才行。命中以扫描快照里的新鲜 id 为准连接，并把
    // 新 id 回存记录，下次优先按新 id 找。
    const hit = devices.find((d) => d.id === pendingRemembered.deviceId)
      || (pendingRemembered.name ? devices.find((d) => d.name === pendingRemembered.name) : null);
    if (hit) {
      const p = pendingRemembered;
      pendingRemembered = null;
      clearTimeout(rememberedTimer);
      state.btDevice = hit.id;
      state.btDeviceName = hit.name;
      state.connectTransport = p.transport;
      $("last-peer-status").textContent = I18N.t("conn.foundConnecting", { name: hit.name });
      state.linkState = "connecting";
      syncOfflineUI();
      invoke("bt_connect", { deviceId: hit.id, code: p.code, transport: p.transport, name: hit.name || "", rssi: hit.rssi ?? null })
        .then(() => saveLastPeer({ transport: p.transport, deviceId: hit.id, code: p.code, name: hit.name }))
        .catch((e) => {
          if (!state.connected) { state.linkState = "off"; syncOfflineUI(); }
          $("last-peer-status").textContent = ""; $("connect-error").textContent = humanizeWsaError(e);
        });
      if (scanning) { invoke("bt_stop_scan").catch(() => {}); scanning = false; setScanningUI(); }
    }
  }
  // 渲染节流：快照与上次实质相同（设备/顺序/信号格/选中/连接徽标都没变）就
  // 不重建 DOM——后端每秒推一帧，RSSI 数值小抖若每次都重建，列表会闪、
  // 行上的按钮焦点也会丢。信号格按格数档位进签名，格数变了照样刷新。
  const sig = devices.map((d) => `${d.id}|${d.name}|${d.paired ? 1 : 0}|${d.rssi == null ? "-" : Math.round(d.rssi / 10)}`).join(";")
    + `#${state.btDevice || ""}|${state.connected ? 1 : 0}|${state.peerName || ""}|${state.lastPeer ? state.lastPeer.deviceId : ""}|${scanning ? 1 : 0}|${effectiveTransport()}`;
  if (sig === lastRenderSig) return;
  lastRenderSig = sig;
  const list = $("bt-device-list");
  list.innerHTML = "";
  $("device-count").textContent = I18N.t("common.devices", { length: devices.length });
  for (const d of devices) {
    const isConnectedPeer = state.connected && state.peerName && d.name === state.peerName;
    const isLastPeer = !isConnectedPeer && state.lastPeer
      && (state.lastPeer.deviceId === d.id || (state.lastPeer.name && state.lastPeer.name === d.name));
    const row = document.createElement("div");
    row.className = "bt-device" + (state.btDevice === d.id ? " selected" : "");
    row.innerHTML = `<span class="bt-device-ico icon-tile">${iconUse("i-bt", "ico ico-20")}</span>
      <span class="bt-device-main"><span class="bt-device-name"><span class="nm">${esc(d.name)}</span>${
        isConnectedPeer ? `<span class="peer-badge connected">${I18N.t("conn.connected")}</span>`
          : isLastPeer ? `<span class="peer-badge">${I18N.t("conn.lastConnected")}</span>` : ""
      }</span>
      <span class="bt-device-sub">${transportName(effectiveTransport())}${d.paired ? I18N.t("conn.paired") : ""}</span></span>
      ${d.rssi != null ? sigBars(d.rssi) : ""}
      ${isConnectedPeer
        ? `<button class="btn small-btn danger-outline">${I18N.t("conn.disconnect")}</button>`
        : `<button class="btn small-btn primary">${I18N.t("conn.connect")}</button>`}`;
    const btn = row.querySelector("button");
    if (isConnectedPeer) {
      btn.addEventListener("click", async () => { await invoke("disconnect"); });
    } else {
      btn.addEventListener("click", () => openCodeCard(d));
    }
    list.appendChild(row);
  }
  if (scanning) {
    const skelCount = devices.length ? 1 : 2;
    for (let i = 0; i < skelCount; i++) {
      const skel = document.createElement("div");
      skel.className = "bt-skeleton";
      skel.innerHTML = `<span class="skel skel-ico"></span><span class="skel-main"><span class="skel skel-line w45"></span><span class="skel skel-line w28"></span></span>`;
      list.appendChild(skel);
    }
  }
  updateDevicePanelState();
}

// ---------- 上次连接（一键重连） ----------
// 记住上次成功连接的设备（后端设置表存 JSON），连接页渲染成一行，点「连接」直接重连：
// 局域网用存下的地址+连接码直连；蓝牙在后台自动扫描、找到目标设备后自动连接，
// 用户不用打开扫描列表等、也不用再输连接码（用户 2026-11-18 要求）。
let pendingRemembered = null;
let rememberedTimer = null;

async function saveLastPeer(p) {
  try { await invoke("set_last_peer", { json: JSON.stringify({ ...p, ts: Date.now() }) }); } catch (_) { /* 保存失败不影响连接本身 */ }
  loadLastPeer();
}

/** 步骤卡两种形态（定版原型）：有上次连接记录时是简版三步；
 * 没有记录时换成详细指南版（教对方怎么连本机），提示行也随之换。 */
function updateStepsCard(hasLastPeer) {
  $("steps-short").classList.toggle("hidden", !hasLastPeer);
  $("steps-guide").classList.toggle("hidden", hasLastPeer);
  $("steps-tip").textContent = hasLastPeer
    ? I18N.t("conn.tipIfTheOtherSideCannotConnectFirstMakeSureBluetoothIsOnAtBoth")
    : I18N.t("conn.tipNeverShareYourConnectionCodeWithStrangers");
}

async function loadLastPeer() {
  const box = $("last-peer");
  try {
    const raw = await invoke("get_last_peer");
    const p = raw ? JSON.parse(raw) : null;
    if (!p || !p.name) { box.classList.add("hidden"); state.lastPeer = null; updateStepsCard(false); renderBtDevices(lastDevices); return; }
    // 局域网与 SimpleBLE 记录只在开发者模式下可用（与各自的入口一致），关了开发者模式就不显示
    if ((p.transport === "lan" || p.transport === "simpleble") && !state.devMode) { box.classList.add("hidden"); updateStepsCard(false); return; }
    state.lastPeer = p;
    $("last-peer-name").textContent = p.name;
    const when = p.ts ? (() => { const d = new Date(p.ts); const z = (n) => String(n).padStart(2, "0"); return `${d.getFullYear()}-${z(d.getMonth() + 1)}-${z(d.getDate())} ${z(d.getHours())}:${z(d.getMinutes())}`; })() : "";
    $("last-peer-sub").textContent = `${transportName(p.transport)}${when ? " · " + when : ""}`;
    $("last-peer-status").textContent = "";
    box.classList.remove("hidden");
    updateStepsCard(true);
    renderBtDevices(lastDevices);
  } catch (_) { box.classList.add("hidden"); }
}

$("last-peer-clear").addEventListener("click", async () => {
  await invoke("set_last_peer", { json: "" }).catch(() => {});
  state.lastPeer = null;
  $("last-peer").classList.add("hidden");
  updateStepsCard(false);
  renderBtDevices(lastDevices);
});

$("last-peer-connect").addEventListener("click", async () => {
  const p = state.lastPeer;
  if (!p) return;
  $("connect-error").textContent = "";
  if (p.transport === "lan") {
    state.connectTransport = "lan";
    $("last-peer-status").textContent = I18N.t("conn.connectingTo", { name: p.name });
    try {
      const name = await invoke("connect_to", { addr: p.addr, code: p.code });
      saveLastPeer({ ...p, name: name || p.name });
    } catch (e) {
      $("last-peer-status").textContent = "";
      $("connect-error").textContent = humanizeWsaError(e);
    }
  } else {
    // 按记录里的通道重连：经典记录走经典扫描（Inquiry 含已记住设备），
    // BLE 记录走 BLE 扫描，SimpleBLE 记录走 SimpleBLE 扫描（未编译时后端回落）
    const t = p.transport === "classic" ? "classic" : p.transport === "simpleble" ? "simpleble" : "ble";
    btTransport = t;
    syncTransportSeg();
    refreshBtState();
    $("last-peer-status").textContent = I18N.t("conn.lookingForItWillConnectAutomaticallyOnceFound", { name: p.name });
    pendingRemembered = { deviceId: p.deviceId, name: p.name || "", code: p.code, transport: t };
    clearTimeout(rememberedTimer);
    rememberedTimer = setTimeout(() => {
      if (pendingRemembered) {
        pendingRemembered = null;
        $("last-peer-status").textContent = I18N.t("conn.deviceNotFoundMakeSureTheOtherSideIsPoweredOnAndBluelinkIsOpen");
        if (scanning) { invoke("bt_stop_scan").catch(() => {}); scanning = false; setScanningUI(); }
      }
    }, 25000);
    try {
      await invoke("bt_start_scan", { transport: t });
      scanning = true;
      hasScanned = true;
      setScanningUI();
    } catch (e) {
      pendingRemembered = null;
      clearTimeout(rememberedTimer);
      $("last-peer-status").textContent = "";
      $("connect-error").textContent = humanizeWsaError(e);
    }
  }
});

// ---------- 开发者模式（局域网测试通道 + 传输切换，正式版默认隐藏） ----------
function applyDevMode(on) {
  state.devMode = on;
  // 开发者卡（传输切换 + 局域网入口）只在开发者模式出现在右栏顶部
  $("dev-card").classList.toggle("hidden", !on);
  if (!on) {
    $("dev-lan-section").classList.add("hidden");
    $("lan-toggle-label").textContent = I18N.t("common.enter");
  }
  const row = $("dev-mode-row");
  if (row) row.classList.toggle("hidden", !on);
  // 发送切片偏好块（QA 266）随开发者模式显隐；开启时载入当前值与协商 MTU
  const sliceBlock = $("dev-slice-block");
  if (sliceBlock) sliceBlock.classList.toggle("hidden", !on);
  if (on) { loadSlicePref(); refreshDevMtu(); }
  // 状态卡的 SimpleBLE 行、传输选择随开发者模式重新计算
  refreshBtState();
  // 上次连接卡的可见性与开发者模式相关（局域网/SimpleBLE 记录），一并刷新
  loadLastPeer();
  // 开关开发者模式时停掉进行中的扫描，避免新旧传输混杂
  if (scanning) {
    invoke("bt_stop_scan").catch(() => {});
    scanning = false;
    setScanningUI();
  }
}
