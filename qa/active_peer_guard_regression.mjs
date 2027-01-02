/**
 * 跨设备会话防误发与防串台（v1.5.3）自动化回归测试：
 * 1. 静态防线：核对后端 6 个发送/输入 IPC 与 resend_message 的活跃会话校验、
 *    get_identity 携带 connected_conv_id/peer_name、中英 i18n 键对齐；
 * 2. 运行时防线：直接从 ui/app-core.js 与 ui/app-shell.js 装载真实函数，
 *    验证三态 UI（未连接 / 连 A 看 A / 连 A 看 B）、一键回到当前会话、
 *    sendCurrent/setReply 拦截、conversationId 透传，以及 message_new /
 *    peer_typing 在连 A 看 B 时零串台。
 */
import fs from "node:fs";
import vm from "node:vm";
import assert from "node:assert/strict";

const mainRs = fs.readFileSync("app/src/main.rs", "utf8");
const servicesRs = fs.readFileSync("crates/services/src/lib.rs", "utf8");
const coreSrc = fs.readFileSync("ui/app-core.js", "utf8");
const shellSrc = fs.readFileSync("ui/app-shell.js", "utf8");
const i18nSrc = fs.readFileSync("ui/i18n/i18n.js", "utf8");
const zhSrc = fs.readFileSync("ui/i18n/locales/zh.js", "utf8");
const enSrc = fs.readFileSync("ui/i18n/locales/en.js", "utf8");

function extractFunction(src, name) {
  const re = new RegExp(`(?:async\\s+)?function\\s+${name}\\s*\\(`);
  const m = re.exec(src);
  assert(m, `Function ${name} not found`);
  const start = m.index;
  const openBrace = src.indexOf("{", start);
  assert(openBrace !== -1, `Opening brace not found for ${name}`);
  let depth = 0;
  let inStr = null;
  let esc = false;
  for (let i = openBrace; i < src.length; i++) {
    const ch = src[i];
    if (inStr) {
      if (esc) { esc = false; continue; }
      if (ch === "\\") { esc = true; continue; }
      if (ch === inStr) inStr = null;
      continue;
    }
    if (ch === "/" && src[i + 1] === "/") {
      const nl = src.indexOf("\n", i);
      if (nl === -1) break;
      i = nl;
      continue;
    }
    if (ch === "/" && src[i + 1] === "*") {
      const end = src.indexOf("*/", i + 2);
      if (end === -1) break;
      i = end + 1;
      continue;
    }
    if (ch === '"' || ch === "'" || ch === "`") { inStr = ch; continue; }
    if (ch === "{") depth++;
    else if (ch === "}") {
      depth--;
      if (depth === 0) return src.slice(start, i + 1);
    }
  }
  throw new Error(`Closing brace not found for ${name}`);
}

function extractListenCallback(src, eventName) {
  const marker = `await listen("${eventName}",`;
  const idx = src.indexOf(marker);
  assert(idx !== -1, `listen("${eventName}") not found`);
  const arrowIdx = src.indexOf("=>", idx);
  const openBrace = src.indexOf("{", arrowIdx);
  let depth = 0;
  let inStr = null;
  let esc = false;
  for (let i = openBrace; i < src.length; i++) {
    const ch = src[i];
    if (inStr) {
      if (esc) { esc = false; continue; }
      if (ch === "\\") { esc = true; continue; }
      if (ch === inStr) inStr = null;
      continue;
    }
    if (ch === "/" && src[i + 1] === "/") {
      const nl = src.indexOf("\n", i);
      if (nl === -1) break;
      i = nl;
      continue;
    }
    if (ch === "/" && src[i + 1] === "*") {
      const end = src.indexOf("*/", i + 2);
      if (end === -1) break;
      i = end + 1;
      continue;
    }
    if (ch === '"' || ch === "'" || ch === "`") { inStr = ch; continue; }
    if (ch === "{") depth++;
    else if (ch === "}") {
      depth--;
      if (depth === 0) {
        const prefix = src.slice(idx + marker.length, openBrace).trim();
        return `(${prefix} ${src.slice(openBrace, i + 1)})`;
      }
    }
  }
  throw new Error(`listen("${eventName}") callback end not found`);
}

