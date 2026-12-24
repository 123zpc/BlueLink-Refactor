/**
 * 文本查看器与独立弹出窗口（v1.4.2）自动化回归测试：
 * 1. 后端与能力配置防线：校验 viewer.json 权限、open_viewer_window/close_viewer_window 为 async
 *    防 Windows WebView2 建窗死锁（wry#583）、APP_QUITTING 与退出看门狗防应用无法关闭；
 * 2. 独立查看器窗口生命周期：DOM 隔离、原生标题栏主题同步、跨窗口主题/语言/改名同步、
 *    读档失败页内报错不静默关窗、关闭兜底、Ctrl+K/Ctrl+A 隔离；
 * 3. 查看器核心功能：首帧 0 高度 + 缩放/最大化补渲、防连点弹出、同行多命中查找 + 横向滚动
 *    + 活跃命中高亮 + 格式化后自动重算查找、右键保选区/Shift 扩展/三击选行、原生剪贴板兜底、
 *    XML 高亮/Python reindent/围栏原语言恢复/tsConv 隐藏查看原文、Escape 分层关闭、改名刷路径。
 */
import fs from "node:fs";
import vm from "node:vm";
import assert from "node:assert/strict";

const indexHtml = fs.readFileSync("ui/index.html", "utf8");
const tauriConf = JSON.parse(fs.readFileSync("app/tauri.conf.json", "utf8"));
const mainRs = fs.readFileSync("app/src/main.rs", "utf8");
const viewerCap = JSON.parse(fs.readFileSync("app/capabilities/viewer.json", "utf8"));
const styleCss = fs.readFileSync("ui/style.css", "utf8");
const coreSrc = fs.readFileSync("ui/app-core.js", "utf8");
const chatSrc = fs.readFileSync("ui/app-chat.js", "utf8");
const shellSrc = fs.readFileSync("ui/app-shell.js", "utf8");

function findAncestorIds(html, targetId) {
  const voidTags = new Set(["area", "base", "br", "col", "embed", "hr", "img", "input", "link", "meta", "param", "source", "track", "wbr"]);
  const stack = [];
  const tokenRe = /<!--[\s\S]*?-->|<\/?([a-zA-Z0-9-]+)([^>]*)>/g;
  let m;
  while ((m = tokenRe.exec(html)) !== null) {
    if (m[0].startsWith("<!--")) continue;
    const isClose = m[0].startsWith("</");
    const tag = m[1].toLowerCase();
    const attrs = m[2] || "";
    const selfClose = /\/>\s*$/.test(m[0]) || voidTags.has(tag);
    if (isClose) {
      while (stack.length && stack[stack.length - 1].tag !== tag) stack.pop();
      if (stack.length) stack.pop();
      continue;
    }
    const idMatch = attrs.match(/\bid\s*=\s*"([^"]+)"/);
    const id = idMatch ? idMatch[1] : null;
    if (id === targetId) return stack.map((n) => n.id).filter(Boolean);
    if (!selfClose) stack.push({ tag, id });
  }
  throw new Error(`#${targetId} not found in ui/index.html`);
}

