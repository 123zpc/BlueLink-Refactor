/**
 * 前端主题扫掠与消息定位回归测试（v1.4.0 / v1.4.1）：
 * - PART 1 (ui/app-shell.js): 零重捕 C1 连续反向扫掠、1 帧无缝卸载、Muse #3 resize/尺寸校验、
 *   以及 O3 qa366log 已删除（主题切换零诊断日志）。
 * - PART 2 (ui/app-core.js): smoothCenterElement 实时跟踪单程居中（零过冲回弹）、边界夹紧、
 *   用户滚轮中断与清理、locatePreserveAnchor 锚定防漂移。
 * - PART 3 (ui/app-core.js + ui/boot-theme.js + ui/index.html):
 *   O1 跨设备会话冷定位切换与草稿恢复、O2 list_messages_around 突破 2000 条上限与全历史日期栏、
 *   O5 彩签小片建行同步渲染（零 get_message_category / 零 list_messages_by_category IPC）、
 *   O7 冷启动首屏主题预同步防深色闪白。
 */
import fs from "node:fs";
import vm from "node:vm";
import assert from "node:assert/strict";

const shellSrc = fs.readFileSync("ui/app-shell.js", "utf8");
const coreSrc = fs.readFileSync("ui/app-core.js", "utf8");
const bootThemeSrc = fs.readFileSync("ui/boot-theme.js", "utf8");
const indexHtml = fs.readFileSync("ui/index.html", "utf8");

// =========================================================================
// PART 1: Fluid Zero-Recapture Snapshot Veil Tests (ui/app-shell.js)
// =========================================================================
function createVeilHarness({ dpr = 1.5, innerWidth = 1280, innerHeight = 800, captureDelayMs = 20, captureW = 1920, captureH = 1200, captureErr = null } = {}) {
  let nowMs = 1000;
  let nextRafId = 1;
  const rafMap = new Map();
  let nextUrlId = 1;
  const activeUrls = new Set();
  const resizeListeners = [];
  let invokeCount = 0;
  let lastCapResolve = null;

  const docAttrs = new Map([["data-theme", "light"]]);
  const docClasses = new Set();
  const bodyChildren = [];
  const logs = [];
  const verboseLogs = [];
  const storage = new Map();

  function makeEl(tag, id = "") {
    return {
      tagName: tag.toUpperCase(),
      id,
      style: {},
      children: [],
      parentNode: null,
      classList: {
        _s: new Set(),
        toggle(c, on) { if (on) this._s.add(c); else this._s.delete(c); },
        add(c) { this._s.add(c); },
        remove(c) { this._s.delete(c); },
        contains(c) { return this._s.has(c); },
      },
      appendChild(child) { child.parentNode = this; this.children.push(child); return child; },
      remove() {
        if (this.parentNode) {
          const arr = this.parentNode.children;
          const idx = arr.indexOf(this);
          if (idx >= 0) arr.splice(idx, 1);
          this.parentNode = null;
        }
      },
      querySelector() { return null; },
      querySelectorAll() { return []; },
      setAttribute() {},
      addEventListener() {},
      dataset: {},
    };
  }

  const body = makeEl("body");
  body.children = bodyChildren;
  const tbTheme = makeEl("button", "tb-theme");

  let curInnerW = innerWidth, curInnerH = innerHeight;
  let capW = captureW, capH = captureH;
  let manualCaptureHold = false;

  const sandbox = {
    console,
    Math, Number, String, Array, Map, Set, WeakMap, Promise, Error, Uint8Array, ArrayBuffer, Blob,
    performance: { now: () => nowMs },
    requestAnimationFrame(cb) {
      const id = nextRafId++;
      rafMap.set(id, cb);
      return id;
    },
    cancelAnimationFrame(id) { rafMap.delete(id); },
    setTimeout(cb) { cb(); return 1; },
    clearTimeout() {},
    localStorage: {
      getItem: (k) => storage.get(k) ?? null,
      setItem: (k, v) => storage.set(k, v),
    },
    URL: {
      createObjectURL() {
        const u = "blob:snap-" + (nextUrlId++);
        activeUrls.add(u);
        return u;
      },
      revokeObjectURL(u) { activeUrls.delete(u); },
    },
    Image: class MockImage {
      constructor() { this.style = {}; this.naturalWidth = 0; this.naturalHeight = 0; }
      async decode() {
        this.naturalWidth = capW;
        this.naturalHeight = capH;
      }
    },
    Element: class MockElement {},
    document: {
      documentElement: {
        getAttribute: (k) => docAttrs.get(k) ?? null,
        setAttribute: (k, v) => docAttrs.set(k, v),
        removeAttribute: (k) => docAttrs.delete(k),
        classList: {
          add: (c) => docClasses.add(c),
          remove: (c) => docClasses.delete(c),
          contains(c) { return docClasses.has(c); },
        },
      },
      body,
      createElement: (t) => makeEl(t),
      getElementById: (id) => (id === "tb-theme" ? tbTheme : null),
      querySelectorAll: () => [],
      addEventListener() {},
    },
    window: {
      devicePixelRatio: dpr,
      get innerWidth() { return curInnerW; },
      get innerHeight() { return curInnerH; },
      matchMedia: () => ({ matches: false, addEventListener() {} }),
      addEventListener(ev, fn) { if (ev === "resize") resizeListeners.push(fn); },
    },
    $: (id) => (id === "tb-theme" ? tbTheme : null),
    I18N: { t: (k) => k },
    invoke: async (cmd, args) => {
      if (cmd === "log_frontend") { logs.push(args.msg); return; }
      if (cmd === "log_frontend_verbose") { verboseLogs.push(args.msg); return; }
      if (cmd === "capture_window_snapshot") {
        invokeCount++;
        if (captureErr) throw new Error(captureErr);
        if (manualCaptureHold) {
          await new Promise((res) => { lastCapResolve = res; });
        }
        nowMs += captureDelayMs;
        return new Uint8Array(64).buffer;
      }
      return null;
    },
    applyTheme(mode) {
      if (mode === "system") docAttrs.delete("data-theme");
      else docAttrs.set("data-theme", mode);
    },
    thCentroidBegin() {},
    thCentroidSync() {},
    syncVeilThemeBtn() {},
    syncVeilThemeRays() {},
    thShapeSnap() {},
    thShapeSchedule() {},
    veilSyncLive() {},
    veilBuildOverlay() { const el = makeEl("div", "veil-overlay"); body.appendChild(el); return el; },
  };
  sandbox.globalThis = sandbox;

  const startIdx = shellSrc.indexOf("const VEIL_DUR_MS = 1200;");
  const endIdx = shellSrc.indexOf('document.querySelectorAll("#theme-seg button").forEach((b) =>\n  b.addEventListener("click", () => requestTheme(b.dataset.themeSet)));');
  assert(startIdx > 0 && endIdx > startIdx, "failed to slice veil section from ui/app-shell.js");
  const slice = shellSrc.slice(startIdx, endIdx) + "\nglobalThis.__Veil = Veil; globalThis.__requestTheme = requestTheme; globalThis.__veilSnapshotClip = veilSnapshotClip; globalThis.__domTheme = domTheme;\n";

  const ctx = vm.createContext(sandbox);
  vm.runInContext(slice, ctx);

  function stepRaf(dtMs) {
    nowMs += dtMs;
    const entries = [...rafMap.entries()];
    rafMap.clear();
    for (const [, cb] of entries) cb(nowMs);
  }
  async function flushMicrotasks(n = 8) {
    for (let i = 0; i < n; i++) await Promise.resolve();
  }
  function triggerResize(w, h) {
    curInnerW = w; curInnerH = h;
    for (const fn of resizeListeners) fn();
  }

  return {
    ctx,
    get Veil() { return ctx.__Veil; },
    requestTheme: (m) => ctx.__requestTheme(m),
    domTheme: () => ctx.__domTheme(),
    get invokeCount() { return invokeCount; },
    get activeUrls() { return activeUrls; },
    get bodyChildren() { return bodyChildren; },
    get storage() { return storage; },
    get logs() { return logs; },
    get verboseLogs() { return verboseLogs; },
    setManualHold(v) { manualCaptureHold = v; },
    releaseCapture() { if (lastCapResolve) { const r = lastCapResolve; lastCapResolve = null; r(); } },
    setCaptureSize(w, h) { capW = w; capH = h; },
    setWindowSize(w, h) { curInnerW = w; curInnerH = h; },
    stepRaf,
    flushMicrotasks,
    triggerResize,
    get now() { return nowMs; },
  };
}