// =========================================================================
// PART 1: Backend & Static Guardrails
// =========================================================================
{
  assert(servicesRs.includes("async fn session_for("),
    "services/src/lib.rs must define Node::session_for");
  assert(servicesRs.includes("pub async fn verify_active_conversation("),
    "services/src/lib.rs must define Node::verify_active_conversation");
  assert(servicesRs.includes("pub async fn active_conversation_info("),
    "services/src/lib.rs must define Node::active_conversation_info");

  for (const [fnName, nextMarker] of [
    ["send_text", "/// "],
    ["send_typing", "clipboard_local_on"],
    ["send_file", "pub async fn send_files_batch("],
    ["send_files_batch", "async fn announce_file_send("],
    ["send_image_group", "pub async fn cancel_transfer("],
  ]) {
    const start = servicesRs.indexOf(`pub async fn ${fnName}(`);
    assert(start !== -1, `Node::${fnName} not found in crates/services/src/lib.rs`);
    const sigEnd = servicesRs.indexOf("{", start);
    const sig = servicesRs.slice(start, sigEnd);
    assert(sig.includes("expected_conv_id: Option<&str>"),
      `Node::${fnName} must accept expected_conv_id: Option<&str>`);
    const end = servicesRs.indexOf(nextMarker, sigEnd);
    const body = servicesRs.slice(sigEnd, end === -1 ? sigEnd + 1500 : end);
    assert(body.includes("self.session_for(expected_conv_id)"),
      `Node::${fnName} must acquire session via self.session_for(expected_conv_id)`);
  }

  const resendStart = servicesRs.indexOf("pub async fn resend_message(");
  const resendEnd = servicesRs.indexOf("pub async fn send_typing(", resendStart);
  const resendBody = servicesRs.slice(resendStart, resendEnd);
  assert(resendBody.includes("m.conversation_id != session.conversation_id"),
    "Node::resend_message must verify m.conversation_id == session.conversation_id before resending");
  assert(resendBody.includes("node.send_file(&path, Some(&conv_id))"),
    "Node::resend_message file branch must forward Some(&conv_id) into spawned send_file");
  assert(resendBody.includes("node.send_file(&paths[0], Some(&conv_id))"),
    "Node::resend_message single-image group branch must forward Some(&conv_id) into spawned send_file");
  assert(resendBody.includes("node.send_image_group(&paths, Some(&conv_id))"),
    "Node::resend_message image-group branch must forward Some(&conv_id) into spawned send_image_group");

  const cmdTargets = {
    send_text: "send_text(&text, reply_to, conversation_id.as_deref())",
    send_file_path: "send_file(std::path::Path::new(&path), conversation_id.as_deref())",
    send_files_batch: "send_files_batch(&paths, conversation_id.as_deref())",
    send_image_group: "send_image_group(&paths, conversation_id.as_deref())",
    send_document: "send_file(&path, conversation_id.as_deref())",
    send_typing: "send_typing(typing, conversation_id.as_deref())",
  };
  for (const [cmd, expectedCall] of Object.entries(cmdTargets)) {
    const start = mainRs.indexOf(`async fn ${cmd}(`);
    assert(start !== -1, `Tauri command ${cmd} not found in app/src/main.rs`);
    const nextCmd = mainRs.indexOf("#[tauri::command]", start + 1);
    const body = mainRs.slice(start, nextCmd === -1 ? start + 1500 : nextCmd);
    assert(body.includes("conversation_id: Option<String>"),
      `${cmd} must accept optional conversation_id`);
    assert(body.includes(expectedCall),
      `${cmd} must pass conversation_id.as_deref() into ${expectedCall}`);
    if (cmd === "send_document") {
      const verifyIdx = body.indexOf("verify_active_conversation(conversation_id.as_deref())");
      const writeIdx = body.indexOf("std::fs::write(");
      assert(verifyIdx !== -1 && verifyIdx < writeIdx,
        "send_document must call verify_active_conversation before writing to disk");
    }
  }
  assert(mainRs.includes("connected_conv_id: Option<String>"),
    "Identity struct must carry connected_conv_id");

  // Frontend static guardrails
  assert(shellSrc.includes('else if (m.conversation_id === state.peerConvId)'),
    "app-shell.js message_new must guard default peer append with m.conversation_id === state.peerConvId");
  assert(shellSrc.includes("if (e.payload && isViewingConnectedPeer())"),
    "app-shell.js peer_typing must check isViewingConnectedPeer()");
  assert(shellSrc.includes("else if (!isViewingConnectedPeer())"),
    "app-shell.js drag-drop handler must guard non-AI drops with isViewingConnectedPeer()");
  assert(shellSrc.includes("syncOfflineUI();") && !/async function rerenderAll\(\)[\s\S]{0,300}\bsyncPeerHead\(\);/.test(shellSrc),
    "app-shell.js rerenderAll must call syncOfflineUI() so locale switch refreshes inactive-peer banner");

  for (const key of [
    "conn.backToActiveChat",
    "conn.cannotResendForInactivePeer",
    "conn.cannotSendToInactivePeer",
    "conn.connectedOtherPeerViewHistoryOnly",
  ]) {
    assert(zhSrc.includes(`"${key}"`), `zh.js missing i18n key: ${key}`);
    assert(enSrc.includes(`"${key}"`), `en.js missing i18n key: ${key}`);
  }
  console.log("PASS 1: Backend conversation hard-lock, Identity hydration, i18n parity & static guardrails");
}