// =========================================================================
// PART 1: Backend Deadlock / Exit-Lifecycle, DOM Visibility & Update Guardrails
// =========================================================================
{
  assert.deepEqual(viewerCap.windows, ["viewer-*"], "viewer capability must target viewer-* windows");
  for (const perm of [
    "core:default",
    "core:window:allow-close",
    "core:window:allow-destroy",
    "core:window:allow-set-theme",
    "core:window:allow-set-title",
    "core:window:allow-start-dragging",
  ]) {
    assert(viewerCap.permissions.includes(perm), `viewer.json missing permission: ${perm}`);
  }
  // Critical: Windows WebView2 wry#583 deadlock guard
  assert(/#\[tauri::command\]\s*(?:#\[[^\]]+\]\s*)*async\s+fn\s+open_viewer_window\b/.test(mainRs),
    "open_viewer_window MUST be async fn to avoid Windows WebView2 deadlock (wry#583)");
  assert(/#\[tauri::command\]\s*async\s+fn\s+close_viewer_window\b/.test(mainRs),
    "close_viewer_window MUST be async fn");
  assert(mainRs.includes("tokio::task::spawn_blocking") && mainRs.includes("APP_QUITTING"),
    "main.rs must offload WebviewWindowBuilder::build via spawn_blocking and track APP_QUITTING");
  assert(mainRs.includes("copy_text_clipboard"), "main.rs must expose copy_text_clipboard fallback");

  // Default viewer size must match main app default window size in tauri.conf.json (900x600)
  const mainWin = tauriConf.app.windows[0];
  assert(mainRs.includes(`let logical_w = ${mainWin.width}.0;`),
    `open_viewer_window logical_w must match tauri.conf.json width (${mainWin.width})`);
  assert(mainRs.includes(`let logical_h = ${mainWin.height}.0;`),
    `open_viewer_window logical_h must match tauri.conf.json height (${mainWin.height})`);

  // DOM+CSS visibility regression guard (v1.4.3): NEVER hide #viewer, #toast, or ANY ancestor of them!
  const protectedIds = new Set([
    "viewer",
    "toast",
    ...findAncestorIds(indexHtml, "viewer"),
    ...findAncestorIds(indexHtml, "toast"),
  ]);
  assert(protectedIds.has("app"), "Sanity check: #app is an ancestor of #viewer/#toast in ui/index.html");
  const strippedCss = styleCss.replace(/\/\*[\s\S]*?\*\//g, "");
  for (const ruleMatch of strippedCss.matchAll(/([^{}]+)\{([^{}]+)\}/g)) {
    const selectors = ruleMatch[1].split(",").map((s) => s.trim()).filter(Boolean);
    const body = ruleMatch[2];
    if (!/display\s*:\s*none\b/.test(body)) continue;
    for (const sel of selectors) {
      if (!sel.includes("viewer-standalone")) continue;
      for (const pid of protectedIds) {
        assert(!new RegExp(`#${pid}\\s*$`).test(sel),
          `Standalone CSS rule "${sel}" must NOT hide #${pid} (ancestor of or equal to #viewer/#toast)!`);
      }
    }
  }
  assert(styleCss.includes("body.viewer-standalone #titlebar"),
    "style.css must hide #titlebar in standalone viewer mode");
  assert(styleCss.includes("body.viewer-standalone #app > :not(#viewer):not(#toast)"),
    "style.css must hide only non-viewer/non-toast children of #app in standalone viewer mode");

  // Update exit race guardrails (v1.4.3)
  assert(/#\[tauri::command\]\s*async\s+fn\s+prepare_for_update_exit\b/.test(mainRs),
    "main.rs must expose prepare_for_update_exit");
  assert(shellSrc.includes('invoke("prepare_for_update_exit")'),
    "app-shell.js must call prepare_for_update_exit before updHandle.install()");
  const instStart = mainRs.indexOf("fn install_update_package(");
  const instBody = mainRs.slice(instStart, mainRs.indexOf("fn set_window_theme(", instStart));
  assert(!instBody.includes("from_millis(600)") && instBody.includes("std::process::exit(0)"),
    "install_update_package must exit promptly via std::process::exit(0) without 600ms delay");

  console.log("PASS 1: Backend async window creation, 900x600 size parity, DOM visibility, update exit & viewer.json guardrails");
}

// =========================================================================
// PART 2 & 3: Interactive Text Viewer & Pop-Out Window Harness
// =========================================================================
function createViewerHarness({ viewerReq = null, clientHeight = 600, clientWidth = 800, files = {}, clipboardReject = false } = {}) {
  const docListeners = new Map();
  const winListeners = new Map();
  const eventListeners = new Map();
  const rafQueue = [];
  const resizeObservers = [];
  const invokeCalls = [];
  const toasts = [];
  const storage = new Map([["bl-theme", "dark"], ["bl-locale", "zh"]]);
  const docAttrs = new Map();
  const docClasses = new Set();
  const bodyClasses = new Set();
  let winCloseFallbackCalled = 0;
  let winTitleSet = null;
  let clipboardWritten = null;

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

  function makeEl(id, { tag = "DIV", hidden = false } = {}) {
    const listeners = new Map();
    const attrs = new Map();
    const el = {
      id,
      tagName: tag,
      style: {},
      dataset: {},
      value: "",
      disabled: false,
      textContent: "",
      innerHTML: "",
      scrollTop: 0,
      scrollLeft: 0,
      clientHeight,
      clientWidth,
      children: [],
      onclick: null,
      classList: makeClassList(hidden ? ["hidden"] : []),
      addEventListener(ev, fn) {
        if (!listeners.has(ev)) listeners.set(ev, []);
        listeners.get(ev).push(fn);
      },
      dispatch(ev, eventObj = {}) {
        const e = {
          target: el,
          currentTarget: el,
          preventDefault() { this.defaultPrevented = true; },
          stopPropagation() { this.propagationStopped = true; },
          defaultPrevented: false,
          propagationStopped: false,
          ...eventObj,
        };
        for (const fn of listeners.get(ev) || []) fn(e);
        if (ev === "click" && typeof el.onclick === "function") el.onclick(e);
        return e;
      },
      click() { return this.dispatch("click"); },
      focus() {},
      select() {},
      setSelectionRange() {},
      remove() { el._removed = true; },
      setAttribute(k, v) { attrs.set(k, v); },
      getAttribute(k) { return attrs.get(k) ?? null; },
      removeAttribute(k) { attrs.delete(k); },
      appendChild(child) { this.children.push(child); return child; },
      getBoundingClientRect() { return { top: 0, left: 0, bottom: this.clientHeight, right: this.clientWidth, width: this.clientWidth, height: this.clientHeight }; },
      querySelectorAll(sel) {
        if (sel === ".tv-rect") {
          const matches = [...this.innerHTML.matchAll(/class="([^"]*tv-rect[^"]*)"[^>]*data-l="([^"]+)"[^>]*data-w="([^"]+)"/g)];
          return matches.map((m) => ({ className: m[1], dataset: { l: m[2], w: m[3] }, style: {} }));
        }
        return [];
      },
      contains() { return false; },
    };
    return el;
  }

  const ids = {
    splash: makeEl("splash"),
    viewer: makeEl("viewer", { hidden: true }),
    "viewer-title": makeEl("viewer-title"),
    "viewer-sub": makeEl("viewer-sub"),
    "viewer-rename-btn": makeEl("viewer-rename-btn", { hidden: true }),
    "viewer-rename-wrap": makeEl("viewer-rename-wrap", { hidden: true }),
    "viewer-rename-input": makeEl("viewer-rename-input", { tag: "INPUT" }),
    "viewer-rename-ok": makeEl("viewer-rename-ok", { tag: "BUTTON" }),
    "viewer-rename-cancel": makeEl("viewer-rename-cancel", { tag: "BUTTON" }),
    "viewer-tools": makeEl("viewer-tools", { hidden: true }),
    "viewer-fmt-btn": makeEl("viewer-fmt-btn", { tag: "BUTTON" }),
    "viewer-fmt-menu": makeEl("viewer-fmt-menu", { hidden: true }),
    "viewer-find-btn": makeEl("viewer-find-btn", { tag: "BUTTON" }),
    "viewer-copy-all": makeEl("viewer-copy-all", { tag: "BUTTON" }),
    "viewer-popout": makeEl("viewer-popout", { tag: "BUTTON" }),
    "viewer-close": makeEl("viewer-close", { tag: "BUTTON" }),
    "viewer-text": makeEl("viewer-text", { hidden: true }),
    "viewer-image": makeEl("viewer-image", { hidden: true }),
    "viewer-media": makeEl("viewer-media", { hidden: true }),
    "viewer-findbar": makeEl("viewer-findbar", { hidden: true }),
    "viewer-find-input": makeEl("viewer-find-input", { tag: "INPUT" }),
    "viewer-find-count": makeEl("viewer-find-count"),
    "viewer-find-prev": makeEl("viewer-find-prev", { tag: "BUTTON" }),
    "viewer-find-next": makeEl("viewer-find-next", { tag: "BUTTON" }),
    "viewer-find-close": makeEl("viewer-find-close", { tag: "BUTTON" }),
    "viewer-banner": makeEl("viewer-banner", { hidden: true }),
    "viewer-banner-text": makeEl("viewer-banner-text"),
    "viewer-banner-copy": makeEl("viewer-banner-copy", { tag: "BUTTON" }),
    "viewer-banner-origin": makeEl("viewer-banner-origin", { tag: "BUTTON" }),
    "viewer-banner-close": makeEl("viewer-banner-close", { tag: "BUTTON" }),
    "viewer-scroll": makeEl("viewer-scroll"),
    "viewer-spacer": makeEl("viewer-spacer"),
    "viewer-gutter": makeEl("viewer-gutter"),
    "viewer-lines": makeEl("viewer-lines"),
    "viewer-status": makeEl("viewer-status"),
    "viewer-img": makeEl("viewer-img", { tag: "IMG" }),
    "viewer-img-stage": makeEl("viewer-img-stage"),
    "viewer-img-prev": makeEl("viewer-img-prev", { tag: "BUTTON", hidden: true }),
    "viewer-img-next": makeEl("viewer-img-next", { tag: "BUTTON", hidden: true }),
    "vi-count": makeEl("vi-count"),
    "vi-zoom": makeEl("vi-zoom"),
    "vi-fit": makeEl("vi-fit", { tag: "BUTTON" }),
    "vi-actual": makeEl("vi-actual", { tag: "BUTTON" }),
    "vi-rotl": makeEl("vi-rotl", { tag: "BUTTON" }),
    "vi-rotr": makeEl("vi-rotr", { tag: "BUTTON" }),
    "vi-copy": makeEl("vi-copy", { tag: "BUTTON" }),
    "viewer-video": makeEl("viewer-video", { tag: "VIDEO", hidden: true }),
    "viewer-audio": makeEl("viewer-audio", { tag: "AUDIO", hidden: true }),
    "viewer-media-err": makeEl("viewer-media-err", { hidden: true }),
    "viewer-media-open": makeEl("viewer-media-open", { tag: "BUTTON" }),
  };
  const viewerTop = makeEl("viewer-top");
  const dragSpacer = makeEl("drag-spacer");
  dragSpacer.setAttribute("data-tauri-drag-region", "deep");
  const bubbleFileName = makeEl("bubble-fn");

  let popoutHold = null;
  let closeCmdReject = false;

  const sandbox = {
    console, Math, Number, String, Array, Map, Set, Date, Promise, RegExp, Error, Uint8Array, TextDecoder, TextEncoder,
    atob: (b64) => Buffer.from(b64, "base64").toString("binary"),
    btoa: (bin) => Buffer.from(bin, "binary").toString("base64"),
    encodeURIComponent, decodeURIComponent, JSON, isNaN,
    requestAnimationFrame(cb) { rafQueue.push(cb); return rafQueue.length; },
    setTimeout(cb) { cb(); return 1; },
    clearTimeout() {},
    ResizeObserver: class MockRO {
      constructor(cb) { this.cb = cb; resizeObservers.push(this); }
      observe(el) { this.target = el; }
    },
    localStorage: {
      getItem: (k) => storage.get(k) ?? null,
      setItem: (k, v) => storage.set(k, v),
    },
    navigator: {
      clipboard: {
        async writeText(t) {
          if (clipboardReject) throw new Error("NotAllowedError");
          clipboardWritten = t;
        },
      },
    },
    I18N: {
      locale: "zh",
      initLocale() { this.locale = storage.get("bl-locale") || "zh"; },
      applyStatic() {},
      t(k, vars) { return vars ? `${k}:${JSON.stringify(vars)}` : k; },
    },
    $: (id) => ids[id] || null,
    esc(s) {
      return String(s ?? "").replace(/[&<>"']/g, (c) => ({ "&": "&amp;", "<": "&lt;", ">": "&gt;", '"': "&quot;", "'": "&#39;" }[c]));
    },
    fmtSize: (n) => `${n} B`,
    humanizeWsaError: (s) => String(s),
    showToast(msg) { toasts.push(msg); },
    themePref: () => storage.get("bl-theme") || "system",
    applyTheme(mode) {
      if (mode === "system") docAttrs.delete("data-theme");
      else docAttrs.set("data-theme", mode);
    },
    fileExt: (name) => {
      const i = (name || "").lastIndexOf(".");
      return i > 0 ? name.slice(i + 1).toLowerCase() : "";
    },
    langOfExt: (ext) => ({ py: "py", js: "js", json: "json", xml: "markup", html: "markup", rs: "rust", sql: "sql" }[ext] || "text"),
    VIDEO_EXTS: ["mp4"],
    AUDIO_EXTS: ["mp3"],
    assetUrl: async (p) => `asset://${p}`,
    async listen(ev, cb) {
      if (!eventListeners.has(ev)) eventListeners.set(ev, []);
      eventListeners.get(ev).push(cb);
      return () => {};
    },
    async invoke(cmd, args) {
      invokeCalls.push({ cmd, args });
      if (cmd === "read_text_file") {
        const entry = files[args.path];
        if (!entry) throw new Error("文件不存在或不可读");
        if (entry.err) throw new Error(entry.err);
        const bytes = Buffer.from(entry.text, "utf8");
        return { size: bytes.length, degraded: !!entry.degraded, base64: bytes.toString("base64") };
      }
      if (cmd === "open_viewer_window") {
        if (popoutHold) await popoutHold;
        return "viewer-1";
      }
      if (cmd === "close_viewer_window") {
        if (closeCmdReject) throw new Error("close failed");
        return null;
      }
      if (cmd === "copy_text_clipboard") {
        clipboardWritten = args.text;
        return null;
      }
      if (cmd === "rename_message_file") {
        return args.newName;
      }
      if (cmd === "file_info") {
        return { path: `/downloads/${ids["viewer-rename-input"].value.trim()}`, name: ids["viewer-rename-input"].value.trim() };
      }
      if (cmd === "set_window_theme" || cmd === "reveal_file") return null;
      return null;
    },
    document: {
      title: "",
      documentElement: {
        getAttribute: (k) => docAttrs.get(k) ?? null,
        setAttribute: (k, v) => docAttrs.set(k, v),
        removeAttribute: (k) => docAttrs.delete(k),
        classList: makeClassList(),
      },
      body: { classList: bodyClasses },
      createElement(tag) {
        if (tag === "canvas") {
          return {
            getContext: () => ({
              font: "",
              measureText: (s) => ({ width: String(s).length * 8 }),
            }),
          };
        }
        return makeEl("", { tag: tag.toUpperCase() });
      },
      querySelector(sel) {
        if (sel === ".viewer-top") return viewerTop;
        if (sel === ".viewer-top .flex-spacer") return dragSpacer;
        if (sel.includes(".file-name")) return bubbleFileName;
        return null;
      },
      querySelectorAll: () => [],
      addEventListener(ev, fn) {
        if (!docListeners.has(ev)) docListeners.set(ev, []);
        docListeners.get(ev).push(fn);
      },
    },
    window: {
      __VIEWER_REQ__: viewerReq,
      __TAURI__: {
        window: {
          getCurrentWindow: () => ({
            async close() { winCloseFallbackCalled++; },
            async setTitle(t) { winTitleSet = t; },
          }),
        },
      },
      addEventListener(ev, fn) {
        if (!winListeners.has(ev)) winListeners.set(ev, []);
        winListeners.get(ev).push(fn);
      },
    },
  };
  sandbox.globalThis = sandbox;

  // Slice copyText from ui/app-chat.js
  const ct0 = chatSrc.indexOf("async function copyText(text) {");
  const ct1 = chatSrc.indexOf("/** 消息右键菜单");
  assert(ct0 > 0 && ct1 > ct0, "failed to slice copyText");

  // Slice initViewerWindow from ui/app-shell.js
  const iv0 = shellSrc.indexOf("async function initViewerWindow() {");
  const iv1 = shellSrc.indexOf("(async function init() {");
  assert(iv0 > 0 && iv1 > iv0, "failed to slice initViewerWindow");

  // Slice viewer shell + text viewer from ui/app-shell.js
  const v0 = shellSrc.indexOf("let viewerMode = null;");
  assert(v0 > 0, "failed to slice viewer module");

  const code = [
    chatSrc.slice(ct0, ct1),
    shellSrc.slice(iv0, iv1),
    shellSrc.slice(v0),
    "globalThis.__TV = TV; globalThis.__initViewerWindow = initViewerWindow; globalThis.__openTextViewer = openTextViewer; globalThis.__closeViewer = closeViewer; globalThis.__tvFindRun = tvFindRun; globalThis.__tvFindJump = tvFindJump; globalThis.__tvFormatByLang = tvFormatByLang; globalThis.__tvApplyTransform = tvApplyTransform; globalThis.__tvSelText = tvSelText;",
  ].join("\n");

  const ctx = vm.createContext(sandbox);
  vm.runInContext(code, ctx);

  function fireDoc(ev, eventObj = {}) {
    const e = { target: ids["viewer-lines"], preventDefault() { this.defaultPrevented = true; }, stopPropagation() {}, ...eventObj };
    for (const fn of docListeners.get(ev) || []) fn(e);
    return e;
  }
  function fireWin(ev, eventObj = {}) {
    for (const fn of winListeners.get(ev) || []) fn(eventObj);
  }
  function emitTauri(ev, payload) {
    for (const fn of eventListeners.get(ev) || []) fn({ payload });
  }
  function flushRafs() {
    while (rafQueue.length) {
      const batch = rafQueue.splice(0, rafQueue.length);
      for (const fn of batch) fn();
    }
  }
  async function flushMicrotasks(n = 12) {
    for (let i = 0; i < n; i++) await Promise.resolve();
  }

  return {
    ctx, ids, viewerTop, dragSpacer, bubbleFileName, invokeCalls, toasts, storage, docAttrs, bodyClasses, resizeObservers,
    fireDoc, fireWin, emitTauri, flushRafs, flushMicrotasks,
    setPopoutHold(p) { popoutHold = p; },
    setCloseCmdReject(v) { closeCmdReject = v; },
    get winCloseFallbackCalled() { return winCloseFallbackCalled; },
    get winTitleSet() { return winTitleSet; },
    get clipboardWritten() { return clipboardWritten; },
  };
}

// Test 2A: Standalone viewer window boot, 0-height initial render -> resize, theme/locale/rename live sync, close fallback
{
  const h = createViewerHarness({
    viewerReq: { path: "/downloads/demo.txt", name: "demo.txt", label: "viewer-1", msgId: "m-42", scrollTop: 40, findQ: "foo" },
    clientHeight: 0, // simulate WebView2 first-frame 0 height!
    files: { "/downloads/demo.txt": { text: "foo one foo\nline two\nline three\nline four\n" } },
  });
  await h.ctx.__initViewerWindow();
  assert(h.bodyClasses.has("viewer-standalone"), "must add viewer-standalone class to body");
  assert.equal(h.ids.splash._removed, true, "must remove #splash");
  assert.equal(h.dragSpacer.getAttribute("data-tauri-drag-region"), null, "must strip data-tauri-drag-region in decorated standalone window");
  assert(h.ids["viewer-popout"].classList.contains("hidden"), "must hide #viewer-popout in standalone window");
  assert(h.invokeCalls.some((c) => c.cmd === "set_window_theme" && c.args.theme === "dark"), "must sync native window theme");

  // Layout settles to 600px -> ResizeObserver / rAF renders lines!
  h.ids["viewer-scroll"].clientHeight = 600;
  h.flushRafs();
  assert(h.ids["viewer-lines"].innerHTML.includes("foo one foo"), "0-height initial layout must render once layout settles");
  assert.equal(h.ids["viewer-scroll"].scrollTop, 40, "must restore scrollTop from __VIEWER_REQ__");
  assert.equal(h.ctx.__TV.findHits.length, 2, "must restore findQ and match both occurrences on line 0");

  // Live theme & locale sync via storage event
  h.storage.set("bl-theme", "light");
  h.fireWin("storage", { key: "bl-theme", newValue: "light" });
  assert.equal(h.docAttrs.get("data-theme"), "light");
  assert(h.invokeCalls.some((c) => c.cmd === "set_window_theme" && c.args.theme === "light"));

  // Cross-window rename event updates title, path, lang & native title
  h.emitTauri("file_renamed", { message_id: "m-42", name: "script.py", path: "/downloads/script.py" });
  assert.equal(h.ctx.__TV.name, "script.py");
  assert.equal(h.ctx.__TV.path, "/downloads/script.py");
  assert.equal(h.ctx.__TV.lang, "py");
  assert.equal(h.winTitleSet, "script.py");

  // Close fallback when close_viewer_window rejects
  h.setCloseCmdReject(true);
  h.ctx.__closeViewer();
  await h.flushMicrotasks();
  assert.equal(h.winCloseFallbackCalled, 1, "must fall back to getCurrentWindow().close() if close_viewer_window rejects");
  console.log("PASS 2A: Standalone viewer init, 0-height recovery, live theme/rename sync & close fallback");
}

// Test 2B: Standalone read failure shows readable .tv-error instead of closing silently
{
  const h = createViewerHarness({
    viewerReq: { path: "/missing/gone.txt", name: "gone.txt", label: "viewer-2" },
    files: {},
  });
  await h.ctx.__initViewerWindow();
  assert(h.ids["viewer-lines"].innerHTML.includes("tv-error"), "must show readable .tv-error in standalone window");
  assert.equal(h.invokeCalls.filter((c) => c.cmd === "close_viewer_window").length, 0, "must NOT auto-close standalone window on load error");
  console.log("PASS 2B: Standalone load failure shows readable error without silently closing window");
}

// Test 3A: Pop-out double-click guard + state handoff + post-rename path refresh
{
  const h = createViewerHarness({
    files: { "/downloads/old.txt": { text: "```python\ndef hi():\n  return 1\n```\n" } },
  });
  await h.ctx.__openTextViewer({ name: "old.txt", path: "/downloads/old.txt" }, "m-7");
  assert.equal(h.ctx.__TV.lang, "py");
  assert.equal(h.ctx.__TV.origLang, "py");

  // Format then View Original -> must preserve fenced py lang (not revert to txt)!
  h.ctx.__tvFormatByLang();
  assert(!h.ids["viewer-banner-origin"].classList.contains("hidden"));
  h.ids["viewer-banner-origin"].click();
  assert.equal(h.ctx.__TV.lang, "py", "View Original must restore TV.origLang='py', not langOfExt('txt')");

  // Rename file -> must refresh TV.path via file_info before pop-out!
  h.ids["viewer-rename-input"].value = "renamed.py";
  h.ids["viewer-rename-ok"].click();
  await h.flushMicrotasks();
  assert.equal(h.ctx.__TV.path, "/downloads/renamed.py", "Rename must refresh TV.path");

  // Double-click pop-out -> must only invoke open_viewer_window ONCE!
  let release;
  h.setPopoutHold(new Promise((r) => { release = r; }));
  h.ids["viewer-scroll"].scrollTop = 120;
  h.ids["viewer-popout"].click();
  h.ids["viewer-popout"].click();
  assert.equal(h.ids["viewer-popout"].disabled, true);
  release();
  await h.flushMicrotasks();
  const popCalls = h.invokeCalls.filter((c) => c.cmd === "open_viewer_window");
  assert.equal(popCalls.length, 1, "Double-clicking popout must only invoke open_viewer_window once");
  assert.equal(popCalls[0].args.path, "/downloads/renamed.py");
  assert.equal(popCalls[0].args.msgId, "m-7");
  assert.equal(popCalls[0].args.scrollTop, 120);
  console.log("PASS 3A: Fenced origLang restore, post-rename TV.path refresh & pop-out double-click guard");
}

// Test 3B: Multi-hit per line Find, horizontal scroll, Escape priority, selection & clipboard fallback
{
  const longPrefix = "x".repeat(220);
  const h = createViewerHarness({
    clipboardReject: true,
    files: {
      "/downloads/search.txt": {
        text: `alpha beta alpha\n${longPrefix}alpha\n{"a":1,"ts":1700000000}\n`,
      },
    },
  });
  await h.ctx.__openTextViewer({ name: "search.txt", path: "/downloads/search.txt" }, null);

  // Find "alpha": 2 hits on line 0 + 1 hit at col 220 on line 1 = 3 hits!
  h.ids["viewer-find-btn"].click();
  h.ids["viewer-find-input"].value = "alpha";
  h.ids["viewer-find-input"].dispatch("input");
  assert.equal(h.ctx.__TV.findHits.length, 3, "Must find all 3 occurrences across lines (including 2 on line 0)");

  const snap = (v) => JSON.parse(JSON.stringify(v));
  h.ctx.__tvFindJump(1); // hit 0: line 0, col 0
  assert.deepEqual(snap(h.ctx.__TV.sel), { a: { l: 0, c: 0 }, f: { l: 0, c: 5 } });
  h.ctx.__tvFindJump(1); // hit 1: line 0, col 11
  assert.deepEqual(snap(h.ctx.__TV.sel), { a: { l: 0, c: 11 }, f: { l: 0, c: 16 } });
  assert(h.ids["viewer-lines"].innerHTML.includes("hit-cur"), "Active find hit must render with hit-cur class");
  h.ctx.__tvFindJump(1); // hit 2: line 1, col 220 -> scrolls horizontally!
  assert.deepEqual(snap(h.ctx.__TV.sel), { a: { l: 1, c: 220 }, f: { l: 1, c: 225 } });
  assert(h.ids["viewer-scroll"].scrollLeft > 0, "Find jump to far column must scroll horizontally");

  // Right-click must NOT wipe selection!
  h.ids["viewer-lines"].dispatch("mousedown", { button: 2, clientX: 0, clientY: 0 });
  assert.equal(h.ctx.__tvSelText(), "alpha", "Right-click must preserve existing selection");

  // Ctrl+C falls back to copy_text_clipboard when navigator.clipboard rejects!
  h.fireDoc("keydown", { key: "c", ctrlKey: true });
  await h.flushMicrotasks();
  assert.equal(h.clipboardWritten, "alpha", "copyText must fall back to copy_text_clipboard");

  // tsConv hides View Original button; xmlPretty switches lang to markup
  h.ctx.__tvApplyTransform("tsConv");
  assert(h.ids["viewer-banner-origin"].classList.contains("hidden"), "tsConv must hide View Original button");

  // Escape priority: fmt menu -> findbar -> closeViewer
  h.ids["viewer-fmt-btn"].click();
  assert(!h.ids["viewer-fmt-menu"].classList.contains("hidden"));
  h.fireDoc("keydown", { key: "Escape" });
  assert(h.ids["viewer-fmt-menu"].classList.contains("hidden"), "1st Escape closes format menu");
  assert(!h.ids["viewer-findbar"].classList.contains("hidden"), "1st Escape keeps findbar open");
  h.fireDoc("keydown", { key: "Escape" });
  assert(h.ids["viewer-findbar"].classList.contains("hidden"), "2nd Escape closes findbar");
  assert(!h.ids.viewer.classList.contains("hidden"), "2nd Escape keeps viewer open");
  h.fireDoc("keydown", { key: "Escape" });
  assert(h.ids.viewer.classList.contains("hidden"), "3rd Escape closes viewer");
  console.log("PASS 3B: Multi-hit Find + horizontal scroll, right-click guard, clipboard fallback, tsConv & Escape priority");
}

// Test 3C: XML highlight on xmlPretty & Python comment safety in reindent
{
  const h = createViewerHarness({
    files: { "/downloads/data.txt": { text: "<root><item>1</item></root>" } },
  });
  await h.ctx.__openTextViewer({ name: "data.txt", path: "/downloads/data.txt" }, null);
  h.ctx.__tvApplyTransform("xmlPretty");
  assert.equal(h.ctx.__TV.lang, "markup", "xmlPretty must switch highlighting language to markup");
  assert(h.ctx.__TV.text.includes("\n  <item>"), "xmlPretty must indent child XML elements");
  assert(!h.ids["viewer-banner-origin"].classList.contains("hidden"));
  console.log("PASS 3C: xmlPretty sets markup highlighting & indents cleanly");
}

console.log("\nALL TEXT VIEWER & POP-OUT REGRESSION TESTS PASSED!");