// Test 1A: Normal full Light -> Dark sweep preserves exact 1.2s veilCurve & writes no diagnostic logs (O3)
{
  const h = createVeilHarness();
  h.requestTheme("dark");
  await h.flushMicrotasks();
  assert.equal(h.invokeCount, 1);
  assert.equal(h.domTheme(), "dark");
  assert.equal(h.Veil.snapSide, "cover");
  assert.equal(h.Veil.snapTheme, "light");
  h.stepRaf(600); // midpoint of 1200ms -> veilCurve(0.5) = 0.5
  assert(Math.abs(h.Veil.q - 0.5) < 1e-6, `Expected q=0.5 at 600ms, got ${h.Veil.q}`);
  h.stepRaf(600); // finish at 1200ms
  assert.equal(h.Veil.snapshot, null);
  assert.equal(h.activeUrls.size, 0);
  assert.equal(h.storage.get("bl-theme"), "dark");
  // O3: qa366log removed — theme switch must write to neither log_frontend nor log_frontend_verbose
  assert.equal(h.logs.length, 0, "theme switch must not write to permanent log_frontend");
  assert.equal(h.verboseLogs.length, 0, "qa366log removed: theme switch must not write to log_frontend_verbose either");
  console.log("PASS 1A: Normal 1.2s sweep preserves veilCurve, 1 capture, and O3 no diagnostic logging");
}

// Test 1B: Mid-sweep interrupt Light -> Dark -> Light (ZERO recapture, C1 smooth turnaround, 1-frame return)
{
  const h = createVeilHarness();
  h.requestTheme("dark");
  await h.flushMicrotasks();
  assert.equal(h.invokeCount, 1);

  for (let i = 0; i < 28; i++) h.stepRaf(16);
  const qBefore = h.Veil.q;
  const vBefore = h.Veil.v;
  assert(qBefore > 0.25 && qBefore < 0.45, `qBefore=${qBefore}`);
  assert(vBefore > 0.0005, `expected positive velocity before interrupt, got ${vBefore}`);

  h.requestTheme("light");
  assert.equal(h.invokeCount, 1, "Mid-sweep interrupt must NOT call CapturePreview again!");
  assert.equal(h.Veil.snapSide, "cover", "snapSide must remain cover");
  assert.equal(h.Veil.dir, "uncover");
  assert.equal(h.domTheme(), "dark");

  h.stepRaf(16);
  const qAfter1 = h.Veil.q;
  assert(qAfter1 > qBefore && qAfter1 - qBefore < 0.03, `Expected smooth C1 inertia step, qBefore=${qBefore} -> qAfter1=${qAfter1}`);

  let frames = 0;
  let maxQ = qAfter1;
  while (h.Veil.raf && frames < 100) {
    h.stepRaf(16);
    frames++;
    assert(h.Veil.q >= 0 && h.Veil.q <= 1, `q out of bounds: ${h.Veil.q}`);
    if (h.Veil.q > maxQ) maxQ = h.Veil.q;
  }
  assert(maxQ - qBefore < 0.07, `Braking overshoot should be gentle (<7%), got ${(maxQ - qBefore) * 100}%`);
  assert(frames < 60, `Proportional duration should be faster than 1.2s (75 frames), took ${frames} frames`);
  assert.equal(h.Veil.q, 0);
  assert.equal(h.Veil.snapFinishing, true);
  assert.equal(h.domTheme(), "light");
  assert.notEqual(h.Veil.snapshot, null);
  assert.equal(h.Veil.snapshot.style.clipPath, "none");

  h.stepRaf(16);
  assert.equal(h.Veil.snapFinishing, false);
  assert.equal(h.Veil.snapshot, null);
  assert.equal(h.activeUrls.size, 0);
  assert.equal(h.storage.get("bl-theme"), "light");
  console.log(`PASS 1B: Fluid mid-sweep interrupt (0 recaptures, +${((maxQ - qBefore) * 100).toFixed(1)}% C1 braking, ${frames * 16}ms return)`);
}

// Test 1C: Rapid quadruple interrupt (L->D->L->D->L) + interrupt during snapFinishing frame
{
  const h = createVeilHarness();
  h.requestTheme("dark");
  await h.flushMicrotasks();
  for (let i = 0; i < 25; i++) h.stepRaf(16);
  h.requestTheme("light");
  for (let i = 0; i < 10; i++) h.stepRaf(16);
  h.requestTheme("dark");
  for (let i = 0; i < 20; i++) h.stepRaf(16);
  h.requestTheme("light");
  while (h.Veil.raf) h.stepRaf(16);
  assert.equal(h.Veil.snapFinishing, true);
  assert.equal(h.invokeCount, 1, "4 interrupts must still only invoke CapturePreview ONCE!");

  h.requestTheme("dark");
  assert.equal(h.invokeCount, 1, "Interrupt during snapFinishing must reuse mounted snapshot!");
  assert.equal(h.Veil.snapFinishing, false);
  assert.equal(h.domTheme(), "dark");
  while (h.Veil.raf) h.stepRaf(16);
  assert.equal(h.Veil.snapshot, null);
  assert.equal(h.domTheme(), "dark");
  assert.equal(h.activeUrls.size, 0);
  assert.equal(h.storage.get("bl-theme"), "dark");
  console.log("PASS 1C: Quadruple rapid interrupt + snapFinishing re-trigger (1 capture total, 0 leaks)");
}

// Test 1D: Muse #3 — resize during snapPending & resize race mismatch
{
  const h = createVeilHarness();
  h.setManualHold(true);
  h.requestTheme("dark");
  assert.equal(h.Veil.snapPending, true);
  h.triggerResize(1000, 700);
  assert.equal(h.Veil.snapPending, false);
  assert.equal(h.domTheme(), "dark");
  h.releaseCapture();
  await h.flushMicrotasks();
  assert.equal(h.Veil.snapshot, null, "Stale capture must NOT mount after resize");
  assert.equal(h.activeUrls.size, 0, "Stale blob URL must be revoked");

  const h2 = createVeilHarness({ innerWidth: 1280, innerHeight: 800, captureW: 1500, captureH: 900, dpr: 1.5 });
  h2.requestTheme("dark");
  await h2.flushMicrotasks();
  assert.equal(h2.Veil.snapshot, null, "Dimension-mismatched snapshot must be rejected");
  assert.equal(h2.domTheme(), "dark");
  assert.equal(h2.activeUrls.size, 0);
  console.log("PASS 1D: Resize during snapPending & size-mismatch guard work cleanly");
}