// =========================================================================
// PART 2: Runtime Behavioral Verification of Real Frontend Functions
// =========================================================================
function makeClassList(initial = []) {
  const s = new Set(initial);
  return {
    add(...cs) { for (const c of cs) s.add(c); },
    remove(...cs) { for (const c of cs) s.delete(c); },
    contains(c) { return s.has(c); },
    toggle(c, on) {
      if (on === undefined) { if (s.has(c)) s.delete(c); else s.add(c); return s.has(c); }
      if (on) s.add(c); else s.delete(c);
      return !!on;
    },
  };
}

function makeEl(id, { hidden = false } = {}) {
  const listeners = new Map();
  return {
    id,
    value: "",
    textContent: "",
    innerHTML: "",
    className: "",
    disabled: false,
    checked: false,
    focused: false,
    children: [],
    classList: makeClassList(hidden ? ["hidden"] : []),
    querySelector(sel) {
      if (sel === "span") return this._span || null;
      return null;
    },
    addEventListener(ev, fn) {
      if (!listeners.has(ev)) listeners.set(ev, []);
      listeners.get(ev).push(fn);
    },
    async click() {
      for (const fn of listeners.get("click") || []) await fn();
    },
    focus() { this.focused = true; },
  };
}

const offlineSpan = makeEl("offline-band-span");
const offlineBand = makeEl("offline-band", { hidden: true });
offlineBand._span = offlineSpan;
const composerRow = makeEl("composer-row");
const elements = new Map([
  ["offline-band", offlineBand],
  ["btn-go-connect", makeEl("btn-go-connect")],
  ["attach-bar", makeEl("attach-bar", { hidden: true })],
  ["reply-bar", makeEl("reply-bar", { hidden: true })],
  ["reply-cancel", makeEl("reply-cancel")],
  ["ai-route-bar", makeEl("ai-route-bar", { hidden: true })],
  ["ai-pick", makeEl("ai-pick", { hidden: true })],
  ["doc-bar", makeEl("doc-bar", { hidden: true })],
  ["typing-hint", makeEl("typing-hint", { hidden: true })],
  ["btn-disconnect", makeEl("btn-disconnect", { hidden: true })],
  ["peer-name", makeEl("peer-name")],
  ["peer-dot", makeEl("peer-dot")],
  ["peer-state-text", makeEl("peer-state-text")],
  ["nav-conn-dot", makeEl("nav-conn-dot")],
  ["input", makeEl("input")],
  ["messages", makeEl("messages")],
  ["ai-messages", makeEl("ai-messages")],
  ["attach-group-toggle", makeEl("attach-group-toggle")],
]);