// =========================================================================
// PART 2: Message Jump Anti-Overshoot Tests (ui/app-core.js)
// =========================================================================
function createScrollHarness({ rowRealHeights, placeholderH = 72, clientHeight = 600, initialScrollTop = 0 }) {
  let nowMs = 1000;
  const rafQueue = [];

  const container = {
    scrollTop: initialScrollTop,
    clientHeight,
    style: { overflowAnchor: "" },
    children: [],
    _listeners: new Map(),
    addEventListener(ev, fn) {
      if (!this._listeners.has(ev)) this._listeners.set(ev, new Set());
      this._listeners.get(ev).add(fn);
    },
    removeEventListener(ev, fn) {
      this._listeners.get(ev)?.delete(fn);
    },
    dispatchEvent(ev) {
      for (const fn of this._listeners.get(ev) || []) fn();
    },
    getBoundingClientRect() {
      return { top: 0, bottom: this.clientHeight, height: this.clientHeight };
    },
    get scrollHeight() {
      this._recomputeLayout();
      return this._totalH;
    },
    _recomputeLayout() {
      let y = 0;
      for (const row of this.children) {
        const curH = (row._measured || row.classList.contains("locate-warm")) ? row._realH : placeholderH;
        const inView = (y + curH >= this.scrollTop - 80) && (y <= this.scrollTop + this.clientHeight + 80);
        if (inView) row._measured = true;
        const h = (row._measured || row.classList.contains("locate-warm")) ? row._realH : placeholderH;
        row._top = y;
        row._h = h;
        y += h;
      }
      this._totalH = y;
    },
  };

  for (let i = 0; i < rowRealHeights.length; i++) {
    const classes = new Set(["msg-row"]);
    const row = {
      _idx: i,
      _realH: rowRealHeights[i],
      _measured: false,
      _top: 0,
      _h: placeholderH,
      isConnected: true,
      dataset: { mid: "m" + i },
      classList: {
        add(c) { classes.add(c); },
        remove(c) { classes.delete(c); },
        contains(c) { return classes.has(c); },
      },
      get previousElementSibling() { return i > 0 ? container.children[i - 1] : null; },
      get nextElementSibling() { return i + 1 < container.children.length ? container.children[i + 1] : null; },
      getBoundingClientRect() {
        container._recomputeLayout();
        const top = this._top - container.scrollTop;
        return { top, bottom: top + this._h, height: this._h };
      },
    };
    container.children.push(row);
  }
  container._recomputeLayout();

  const sandbox = {
    console, Math, Promise,
    state: { locateGen: 1 },
    performance: { now: () => nowMs },
    window: { matchMedia: () => ({ matches: false }) },
    requestAnimationFrame(cb) { rafQueue.push(cb); return rafQueue.length; },
  };
  sandbox.globalThis = sandbox;

  const s0 = coreSrc.indexOf("const LOCATE_BELOW_READY = 14;");
  const s1 = coreSrc.indexOf("/** QA 328：去掉 chunk 片段领头的假日期分隔");
  assert(s0 > 0 && s1 > s0, "failed to slice locate scroll helpers from ui/app-core.js");
  const slice = coreSrc.slice(s0, s1) + "\nglobalThis.__smoothCenterElement = smoothCenterElement; globalThis.__locatePreserveAnchor = locatePreserveAnchor; globalThis.__locateCenterGoal = locateCenterGoal;\n";
  const ctx = vm.createContext(sandbox);
  vm.runInContext(slice, ctx);

  async function runToCompletion(maxFrames = 120) {
    const trace = [container.scrollTop];
    for (let f = 0; f < maxFrames; f++) {
      await Promise.resolve();
      await Promise.resolve();
      if (!rafQueue.length) break;
      nowMs += 16;
      const q = rafQueue.splice(0, rafQueue.length);
      for (const cb of q) cb(nowMs);
      trace.push(container.scrollTop);
    }
    return trace;
  }

  return { container, ctx, runToCompletion, rafQueue };
}

// Test 2A: Scroll DOWN through 100 short messages (real 60px vs 72px placeholder = -1200px shrink!)
{
  const heights = Array.from({ length: 150 }, () => 60);
  const h = createScrollHarness({ rowRealHeights: heights, initialScrollTop: 0 });
  const target = h.container.children[110];
  const p = h.ctx.__smoothCenterElement(h.container, target, 1);
  const trace = await h.runToCompletion();
  await p;

  for (let i = 1; i < trace.length; i++) {
    assert(trace[i] >= trace[i - 1] - 0.5, `Overshoot/scroll-back detected on DOWN jump! frame ${i}: ${trace[i - 1]} -> ${trace[i]}`);
  }
  const r = target.getBoundingClientRect();
  const off = Math.abs((r.top + r.height / 2) - h.container.clientHeight / 2);
  assert(off <= 1.5, `Expected dead-center landing (<=1.5px), got off=${off.toFixed(2)}px`);
  assert(!target.classList.contains("locate-warm"));
  assert.equal(h.container.style.overflowAnchor, "");
  console.log(`PASS 2A: Scroll DOWN through 100 shrinking rows -> strictly monotonic (${trace.length} frames), off=${off.toFixed(2)}px`);
}

// Test 2B: Scroll UP from bottom through tall messages
{
  const heights = Array.from({ length: 150 }, (_, i) => (i % 3 === 0 ? 180 : 62));
  const h = createScrollHarness({ rowRealHeights: heights, initialScrollTop: 9500 });
  h.container.scrollTop = Math.max(0, h.container.scrollHeight - h.container.clientHeight);
  const target = h.container.children[25];
  const p = h.ctx.__smoothCenterElement(h.container, target, 1);
  const trace = await h.runToCompletion();
  await p;

  for (let i = 1; i < trace.length; i++) {
    assert(trace[i] <= trace[i - 1] + 0.5, `Overshoot/scroll-back detected on UP jump! frame ${i}: ${trace[i - 1]} -> ${trace[i]}`);
  }
  const r = target.getBoundingClientRect();
  const off = Math.abs((r.top + r.height / 2) - h.container.clientHeight / 2);
  assert(off <= 1.5, `Expected dead-center landing (<=1.5px), got off=${off.toFixed(2)}px`);
  assert(!target.classList.contains("locate-warm"));
  console.log(`PASS 2B: Scroll UP through mixed tall/short rows -> strictly monotonic (${trace.length} frames), off=${off.toFixed(2)}px`);
}

// Test 2C: Boundary clamping (row 0 at top, row 149 at bottom)
{
  const heights = Array.from({ length: 150 }, () => 64);
  const h = createScrollHarness({ rowRealHeights: heights, initialScrollTop: 4000 });
  const p0 = h.ctx.__smoothCenterElement(h.container, h.container.children[0], 1);
  await h.runToCompletion();
  await p0;
  assert.equal(h.container.scrollTop, 0);

  const pEnd = h.ctx.__smoothCenterElement(h.container, h.container.children[149], 1);
  await h.runToCompletion();
  await pEnd;
  const maxTop = h.container.scrollHeight - h.container.clientHeight;
  assert(Math.abs(h.container.scrollTop - maxTop) <= 1);
  console.log("PASS 2C: Top & bottom boundary clamping lands cleanly");
}

// Test 2D: User manual wheel aborts glide immediately & cleans up
{
  const heights = Array.from({ length: 150 }, () => 64);
  const h = createScrollHarness({ rowRealHeights: heights, initialScrollTop: 0 });
  const target = h.container.children[120];
  const p = h.ctx.__smoothCenterElement(h.container, target, 1);
  for (let i = 0; i < 3; i++) {
    await Promise.resolve();
    const cb = h.rafQueue.shift();
    if (cb) cb(1000 + (i + 1) * 16);
  }
  const posAtWheel = h.container.scrollTop;
  h.container.dispatchEvent("wheel");
  await h.runToCompletion();
  await p;
  assert.equal(h.container.scrollTop, posAtWheel);
  assert(!target.classList.contains("locate-warm"));
  assert.equal(h.container.style.overflowAnchor, "");
  console.log("PASS 2D: Manual wheel interrupts cleanly with full cleanup");
}

// Test 2E: locatePreserveAnchor locks target Y across chip growth above target
{
  const heights = Array.from({ length: 100 }, () => 64);
  const h = createScrollHarness({ rowRealHeights: heights, initialScrollTop: 2800 });
  const target = h.container.children[50];
  const yBefore = target.getBoundingClientRect().top;
  h.ctx.__locatePreserveAnchor(h.container, target, () => {
    for (let i = 30; i < 45; i++) {
      h.container.children[i]._measured = true;
      h.container.children[i]._realH += 22;
    }
  });
  const yAfter = target.getBoundingClientRect().top;
  assert(Math.abs(yAfter - yBefore) < 0.01);
  console.log("PASS 2E: locatePreserveAnchor holds target at 0.00px drift during +330px growth above");
}

// =========================================================================
// PART 3: v1.4.1 O1 (Cross-Peer Locate), O2 (Window > 2000 + Day Anchors),
//         O5 (Zero N+1 Category IPC), O7 (Boot Theme Pre-Sync)
// =========================================================================
function createLocateEndToEndHarness() {
  const calls = [];
  const rafQueue = [];
  let nowMs = 1000;

  function makeDomNode(tag, id = "") {
    const classes = new Set();
    const node = {
      tagName: tag.toUpperCase(),
      id,
      dataset: {},
      style: { setProperty() {}, removeProperty() {}, overflowAnchor: "" },
      children: [],
      parentNode: null,
      scrollTop: 0,
      clientHeight: 600,
      value: "",
      textContent: "",
      _innerHTML: "",
      get innerHTML() { return this._innerHTML; },
      set innerHTML(v) {
        this._innerHTML = v;
        if (v === "") {
          for (const c of this.children) c.parentNode = null;
          this.children = [];
        }
      },
      get isConnected() { return !!this.parentNode || this.id === "messages" || this.id === "ai-messages"; },
      get firstElementChild() { return this.children[0] || null; },
      get lastElementChild() { return this.children[this.children.length - 1] || null; },
      get previousElementSibling() {
        if (!this.parentNode) return null;
        const idx = this.parentNode.children.indexOf(this);
        return idx > 0 ? this.parentNode.children[idx - 1] : null;
      },
      get nextElementSibling() {
        if (!this.parentNode) return null;
        const idx = this.parentNode.children.indexOf(this);
        return idx >= 0 && idx + 1 < this.parentNode.children.length ? this.parentNode.children[idx + 1] : null;
      },
      get offsetWidth() { return 400; },
      get scrollHeight() { return this.children.length * 64; },
      classList: {
        add(c) { classes.add(c); },
        remove(c) { classes.delete(c); },
        contains(c) { return classes.has(c); },
        toggle(c, on) { if (on) classes.add(c); else classes.delete(c); },
      },
      append(...nodes) { for (const x of nodes) this.appendChild(x); },
      appendChild(child) {
        if (child.tagName === "FRAGMENT") {
          for (const c of child.children) { c.parentNode = this; this.children.push(c); }
          child.children = [];
          return child;
        }
        child.parentNode = this;
        this.children.push(child);
        return child;
      },
      remove() {
        if (!this.parentNode) return;
        const idx = this.parentNode.children.indexOf(this);
        if (idx >= 0) this.parentNode.children.splice(idx, 1);
        this.parentNode = null;
      },
      addEventListener() {},
      removeEventListener() {},
      animate(frames, opts) { animateCalls.push({ id: this.id, frames, opts }); },
      getBoundingClientRect() {
        if (this.id === "messages" || this.id === "ai-messages") {
          return { top: 0, bottom: this.clientHeight, height: this.clientHeight };
        }
        const idx = this.parentNode ? this.parentNode.children.indexOf(this) : 0;
        const top = idx * 64 - (this.parentNode ? this.parentNode.scrollTop : 0);
        return { top, bottom: top + 64, height: 64 };
      },
      querySelector(sel) {
        const m = sel.match(/^\[data-mid="([^"]+)"\]$/);
        if (m) return this.children.find((c) => c.dataset.mid === m[1]) || null;
        if (sel === ".msg-row") return this.children.find((c) => c.classList.contains("msg-row")) || null;
        return null;
      },
      querySelectorAll(sel) {
        if (sel === ".msg-row") return this.children.filter((c) => c.classList.contains("msg-row"));
        return [];
      },
    };
    return node;
  }

  const animateCalls = [];
  const domById = new Map([
    ["messages", makeDomNode("div", "messages")],
    ["ai-messages", makeDomNode("div", "ai-messages")],
    ["input", makeDomNode("textarea", "input")],
    ["reply-bar", makeDomNode("div", "reply-bar")],
    ["date-rail", makeDomNode("div", "date-rail")],
  ]);
  domById.get("input").value = "old-conv-a-draft";

  // Build 4000 messages in peer-conv-B spanning 5 calendar days (target at seq 350 -> beyond 2000!)
  const baseDay = Date.UTC(2026, 5, 1, 10, 0, 0);
  const convBMsgs = Array.from({ length: 4000 }, (_, i) => ({
    id: `b-msg-${i + 1}`,
    seq: i + 1,
    conversation_id: "peer-conv-B",
    sender: i % 2 === 0 ? "me" : "peer",
    kind: "text",
    body: `message #${i + 1}`,
    created_at: baseDay + Math.floor(i / 800) * 86_400_000 + (i % 800) * 1000,
    category_color: i === 349 ? 2 : null,
    category_note: i === 349 ? "important-note" : null,
  }));

  const state = {
    view: "chat",
    peerConvId: "peer-conv-A",
    peerConvTitle: "Device A",
    aiConvId: "ai-main",
    chatDetailOpen: false,
    replyTo: { id: "a-msg-1" },
    renderedChat: new Set(["a-msg-1"]),
    renderedAi: new Set(),
    favIds: new Set(),
    follow: { chat: true, ai: true },
    chatHasMore: false,
    chatHasNewer: false,
    locateInProgress: false,
    locateGen: 0,
  };

  let syncPeerHeadCount = 0;
  let loadConversationsCount = 0;
  let refreshPinBarConv = null;
  const paintedChips = [];

  const sandbox = {
    console, Math, Number, String, Array, Map, Set, Date, Promise,
    state,
    performance: { now: () => nowMs },
    window: { matchMedia: () => ({ matches: false }) },
    requestAnimationFrame(cb) { rafQueue.push(cb); return rafQueue.length; },
    setTimeout(cb) { return 1; },
    clearTimeout() {},
    document: {
      createDocumentFragment: () => makeDomNode("fragment"),
      createElement: (tag) => makeDomNode(tag),
      querySelectorAll: () => [],
    },
    $: (id) => domById.get(id) || null,
    fmtDay: (ts) => new Date(ts).toISOString().slice(0, 10),
    switchView(v) { state.view = v; },
    loadAiConversations() {},
    closeDrawer() {},
    refreshRibbon() {},
    syncBottomBtn() {},
    layoutDateRail() {},
    autoGrow() {},
    followTolerancePx: () => 200,
    syncPeerHead() { syncPeerHeadCount++; },
    loadConversations() { loadConversationsCount++; },
    async refreshPinBar() { refreshPinBarConv = state.peerConvId; },
    async refreshFavIds() { calls.push({ cmd: "refreshFavIds" }); },
    paintMessageCategoryChip(mid, _span, color, note) {
      paintedChips.push({ mid, color, note });
    },
    appendMessage(parent, m, renderedSet) {
      if (renderedSet.has(m.id)) return;
      const row = makeDomNode("div");
      row.classList.add("msg-row");
      row.dataset.mid = m.id;
      row.dataset.ts = String(m.created_at);
      row.dataset.seq = String(m.seq);
      row.dataset.sender = m.sender;
      // Mirrors buildMessageEl v1.4.1 synchronous chip painting from SQL LEFT JOIN fields
      if (m.category_color !== undefined && m.category_color !== null) {
        sandbox.paintMessageCategoryChip(m.id, row, m.category_color, m.category_note ?? null);
      }
      parent.appendChild(row);
      renderedSet.add(m.id);
    },
    async invoke(cmd, args) {
      calls.push({ cmd, args });
      if (cmd === "list_conversations") {
        return [
          { id: "peer-conv-A", kind: "peer", title: "Device A", draft: "old-conv-a-draft" },
          { id: "peer-conv-B", kind: "peer", title: "ThinkPad B", draft: "draft-for-B" },
        ];
      }
      if (cmd === "list_messages_around") {
        assert.equal(args.conversationId, "peer-conv-B");
        const idx = convBMsgs.findIndex((m) => m.id === args.messageId);
        if (idx < 0) return null;
        const w0 = Math.max(0, idx - args.before);
        const w1 = Math.min(convBMsgs.length, idx + args.after + 1);
        return {
          messages: convBMsgs.slice(w0, w1),
          target_index: idx - w0,
          has_more: w0 > 0,
          has_newer: w1 < convBMsgs.length,
        };
      }
      if (cmd === "list_conversation_day_anchors") {
        assert.equal(args.conversationId, "peer-conv-B");
        return [0, 800, 1600, 2400, 3200].map((i) => ({
          ts: convBMsgs[i].created_at,
          mid: convBMsgs[i].id,
        }));
      }
      throw new Error(`Unexpected IPC in locate test: ${cmd}`);
    },
  };
  sandbox.globalThis = sandbox;

  const s0 = coreSrc.indexOf("const LOCATE_WIN = 60;");
  const s1 = coreSrc.indexOf("/** ㉛ 未连接态的聊天页形态");
  assert(s0 > 0 && s1 > s0, "failed to slice locateMessage block from ui/app-core.js");
  const d0 = coreSrc.indexOf("function paintDateRail(seen) {");
  const d1 = coreSrc.indexOf('window.addEventListener("resize", () => layoutDateRail());');
  assert(d0 > 0 && d1 > d0, "failed to slice date rail block from ui/app-core.js");

  const code = coreSrc.slice(s0, s1) + "\n" + coreSrc.slice(d0, d1) + "\nglobalThis.__locateMessage = locateMessage; globalThis.__locateCenterGoal = locateCenterGoal;\n";
  const ctx = vm.createContext(sandbox);
  vm.runInContext(code, ctx);

  async function drainRafs(targetPromise, maxRounds = 200, onFrame = null) {
    let settled = false;
    if (targetPromise) targetPromise.finally(() => { settled = true; });
    for (let r = 0; r < maxRounds && !settled; r++) {
      for (let m = 0; m < 24; m++) await Promise.resolve();
      if (onFrame) onFrame("before-raf");
      if (settled) break;
      if (!rafQueue.length) {
        await new Promise((res) => setImmediate(res));
        if (!rafQueue.length) break;
      }
      nowMs += 16;
      const batch = rafQueue.splice(0, rafQueue.length);
      for (const fn of batch) fn(nowMs);
      if (onFrame) onFrame("after-raf");
    }
    for (let m = 0; m < 24; m++) await Promise.resolve();
  }

  return {
    ctx, state, domById, calls, paintedChips, animateCalls, convBMsgs, makeDomNode, sandbox, drainRafs,
    get syncPeerHeadCount() { return syncPeerHeadCount; },
    get loadConversationsCount() { return loadConversationsCount; },
    get refreshPinBarConv() { return refreshPinBarConv; },
  };
}