const invokeCalls = [];
const toasts = [];
const appendedMsgs = [];
const switchedViews = [];
let loadChatCount = 0;
let typingClearedCount = 0;
let dateRailRebuilt = 0;

const localStorageMap = new Map([["bl-locale", "zh"]]);
const ctx = {
  window: {},
  localStorage: {
    getItem: (k) => (localStorageMap.has(k) ? localStorageMap.get(k) : null),
    setItem: (k, v) => localStorageMap.set(k, String(v)),
  },
  document: {
    documentElement: { lang: "zh-CN", setAttribute() {} },
    querySelector(sel) {
      if (sel === "#composer .composer-row") return composerRow;
      return null;
    },
    querySelectorAll() { return []; },
  },
  setTimeout,
  clearTimeout,
  console,
  $: (id) => elements.get(id),
  state: {
    view: "chat",
    connected: false,
    linkState: "off",
    peerName: null,
    connectedConvId: null,
    peerConvId: "peer-B",
    peerConvTitle: "Device-B",
    aiConvId: "ai-1",
    chatDetailOpen: true,
    chatHasNewer: false,
    follow: { chat: true, ai: true },
    renderedChat: new Set(),
    renderedAi: new Set(),
    pendingFiles: [],
    replyTo: null,
  },
  PASTE_FILE_THRESHOLD: 200000,
  docSuggestion: null,
  docDismissed: false,
  docBarTimer: 0,
  pendingAiRoute: null,
  chatAiBusy: false,
  peerTypingTimer: null,
  showToast: (msg) => toasts.push(String(msg)),
  esc: (s) => String(s),
  msgSummary: (m) => m.body || "",
  autoGrow: () => {},
  updateDocBar: () => {},
  updateDocBarNow: () => {},
  renderAttachBar: () => {},
  pendingImageCount: () => 0,
  isImageExt: () => false,
  fileExt: () => "",
  humanizeWsaError: (e) => String(e),
  refreshDevMtu: () => {},
  ringPulse: () => {},
  rebuildDateRail: () => { dateRailRebuilt++; },
  jumpToLatestChat: () => {},
  clearPeerTyping: () => {
    typingClearedCount++;
    elements.get("typing-hint").classList.add("hidden");
  },
  switchView: (v) => { switchedViews.push(v); ctx.state.view = v; },
  loadChatMessages: () => { loadChatCount++; },
  appendMessage: (container, m) => { appendedMsgs.push({ containerId: container.id, msg: m }); },
  invoke: async (cmd, args) => {
    invokeCalls.push({ cmd, args });
    if (cmd === "list_conversations") {
      return [
        { id: "peer-A", title: "Device-A" },
        { id: "peer-B", title: "Device-B" },
      ];
    }
    if (cmd === "send_text") {
      return {
        id: "m-sent-1",
        conversation_id: args.conversationId,
        sender: "me",
        kind: "text",
        body: args.text,
      };
    }
    return [];
  },
};
ctx.window = ctx;
vm.createContext(ctx);

// Load real i18n engine + zh/en dictionaries
vm.runInContext(i18nSrc, ctx);
vm.runInContext(zhSrc, ctx);
vm.runInContext(enSrc, ctx);
ctx.I18N.setLocale("zh");