// Test 3A + 3B + 3C: Cross-peer locate into message #350 of 4000 (beyond old 2000 limit!)
{
  const h = createLocateEndToEndHarness();
  const p = h.ctx.__locateMessage("peer-conv-B", "b-msg-350", "#2563EB");
  await h.drainRafs(p);
  await p;

  // O1 assertions: peer conversation switched cleanly, title/draft/reply/pinbar all synced
  assert.equal(h.state.peerConvId, "peer-conv-B", "O1: state.peerConvId must switch to target peer conv");
  assert.equal(h.state.peerConvTitle, "ThinkPad B", "O1: state.peerConvTitle must sync");
  assert.equal(h.domById.get("input").value, "draft-for-B", "O1: target conv draft must restore");
  assert.equal(h.state.replyTo, null, "O1: stale replyTo from previous peer conv must clear");
  assert(h.domById.get("reply-bar").classList.contains("hidden"), "O1: reply-bar must hide");
  assert.equal(h.refreshPinBarConv, "peer-conv-B", "O1: refreshPinBar must run against new peerConvId");
  assert(h.syncPeerHeadCount >= 1 && h.loadConversationsCount >= 1);

  // O2 assertions: used list_messages_around (NOT list_messages), mounted 121-msg window, 5 day anchors on rail
  const aroundCalls = h.calls.filter((c) => c.cmd === "list_messages_around");
  const legacyCalls = h.calls.filter((c) => c.cmd === "list_messages");
  const anchorCalls = h.calls.filter((c) => c.cmd === "list_conversation_day_anchors");
  assert.equal(aroundCalls.length, 1, "O2: must call list_messages_around once");
  assert.equal(legacyCalls.length, 0, "O2: must NOT fall back to list_messages");
  assert.equal(anchorCalls.length, 1, "O2: must fetch full-history day anchors");
  assert.equal(h.state.renderedChat.size, 121, "O2: window must mount 60 + 1 + 60 = 121 rows");
  assert.equal(h.state.chatHasMore, true, "O2: has_more must reflect messages before window");
  assert.equal(h.state.chatHasNewer, true, "O2: has_newer must reflect messages after window");
  assert.equal(h.domById.get("date-rail").children.length, 5, "O2: date rail must render all 5 historical days");
  const landedEl = h.domById.get("messages").querySelector('[data-mid="b-msg-350"]');
  assert(landedEl, "O2: target b-msg-350 must be mounted");
  assert(landedEl.classList.contains("flash"), "O2: target must flash after portal glide lands");

  // O5 assertions: ZERO get_message_category / list_messages_by_category IPCs, target chip painted synchronously
  assert.equal(h.calls.filter((c) => c.cmd === "get_message_category").length, 0, "O5: 0 get_message_category IPCs");
  assert.equal(h.calls.filter((c) => c.cmd === "list_messages_by_category").length, 0, "O5: 0 list_messages_by_category IPCs");
  assert.deepEqual(h.paintedChips, [{ mid: "b-msg-350", color: 2, note: "important-note" }]);
  console.log("PASS 3A/3B/3C: O1 cross-peer switch, O2 >2000 windowed locate + 5-day rail, O5 0-IPC sync chip paint");
}