// Load real functions from ui/app-core.js
for (const fnName of [
  "isViewingConnectedPeer",
  "syncOfflineUI",
  "syncPeerHead",
  "setReply",
  "sendCurrent",
]) {
  vm.runInContext(extractFunction(coreSrc, fnName), ctx);
}
// Bind real #btn-go-connect listener from ui/app-core.js
const goBtnStart = coreSrc.indexOf('$("btn-go-connect").addEventListener(');
const goBtnEnd = coreSrc.indexOf('document.querySelector(".capsule")', goBtnStart);
vm.runInContext(coreSrc.slice(goBtnStart, goBtnEnd), ctx);

// Extract real message_new and peer_typing handlers from ui/app-shell.js
const onMessageNew = vm.runInContext(extractListenCallback(shellSrc, "message_new"), ctx);
const onPeerTyping = vm.runInContext(extractListenCallback(shellSrc, "peer_typing"), ctx);

// --- Scenario A: Disconnected ---
ctx.syncOfflineUI();
assert.equal(ctx.isViewingConnectedPeer(), false, "Disconnected must return false");
assert.equal(composerRow.classList.contains("hidden"), true, "Composer row must hide when disconnected");
assert.equal(offlineBand.classList.contains("hidden"), false, "Offline band must show when disconnected");
assert.equal(offlineSpan.textContent, "当前未连接，只能查看记录");
assert.equal(elements.get("btn-go-connect").textContent, "去连接");
await elements.get("btn-go-connect").click();
assert.equal(switchedViews.at(-1), "connect", "Offline button must go to connect view");

// --- Scenario B: Connected to Device-A and viewing Device-A ---
ctx.state.view = "chat";
ctx.state.connected = true;
ctx.state.linkState = "on";
ctx.state.peerName = "Device-A";
ctx.state.connectedConvId = "peer-A";
ctx.state.peerConvId = "peer-A";
ctx.state.peerConvTitle = "Device-A";
ctx.syncOfflineUI();
assert.equal(ctx.isViewingConnectedPeer(), true, "Connected to A viewing A must allow sending");
assert.equal(composerRow.classList.contains("hidden"), false, "Composer row must show for active peer");
assert.equal(offlineBand.classList.contains("hidden"), true, "Offline band must hide for active peer");

elements.get("input").value = "hello Device-A";
await ctx.sendCurrent();
const sentCall = invokeCalls.find((c) => c.cmd === "send_text");
assert(sentCall, "send_text must fire when viewing active peer A");
assert.equal(sentCall.args.conversationId, "peer-A", "send_text must pass conversationId=peer-A");
assert.equal(appendedMsgs.length, 1);
assert.equal(appendedMsgs[0].msg.conversation_id, "peer-A");

// --- Scenario C: Connected to Device-A, user clicks Device-B in conversation list ---
ctx.state.pendingFiles = [{ path: "/tmp/a.txt", name: "a.txt", size: 12 }];
ctx.state.replyTo = "old-reply";
ctx.pendingAiRoute = "default";
ctx.docSuggestion = { name: "snippet.js", kind: "code" };
ctx.state.peerConvId = "peer-B";
ctx.state.peerConvTitle = "Device-B";
elements.get("typing-hint").classList.remove("hidden");
const prevTypingClears = typingClearedCount;