// Test 3D: O7 boot-theme.js pre-syncs data-theme before #splash paints (CSP safe)
{
  const attrs = new Map();
  const bootCtx = vm.createContext({
    localStorage: { getItem: (k) => (k === "bl-theme" ? "dark" : null) },
    document: { documentElement: { setAttribute: (k, v) => attrs.set(k, v) } },
  });
  vm.runInContext(bootThemeSrc, bootCtx);
  assert.equal(attrs.get("data-theme"), "dark", "O7: boot-theme.js must set data-theme=dark synchronously");
  assert(indexHtml.includes('<script src="boot-theme.js"></script>'), "O7: index.html must load boot-theme.js");
  assert(indexHtml.includes('html[data-theme="dark"] #splash'), "O7: index.html must style dark #splash");
  console.log("PASS 3D: O7 boot-theme.js dark pre-sync & dark #splash CSS verified");
}

// Test 3E: v1.4.4 Cold-locate Portal Glide (0 blank-screen frames, directional glide UP to older history, post-landing flash)
{
  const h = createLocateEndToEndHarness();
  const messagesEl = h.domById.get("messages");
  // Simulate currently viewing recent messages (#3990..#4000) in peer-conv-B
  h.state.peerConvId = "peer-conv-B";
  h.state.peerConvTitle = "ThinkPad B";
  h.state.view = "chat";
  h.state.renderedChat.clear();
  for (let i = 3989; i < 4000; i++) {
    h.sandbox.appendMessage(messagesEl, h.convBMsgs[i], h.state.renderedChat);
  }
  messagesEl.scrollTop = Math.max(0, messagesEl.scrollHeight - messagesEl.clientHeight);
  assert.equal(messagesEl.children.length, 11);

  let sawEmptyDom = false;
  let sawFlashBeforeLanding = false;
  const glideTops = [];
  let targetMounted = false;

  const p = h.ctx.__locateMessage("peer-conv-B", "b-msg-350", "#10B981");
  await h.drainRafs(p, 200, () => {
    if (messagesEl.children.length === 0) sawEmptyDom = true;
    const t = messagesEl.querySelector('[data-mid="b-msg-350"]');
    if (t) {
      targetMounted = true;
      glideTops.push(messagesEl.scrollTop);
      const goal = h.ctx.__locateCenterGoal(messagesEl, t);
      if (Math.abs(messagesEl.scrollTop - goal) > 2 && t.classList.contains("flash")) {
        sawFlashBeforeLanding = true;
      }
    }
  });
  await p;

  assert.equal(sawEmptyDom, false, "v1.4.4: cold locate must NEVER leave #messages empty across staging rAFs");
  assert.equal(targetMounted, true, "v1.4.4: target row must mount cleanly");
  assert.equal(h.animateCalls.length, 1, "v1.4.4: must play 1 compositor portal fade animation");
  assert.equal(h.animateCalls[0].frames[0].opacity, 0.24);
  assert.equal(h.animateCalls[0].frames[1].opacity, 1);

  const targetEl = messagesEl.querySelector('[data-mid="b-msg-350"]');
  const finalGoal = h.ctx.__locateCenterGoal(messagesEl, targetEl);
  assert(glideTops[0] > finalGoal + 200, `v1.4.4: jumping to older history must glide UP from below goal (start=${glideTops[0]}, goal=${finalGoal})`);
  for (let i = 1; i < glideTops.length; i++) {
    assert(glideTops[i] <= glideTops[i - 1] + 0.5, `v1.4.4: portal glide UP must be strictly monotonic (${glideTops[i - 1]} -> ${glideTops[i]})`);
  }
  assert(Math.abs(messagesEl.scrollTop - finalGoal) <= 1, "v1.4.4: portal glide must land dead-center");
  assert.equal(sawFlashBeforeLanding, false, "v1.4.4: flash ring must wait until glide finishes");
  assert(targetEl.classList.contains("flash"), "v1.4.4: flash ring must trigger upon landing");
  console.log(`PASS 3E: v1.4.4 Cold-locate Portal Glide (0 empty frames, ${glideTops[0]}px -> ${finalGoal}px smooth upward glide)`);
}