ctx.syncOfflineUI();
assert.equal(ctx.isViewingConnectedPeer(), false, "Connected to A viewing B must NOT allow sending");
assert.equal(composerRow.classList.contains("hidden"), true, "Composer row must hide when viewing B");
assert.equal(elements.get("attach-bar").classList.contains("hidden"), true, "Attach bar must hide when viewing B");
assert.equal(elements.get("reply-bar").classList.contains("hidden"), true, "Reply bar must hide when viewing B");
assert.equal(elements.get("ai-route-bar").classList.contains("hidden"), true, "AI route bar must hide when viewing B");
assert.equal(elements.get("doc-bar").classList.contains("hidden"), true, "Doc bar must hide when viewing B");
assert.equal(elements.get("typing-hint").classList.contains("hidden"), true, "Typing hint must hide when viewing B");
assert(typingClearedCount > prevTypingClears, "clearPeerTyping must be called on inactive peer view");
assert.equal(offlineBand.classList.contains("hidden"), false, "Offline band must show when viewing B");
assert.equal(offlineSpan.textContent, "当前连接的是「Device-A」，本会话未连接，只能查看记录");
assert.equal(elements.get("btn-go-connect").textContent, "回到当前会话");

// Locale switch to English while viewing B
ctx.I18N.setLocale("en");
ctx.syncOfflineUI();
assert.equal(offlineSpan.textContent, 'Currently connected to "Device-A". This conversation is offline (view history only)');
assert.equal(elements.get("btn-go-connect").textContent, "Back to active chat");
ctx.I18N.setLocale("zh");
ctx.syncOfflineUI();

// Attempting to send text + queued files while viewing B must be hard-blocked!
const invokesBefore = invokeCalls.length;
const toastsBefore = toasts.length;
elements.get("input").value = "should not reach A";
await ctx.sendCurrent();
assert.equal(invokeCalls.length, invokesBefore, "No send IPC may be invoked while viewing Device-B");
assert(toasts.length > toastsBefore, "Blocked send must surface toast feedback");

// Attempting to quote a message from Device-B must be blocked!
ctx.state.replyTo = null;
const toastsBeforeReply = toasts.length;
ctx.setReply({ id: "msg-b-1", conversation_id: "peer-B", body: "from B" });
assert.equal(ctx.state.replyTo, null, "setReply must be blocked when viewing Device-B");
assert(toasts.length > toastsBeforeReply, "Blocked quote must show toast");

// Device-A sends a new message & typing event while user is viewing Device-B -> MUST NOT leak into B!
const appendedBefore = appendedMsgs.length;
onMessageNew({
  payload: { id: "msg-a-incoming", conversation_id: "peer-A", sender: "peer", kind: "text", body: "hi from A" },
});
assert.equal(appendedMsgs.length, appendedBefore, "Device-A message_new must NOT render inside Device-B chat DOM");

onPeerTyping({ payload: true });
assert.equal(elements.get("typing-hint").classList.contains("hidden"), true,
  "Device-A peer_typing must NOT appear while viewing Device-B");

// Clicking "回到当前会话" returns to Device-A and restores sending + typing + message display
const loadsBefore = loadChatCount;
await elements.get("btn-go-connect").click();
assert.equal(ctx.state.peerConvId, "peer-A", "Clicking back button must switch peerConvId back to peer-A");
assert.equal(ctx.state.peerConvTitle, "Device-A");
assert.equal(ctx.isViewingConnectedPeer(), true);
assert.equal(composerRow.classList.contains("hidden"), false, "Composer row must reappear after returning to A");
assert.equal(offlineBand.classList.contains("hidden"), true, "Offline band must hide after returning to A");
assert(loadChatCount > loadsBefore, "Returning to active chat must load messages");

onPeerTyping({ payload: true });
assert.equal(elements.get("typing-hint").classList.contains("hidden"), false,
  "Device-A peer_typing must show once viewing Device-A");
clearTimeout(ctx.peerTypingTimer);

onMessageNew({
  payload: { id: "msg-a-incoming-2", conversation_id: "peer-A", sender: "peer", kind: "text", body: "now visible" },
});
assert.equal(appendedMsgs.length, appendedBefore + 1, "Device-A message_new must render when viewing Device-A");
assert.equal(appendedMsgs.at(-1).msg.id, "msg-a-incoming-2");
assert(dateRailRebuilt > 0);

console.log("PASS 2: Three-state composer UI, back-to-active-chat, send/quote blocks & zero cross-session leaks");