// Test 3F: v1.4.4 Windows Taskbar Minimize/Restore Anti-Jank Guards
{
  const styleCss = fs.readFileSync("ui/style.css", "utf8");
  const mainRs = fs.readFileSync("app/src/main.rs", "utf8");
  const chatSrc = fs.readFileSync("ui/app-chat.js", "utf8");

  // 1) Scoped #titlebar.no-hover avoids root <html> full-document style invalidation
  assert(styleCss.includes("#titlebar.no-hover .tb-btn:hover"), "v1.4.4: style.css must support #titlebar.no-hover");
  const docClasses = new Set();
  const tbClasses = new Set();
  let hidden = false;
  let winW = 900, winH = 600;
  const g0 = coreSrc.indexOf("function isWindowMinimizedOrHidden()");
  const g1 = coreSrc.indexOf('wireAutoGrow("input");');
  assert(g0 > 0 && g1 > g0, "failed to slice minimize/no-hover helpers from ui/app-core.js");
  const guardCtx = vm.createContext({
    document: {
      get hidden() { return hidden; },
      documentElement: {
        classList: {
          add: (c) => docClasses.add(c),
          remove: (c) => docClasses.delete(c),
          contains: (c) => docClasses.has(c),
        },
      },
    },
    window: {
      get innerWidth() { return winW; },
      get innerHeight() { return winH; },
    },
    $: (id) => (id === "titlebar" ? {
      classList: {
        add: (c) => tbClasses.add(c),
        remove: (c) => tbClasses.delete(c),
        contains: (c) => tbClasses.has(c),
      },
    } : null),
  });
  vm.runInContext(
    coreSrc.slice(g0, g1) + "\nglobalThis.__minCheck = isWindowMinimizedOrHidden; globalThis.__setNoHover = setTitlebarNoHover;\n",
    guardCtx,
  );
  assert.equal(guardCtx.__minCheck(), false);
  winW = 0; winH = 0; // WM_SIZE(SIZE_MINIMIZED, 0, 0)
  assert.equal(guardCtx.__minCheck(), true, "v1.4.4: 0x0 minimized size must be detected");
  winW = 900; winH = 600; hidden = true;
  assert.equal(guardCtx.__minCheck(), true, "v1.4.4: document.hidden must be detected");
  guardCtx.__setNoHover(true);
  assert(tbClasses.has("no-hover"), "v1.4.4: #titlebar must receive .no-hover");
  assert(!docClasses.has("no-hover"), "v1.4.4: root <html> must NOT receive .no-hover");
  hidden = false;
  guardCtx.__setNoHover(false);
  assert(!tbClasses.has("no-hover"), "v1.4.4: #titlebar .no-hover must clear cleanly");

  // 2) v1.4.7: Backend defers Stage 1 past 200ms DWM zoom (210ms) using Win32 GetForegroundWindow
  //    + SetFocus(top) parent-bounce + MoveFocus (fixes Tauri unstable build_as_child stale wrapper),
  //    triggers on both Resized(unminimize) and Focused(true), and fires Stage 2 (+120ms = 330ms)
  //    plus exposes focus_main_webview for JS right after el.focus().
  const mainRsCodeOnly = mainRs.replace(/\/\/[^\n]*/g, "");
  assert(mainRsCodeOnly.includes("Duration::from_millis(210)"), "v1.4.7: Stage 1 must defer 210ms past DWM animation");
  assert(mainRsCodeOnly.includes("Duration::from_millis(120)"), "v1.4.7: Stage 2 backup must fire 120ms after Stage 1 (post el.focus())");
  assert(!mainRsCodeOnly.includes("Duration::from_millis(150)"), "v1.4.4: main.rs must not interrupt DWM animation at 150ms");
  assert(!mainRsCodeOnly.includes("win3.is_focused()"), "v1.4.5: main.rs restore task must NOT call tao win3.is_focused()");
  assert(mainRsCodeOnly.includes("is_window_foreground("), "v1.4.7: main.rs must use Win32 GetForegroundWindow check");
  assert(mainRsCodeOnly.includes("SetFocus(Some(top))"), "v1.4.7: Stage 1 must break build_as_child stale wrapper via Win32 SetFocus(top)");
  assert(mainRsCodeOnly.includes("kick_webview_focus(&win3, true)"), "v1.4.7: Stage 1 must bounce parent then MoveFocus");
  assert(mainRsCodeOnly.includes("kick_webview_focus(&win3, false)"), "v1.4.7: Stage 2 must call MoveFocus post el.focus() without parent bounce");
  assert(mainRsCodeOnly.includes("async fn focus_main_webview("), "v1.4.7: focus_main_webview command must be async (no main-thread deadlock)");
  assert(mainRsCodeOnly.includes("focus_main_webview,"), "v1.4.7: focus_main_webview must be registered in invoke_handler!");
  assert(chatSrc.includes("scheduleWindowWakeResnap"), "v1.4.4: app-chat.js must coalesce wake resnap events");
  assert(chatSrc.includes("}, 280);"), "v1.4.5: JS window.focus fallback must yield cleanly behind backend window-restored");

  // 3) v1.4.5: syncBottomBtn must ignore collapsed minimize viewports (QA 362: 1x1 clientHeight=28, bloated scrollHeight=12619)
  //    and must hide #btn-bottom cleanly once restored at the bottom
  const b0 = coreSrc.indexOf("function syncBottomBtn()");
  const b1 = coreSrc.indexOf("/** 点引用块跳到原消息");
  assert(b0 > 0 && b1 > b0, "failed to slice syncBottomBtn from ui/app-core.js");
  const btnClasses = new Set(["hidden"]);
  const msgMock = {
    offsetParent: {},
    clientHeight: 644,
    scrollHeight: 8759,
    scrollTop: 8115, // dead bottom (dist = 0)
  };
  const btnCtx = vm.createContext({
    state: { chatHasNewer: false, quoteFrom: null },
    isWindowMinimizedOrHidden: () => hidden || winW < 80 || winH < 80,
    $: (id) => {
      if (id === "messages") return msgMock;
      if (id === "btn-bottom") {
        return {
          classList: {
            toggle(c, on) { if (on) btnClasses.add(c); else btnClasses.delete(c); },
            contains(c) { return btnClasses.has(c); },
          },
        };
      }
      return null;
    },
  });
  vm.runInContext(coreSrc.slice(b0, b1) + "\nglobalThis.__syncBottomBtn = syncBottomBtn;\n", btnCtx);
  hidden = false; winW = 900; winH = 600;
  btnCtx.__syncBottomBtn();
  assert(btnClasses.has("hidden"), "v1.4.5: #btn-bottom must stay hidden at bottom");
  msgMock.clientHeight = 28;
  msgMock.scrollHeight = 12619;
  btnCtx.__syncBottomBtn();
  assert(btnClasses.has("hidden"), "v1.4.5: collapsed viewport (clientHeight<40) must NOT reveal #btn-bottom");
  btnClasses.delete("hidden");
  msgMock.clientHeight = 644;
  msgMock.scrollHeight = 8759;
  msgMock.scrollTop = 8115;
  btnCtx.__syncBottomBtn();
  assert(btnClasses.has("hidden"), "v1.4.5: restoring at bottom must re-hide #btn-bottom");

  // 4) v1.4.6 / v1.4.7 / v1.4.8: zero-flicker minimize/restore focus-ring hold,
  //    #tb-min/#tb-close mousedown preventDefault, silent hidden blur, and settled release
  const shellSrc3F = fs.readFileSync("ui/app-shell.js", "utf8");
  assert(
    /\$\("tb-min"\)\.addEventListener\("mousedown",\s*\(e\)\s*=>\s*\{[\s\S]*?e\.preventDefault\(\)/.test(shellSrc3F),
    "v1.4.8: #tb-min mousedown must call e.preventDefault() so composer stays blue before minimize",
  );
  assert(
    /\$\("tb-close"\)\.addEventListener\("mousedown",\s*\(e\)\s*=>\s*\{[\s\S]*?e\.preventDefault\(\)/.test(shellSrc3F),
    "v1.4.8: #tb-close mousedown must call e.preventDefault() so composer stays blue before hide",
  );
  assert(styleCss.includes(".composer-card.focus-hold"), "v1.4.6: style.css must define .composer-card.focus-hold matching :focus-within");
  const f0 = chatSrc.indexOf("let lastComposerId = null;");
  const f1 = chatSrc.indexOf("let focusVerifySeq = 0;");
  assert(f0 > 0 && f1 > f0, "failed to slice focus-hold block from ui/app-chat.js");
  const cardClasses = new Set();
  const docListeners = new Map();
  const winListeners = new Map();
  const timers = [];
  const rafQueue = [];
  const focusEvents = [];
  let activeEl = null;
  let docHasFocus = true;
  let nowMs = 10_000;
  let blurCalls = 0;
  let focusCalls = 0;
  let verifyCalls = 0;
  let resolveKick = null;
  const cardMock = {
    classList: {
      add: (c) => cardClasses.add(c),
      remove: (c) => cardClasses.delete(c),
      contains: (c) => cardClasses.has(c),
    },
    contains: (node) => node === inputMock,
  };
  const inputMock = {
    id: "input",
    tagName: "TEXTAREA",
    offsetParent: {},
    closest: (sel) => (sel === ".composer-card" ? cardMock : null),
    blur() { blurCalls++; activeEl = null; focusEvents.push("blur"); },
    focus(opts) {
      focusCalls++;
      activeEl = inputMock;
      focusEvents.push(opts && opts.preventScroll ? "focus:preventScroll" : "focus");
    },
  };
  activeEl = inputMock;
  const flushMicrotasks3F = async (n = 8) => {
    for (let i = 0; i < n; i++) await Promise.resolve();
  };
  const focusCtx = vm.createContext({
    Date: { now: () => nowMs },
    state: { view: "chat" },
    setTitlebarNoHover() {},
    _tbNoHoverActive: false,
    isWindowMinimizedOrHidden: () => hidden || winW < 80 || winH < 80,
    verifyComposerFocus() { verifyCalls++; },
    invoke: (cmd) => {
      focusEvents.push(`invoke:${cmd}`);
      if (cmd === "focus_main_webview") {
        return new Promise((res) => { resolveKick = res; });
      }
      return Promise.resolve();
    },
    $: (id) => (id === "input" ? inputMock : null),
    requestAnimationFrame(fn) { rafQueue.push(fn); return rafQueue.length; },
    setTimeout(fn, ms) { const id = timers.length + 1; timers.push({ id, fn, ms, cleared: false }); return id; },
    clearTimeout(id) { const t = timers.find((x) => x.id === id); if (t) t.cleared = true; },
    window: {
      __VIEWER_REQ__: null,
      addEventListener(ev, fn) {
        if (!winListeners.has(ev)) winListeners.set(ev, []);
        winListeners.get(ev).push(fn);
      },
    },
    document: {
      body: { id: "body" },
      get hidden() { return hidden; },
      get activeElement() { return activeEl; },
      hasFocus: () => docHasFocus,
      querySelector: () => null,
      addEventListener(ev, fn) {
        if (!docListeners.has(ev)) docListeners.set(ev, []);
        docListeners.get(ev).push(fn);
      },
    },
  });
  vm.runInContext(
    chatSrc.slice(f0, f1) + "\nglobalThis.__restoreComposerFocus = restoreComposerFocus;\n",
    focusCtx,
  );
  // a) Alt+Tab window.blur holds ring immediately, then releases after 160ms if not minimized
  hidden = false; winW = 900; winH = 600; docHasFocus = false;
  for (const fn of winListeners.get("blur") || []) fn();
  assert(cardClasses.has("focus-hold"), "v1.4.8: window.blur while #input focused must engage .focus-hold immediately");
  const grace1 = timers.findLast((t) => !t.cleared && t.ms === 160);
  assert(grace1, "v1.4.8: window.blur must arm 160ms grace timer");
  grace1.fn();
  assert(!cardClasses.has("focus-hold"), "v1.4.8: normal Alt+Tab must release .focus-hold after 160ms");

  // b) Taskbar minimize: window.blur engages ring -> visibilitychange(hidden) cancels grace & silently blurs #input
  docHasFocus = false;
  for (const fn of winListeners.get("blur") || []) fn();
  assert(cardClasses.has("focus-hold"));
  const grace2 = timers.findLast((t) => !t.cleared && t.ms === 160);
  assert(grace2 && grace2 !== grace1, "v1.4.8: expected 160ms grace timer before minimize");
  hidden = true; winW = 0; winH = 0;
  for (const fn of docListeners.get("visibilitychange") || []) fn();
  assert(grace2.cleared, "v1.4.8: entering hidden state must cancel blur grace timer");
  assert(cardClasses.has("focus-hold"), "v1.4.6/v1.4.8: hiding while #input focused must keep .focus-hold");
  assert.equal(blurCalls, 1, "v1.4.8: hidden state must silently blur #input once");
  assert.equal(activeEl, null);

  // c) Restore: NO visible blur, 50ms settle -> el.focus({preventScroll:true}) -> focus_main_webview -> rAF release
  hidden = false; winW = 900; winH = 600; docHasFocus = true;
  for (const fn of docListeners.get("visibilitychange") || []) fn();
  focusCtx.__restoreComposerFocus("backend", true);
  assert.equal(blurCalls, 1, "v1.4.8: restore after silent hidden blur must NOT blur again while visible");
  assert(cardClasses.has("focus-hold"), "v1.4.6: .focus-hold MUST stay lit during the 50ms settle gap");
  const reFocusTimer = timers.findLast((t) => !t.cleared && t.ms === 50);
  assert(reFocusTimer, "v1.4.7: expected 50ms re-focus timer");
  reFocusTimer.fn();
  assert.equal(focusCalls, 1);
  assert.equal(activeEl, inputMock);
  assert.equal(verifyCalls, 1);
  assert(cardClasses.has("focus-hold"), "v1.4.8: .focus-hold must stay lit until focus_main_webview resolves & rAF settles");
  const idxFocus = focusEvents.indexOf("focus:preventScroll");
  const idxKick = focusEvents.indexOf("invoke:focus_main_webview");
  assert(idxFocus >= 0 && idxKick > idxFocus, `v1.4.7/v1.4.8: focus_main_webview must run strictly AFTER el.focus({preventScroll:true}), got ${JSON.stringify(focusEvents)}`);
  assert(typeof resolveKick === "function", "expected pending focus_main_webview promise");
  resolveKick();
  await flushMicrotasks3F();
  assert(cardClasses.has("focus-hold"), "v1.4.8: .focus-hold must wait for next rAF after focus_main_webview resolves");
  while (rafQueue.length) rafQueue.shift()();
  assert(!cardClasses.has("focus-hold"), "v1.4.8: .focus-hold must release seamlessly on settled rAF");

  // d) Deferred settlement: if document.hasFocus() is still false on rAF, hold ring and release on 240ms fallback
  nowMs += 500;
  activeEl = null;
  docHasFocus = false;
  resolveKick = null;
  focusCtx.__restoreComposerFocus("backend", true);
  assert.equal(blurCalls, 1, "v1.4.8: deferred settlement subtest starts post-hidden-blur");
  const reFocusTimer2 = timers.findLast((t) => !t.cleared && t.ms === 50);
  assert(reFocusTimer2 && reFocusTimer2 !== reFocusTimer, "v1.4.8: expected second 50ms settle timer");
  reFocusTimer2.fn();
  assert(typeof resolveKick === "function");
  resolveKick();
  await flushMicrotasks3F();
  while (rafQueue.length) rafQueue.shift()();
  assert(cardClasses.has("focus-hold"), "v1.4.8: ring must stay held while document.hasFocus() is false");
  const fallback240 = timers.findLast((t) => !t.cleared && t.ms === 240);
  assert(fallback240, "v1.4.8: expected 240ms fallback release timer");
  fallback240.fn();
  assert(!cardClasses.has("focus-hold"), "v1.4.8: 240ms fallback must release .focus-hold");

  // e) Fallback path when active === el bypassed hidden blur
  nowMs += 500;
  activeEl = inputMock;
  docHasFocus = true;
  resolveKick = null;
  focusCtx.__restoreComposerFocus("backend", true);
  assert.equal(blurCalls, 2, "v1.4.8: fallback must still blur stale active === el");
  assert(cardClasses.has("focus-hold"), "v1.4.8: .focus-hold must stay lit during fallback 50ms gap");
  const reFocusTimer3 = timers.findLast((t) => !t.cleared && t.ms === 50);
  assert(reFocusTimer3 && reFocusTimer3 !== reFocusTimer2);
  reFocusTimer3.fn();
  resolveKick();
  await flushMicrotasks3F();
  while (rafQueue.length) rafQueue.shift()();
  assert(!cardClasses.has("focus-hold"));

  // f) pointerdown on #tb-min ignores release, outside click releases immediately
  hidden = true;
  for (const fn of docListeners.get("visibilitychange") || []) fn();
  assert(cardClasses.has("focus-hold"));
  hidden = false;
  for (const fn of docListeners.get("pointerdown") || []) fn({ target: { closest: (sel) => (sel.includes("#tb-min") ? {} : null) } });
  assert(cardClasses.has("focus-hold"), "v1.4.8: pointerdown on #tb-min must NOT release .focus-hold");
  for (const fn of docListeners.get("pointerdown") || []) fn({ target: { id: "outside" } });
  assert(!cardClasses.has("focus-hold"), "v1.4.6: clicking outside composer must immediately release .focus-hold");
  console.log("PASS 3F: v1.4.4-v1.4.8 zero-flicker focus handoff, #btn-bottom & seamless .focus-hold verified");
}

console.log("\nALL VEIL & LOCATE REGRESSION TESTS PASSED!");
