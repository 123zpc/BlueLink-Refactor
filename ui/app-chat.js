// 局域网测试入口行：点「进入」展开局域网连接区（定版原型开发者卡形态）
$("btn-lan-toggle").addEventListener("click", () => {
  const nowHidden = $("dev-lan-section").classList.toggle("hidden");
  $("lan-toggle-label").textContent = nowHidden ? I18N.t("common.enter") : I18N.t("chat.collapse2");
});
// 版本号手势（用户 2026-11-20 定版，覆盖先前分开规格）：统一一个点击计数
// 处理——连点三下同时触发两件事：撒花彩蛋 + 开发者模式开关，二者合一；
// 双击什么都不发生。版本号不可选中（CSS user-select:none + 此处拦
// selectstart/dblclick），手势全程不碰剪贴板（旧版双击会选中文本被系统复制）。
let versionClicks = 0;
let versionClickTimer = null;
$("set-version").addEventListener("selectstart", (e) => e.preventDefault());
$("set-version").addEventListener("dblclick", (e) => e.preventDefault());
$("set-version").addEventListener("click", async () => {
  versionClicks += 1;
  clearTimeout(versionClickTimer);
  versionClickTimer = setTimeout(() => { versionClicks = 0; }, 900);
  if (versionClicks < 3) return;
  versionClicks = 0;
  clearTimeout(versionClickTimer);
  showVersionEgg();
  const on = !state.devMode;
  try {
    await invoke("set_dev_mode", { on });
    applyDevMode(on);
    showToast(on ? I18N.t("common.developerModeOn") : I18N.t("common.developerModeOff"));
  } catch (e) { showToast(I18N.t("common.failedToSwitchDeveloperMode") + e); }
});

/** 三击彩蛋：以版本号为中心喷一波彩带彩花（canvas 轻量实现），配色用彩签
 * 9 色 + 品牌蓝；标志扣合作引子（小字层动画）。指针穿透不挡操作；重触发
 * 先清旧场再重播一波；两三秒飘落散尽自清。 */
let eggAnim = null;
function showVersionEgg() {
  const egg = $("ver-egg");
  const cv = $("egg-canvas");
  const ctx = cv.getContext("2d");
  if (eggAnim) cancelAnimationFrame(eggAnim);
  egg.classList.remove("hidden");
  const cap = $("egg-caption");
  cap.classList.remove("play");
  void cap.offsetWidth;
  cap.classList.add("play");
  cv.width = window.innerWidth;
  cv.height = window.innerHeight;
  const v = $("set-version").getBoundingClientRect();
  const ox = v.left + v.width / 2;
  const oy = v.top + v.height / 2;
  const colors = [...CAT_COLORS, "#2563EB"];
  const parts = [];
  for (let i = 0; i < 170; i++) {
    const ang = Math.random() * Math.PI * 2;
    const sp = 4 + Math.random() * 9.5;
    parts.push({
      x: ox, y: oy,
      vx: Math.cos(ang) * sp, vy: Math.sin(ang) * sp - 4.5,
      w: 5 + Math.random() * 6, h: 3 + Math.random() * 5,
      rot: Math.random() * Math.PI, vr: (Math.random() - 0.5) * 0.32,
      color: colors[i % colors.length],
      ribbon: Math.random() < 0.35,
      ph: Math.random() * 6.28,
    });
  }
  const t0 = performance.now();
  const tick = (t) => {
    const el = t - t0;
    ctx.clearRect(0, 0, cv.width, cv.height);
    let alive = false;
    for (const pt of parts) {
      pt.vy += 0.16;
      pt.vx *= 0.99;
      pt.vy *= 0.995;
      pt.x += pt.vx + Math.sin(el / 160 + pt.ph) * 0.6;
      pt.y += pt.vy;
      pt.rot += pt.vr;
      const fade = el < 2000 ? 1 : Math.max(0, 1 - (el - 2000) / 800);
      if (pt.y < cv.height + 30 && fade > 0) {
        alive = true;
        ctx.save();
        ctx.globalAlpha = fade;
        ctx.translate(pt.x, pt.y);
        ctx.rotate(pt.rot);
        ctx.fillStyle = pt.color;
        if (pt.ribbon) ctx.fillRect(-pt.w, -1.2, pt.w * 2, 2.4);
        else ctx.fillRect(-pt.w / 2, -pt.h / 2, pt.w, pt.h);
        ctx.restore();
      }
    }
    if (alive && el < 2900) eggAnim = requestAnimationFrame(tick);
    else {
      eggAnim = null;
      ctx.clearRect(0, 0, cv.width, cv.height);
      egg.classList.add("hidden");
    }
  };
  eggAnim = requestAnimationFrame(tick);
}
$("btn-listen").addEventListener("click", async () => {
  $("connect-error").textContent = "";
  try {
    const addr = await invoke("start_listening", { port: 7800 });
    $("connect-status").textContent = I18N.t("conn.waitingForALanConnection", { addr: addr });
  } catch (e) { $("connect-error").textContent = humanizeWsaError(e); }
});
let lanConnecting = false;
$("btn-connect").addEventListener("click", async () => {
  if (lanConnecting) return;
  $("connect-error").textContent = "";
  const addr = $("peer-addr").value.trim();
  const code = $("peer-code").value.trim();
  if (!addr || !code) { $("connect-error").textContent = I18N.t("conn.enterTheOtherSideSAddressAndConnectionCode"); return; }
  lanConnecting = true;
  const my = ++connectAttempt;
  $("connect-status").textContent = I18N.t("conn.connecting");
  $("btn-connect").disabled = true;
  $("btn-lan-cancel").classList.remove("hidden");
  state.connectTransport = "lan";
  try {
    const name = await invoke("connect_to", { addr, code });
    if (my !== connectAttempt) return; // 已取消：后端会自行收尾迟到的连接
    saveLastPeer({ transport: "lan", addr, code, name: name || I18N.t("conn.peerDevice") });
  } catch (e) {
    if (my !== connectAttempt) return; // 取消引发的失败不弹错
    $("connect-error").textContent = humanizeWsaError(e);
    $("connect-status").textContent = "";
  } finally {
    if (my === connectAttempt) {
      lanConnecting = false;
      $("btn-connect").disabled = false;
      $("btn-lan-cancel").classList.add("hidden");
    }
  }
});
$("btn-lan-cancel").addEventListener("click", () => {
  if (!lanConnecting) return;
  // 立即收尾不等底层：作废尝试号 + 通知后端作废令牌，界面当场恢复
  connectAttempt++;
  lanConnecting = false;
  $("btn-connect").disabled = false;
  $("btn-lan-cancel").classList.add("hidden");
  $("connect-status").textContent = "";
  invoke("cancel_connect").catch(() => {});
});

// ---------- 输码卡（右栏第一张卡：点设备后替换本机设备卡） ----------
let connecting = false;

/** 打开输码卡：高亮选中行，输码卡排在本机设备卡正上方，输入框聚焦。
 * 本机设备卡保持可见（用户 2026-11-19 裁定）：输码/连接中/失败时也要能
 * 一眼看到自己的连接码，不许被挤出第一屏、更不许藏掉。 */
function openCodeCard(d) {
  state.btDevice = d.id;
  state.btDeviceName = d.name;
  renderBtDevices(lastDevices);
  $("code-card-title").textContent = I18N.t("conn.connectTo", { name: d.name });
  setCodeError("");
  $("bt-code-card").classList.remove("hidden");
  // #1：输码态标记——矮窗下右栏靠它再收起两处次要行才装得下整页
  $("connect-view").classList.add("code-open");
  $("bt-peer-code").focus();
}

/** 关闭输码卡：回到本机设备卡，清除选中高亮与错误。 */
function closeCodeCard() {
  $("bt-code-card").classList.add("hidden");
  $("connect-view").classList.remove("code-open");
  if (!state.connected) $("my-card").classList.remove("hidden");
  state.btDevice = null;
  state.btDeviceName = null;
  setCodeError("");
  renderBtDevices(lastDevices);
}

/** 输码卡内的错误（红字 + 输入框红描边）；连接码不对时用原型定版文案。 */
function setCodeError(msg) {
  const e = $("code-error");
  e.textContent = msg || "";
  e.classList.toggle("hidden", !msg);
  $("bt-peer-code").classList.toggle("input-error", !!msg);
}
function codeErrorText(err) {
  const raw = String(err);
  if (raw.includes("连接码不正确")) return I18N.t("conn.theConnectionCodeIsWrongOrTheOtherSideIsOfflineCheckAndTryAgain");
  return humanizeWsaError(raw);
}

// 按 Rust errtext.rs 同款标记提码，查语言资源里的人话表输出；无码原样返回。
// 人话表在语言资源文件里（wsa.<码>.what / .advice，与 Rust 侧 wsa_text
// 一一对应：发生了什么 / 怎么办 两句）；码标注口径与 Rust 一致：整句
// 最后「（错误码 N）」，英文 "(Error code N)"。
// 提码标记比 Rust 多一个「（错误码 」：后端已人话过的串里码就长这样。
function extractWsaCode(text) {
  const s = String(text ?? "");
  for (const marker of ["WSA 错误 ", "（错误 ", "(os error ", "（错误码 "]) {
    const i = s.indexOf(marker);
    if (i < 0) continue;
    const digits = s.slice(i + marker.length).match(/^\d+/);
    if (!digits) continue;
    const code = parseInt(digits[0], 10);
    if (code >= 10000 && code <= 10999) return code;
  }
  return null;
}
function humanizeWsaError(raw) {
  const s = String(raw ?? "");
  const code = extractWsaCode(s);
  if (code == null) return s;
  const whatKey = "wsa." + code + ".what";
  const what = I18N.t(whatKey);
  if (what === whatKey) return I18N.t("error.wsaFallback", { code });
  return I18N.t("error.wsaFormat", { what, advice: I18N.t("wsa." + code + ".advice"), code });
}

/** 连接尝试号（前端侧）：每次发起连接 +1，点取消再 +1 作废；
 * invoke 的迟到结果回来时先对号，作废的那次不许再动 UI（后端另有令牌
 * 保证迟到连接会被自行断开、不进会话、不写上次连接记录）。
 * 与局域网连接共用一个计数（同一时刻只会有一笔连接在飞）。 */
let connectAttempt = 0;

/** 连接中态：连接按钮转圈禁用、输入禁用；取消按钮必须保持可用——
 * 旧版把取消一并禁用，连接干等时点取消毫无反应（用户真机实证的缺陷）。 */
function setConnectingUI(on) {
  connecting = on;
  const btn = $("btn-bt-connect");
  btn.disabled = on;
  btn.innerHTML = on ? `<span class="spinner"></span>${I18N.t("conn.connecting2")}` : I18N.t("conn.connect");
  $("bt-peer-code").disabled = on;
}

$("btn-bt-cancel").addEventListener("click", () => {
  if (connecting) {
    // 立即退回浏览态不等底层返回：作废尝试号 + 后端令牌，关卡复位
    connectAttempt++;
    setConnectingUI(false);
    closeCodeCard();
    invoke("cancel_connect").catch(() => {});
  } else {
    closeCodeCard();
  }
});
$("bt-peer-code").addEventListener("input", () => setCodeError(""));
$("bt-peer-code").addEventListener("keydown", (e) => {
  if (e.key === "Enter") { e.preventDefault(); $("btn-bt-connect").click(); }
});

$("btn-bt-connect").addEventListener("click", async () => {
  if (connecting) return;
  const code = $("bt-peer-code").value.trim();
  if (!state.btDevice) { setCodeError(I18N.t("conn.selectADeviceFromTheListFirst")); return; }
  if (!code) { setCodeError(I18N.t("conn.enterTheOtherSideSConnectionCode")); return; }
  setCodeError("");
  $("connect-error").textContent = "";
  if (!btStateLoaded) await refreshBtState();
  const t = effectiveTransport();
  state.connectTransport = t;
  const my = ++connectAttempt;
  setConnectingUI(true);
  state.linkState = "connecting"; // #17：连接中顶栏出现断开（可取消）
  syncOfflineUI();
  try {
    await invoke("bt_connect", { deviceId: state.btDevice, code, transport: t, name: state.btDeviceName || "", rssi: (lastDevices.find((d) => d.id === state.btDevice) || {}).rssi ?? null });
    if (my !== connectAttempt) return; // 已取消：迟到的成功由后端自行断开
    saveLastPeer({ transport: t, deviceId: state.btDevice, code, name: state.btDeviceName || I18N.t("conn.peerDevice") });
    if (scanning) { await invoke("bt_stop_scan").catch(() => {}); scanning = false; setScanningUI(); }
    setConnectingUI(false);
    closeCodeCard();
  } catch (e) {
    if (my !== connectAttempt) return; // 取消引发的失败不弹错（卡片已关）
    if (!state.connected) { state.linkState = "off"; syncOfflineUI(); }
    setConnectingUI(false);
    setCodeError(codeErrorText(e));
  }
});

// ---------- 彩签总览 ----------
async function loadCategoryList() {
  await loadCategories();
  const list = $("tag-list");
  list.innerHTML = "";
  for (const c of state.categories) {
    const item = document.createElement("div");
    item.className = "list-item";
    item.innerHTML = `<div class="li-title"><span><span class="tag-dot" data-color="${c.color}"></span>${esc(c.name)}</span><span class="muted">${c.count}</span></div>`;
    item.addEventListener("click", () => openCategoryDrawer(c.color));
    item.addEventListener("contextmenu", (e) => { e.preventDefault(); openRenamePop(c.color, item); });
    list.appendChild(item);
  }
}

// 抽屉只属于彩签页：开关状态（drawerOpen + 选中分类 drawerColor）跨页保持，但可见性
// 跟随当前页——离开彩签页随页隐藏、切回时原样恢复，绝不漏到其他页面（v2.4.1 修：
// 此前抽屉挂在顶层且切页不处理，开着切到 AI/设置页会一直盖在那些页面上）。
let drawerOpen = false;
let drawerHideTimer = null;
// 抽屉显隐（QA 287）：用户主动开/关走 .slide-panel 滑入滑出；动画可打断
// ——反向切换先清待藏定时器，再切 .open，CSS 过渡自当前位平滑反向。
// 切页等程序性跟随传 immediate：.anim-off 关过渡立即到位、不播动画，
// 保持「跨页保持、切回原样恢复」的既有语义。关闭动画结束（190ms，略
// 长于收起 180ms）才落 hidden 做 display:none 收尾。
function syncDrawer(immediate = false) {
  const el = $("drawer");
  const want = drawerOpen && state.view === "tags";
  if (want) {
    if (drawerHideTimer) { clearTimeout(drawerHideTimer); drawerHideTimer = null; }
    if (el.classList.contains("hidden")) {
      el.classList.remove("hidden");
      if (immediate) el.classList.add("anim-off");
      void el.offsetWidth; // 先提交关闭态位移，随后加 .open 才有过渡
      el.classList.add("open");
      if (immediate) { void el.offsetWidth; el.classList.remove("anim-off"); }
    } else if (!el.classList.contains("open")) {
      // 收起途中反向打开：immediate 瞬时归位，否则从当前位平滑滑回
      // （Flash 评审 F7：原 else 无条件加 open、immediate 被忽略）
      if (immediate) el.classList.add("anim-off");
      el.classList.add("open");
      if (immediate) { void el.offsetWidth; el.classList.remove("anim-off"); }
    }
  } else if (!el.classList.contains("hidden")) {
    if (immediate) {
      if (drawerHideTimer) { clearTimeout(drawerHideTimer); drawerHideTimer = null; }
      el.classList.add("anim-off");
      el.classList.remove("open");
      el.classList.add("hidden");
      void el.offsetWidth;
      el.classList.remove("anim-off");
    } else if (el.classList.contains("open")) {
      el.classList.remove("open");
      if (drawerHideTimer) clearTimeout(drawerHideTimer);
      drawerHideTimer = setTimeout(() => {
        drawerHideTimer = null;
        el.classList.add("hidden");
      }, 190);
    }
    // 已在收起途中（无 .open、未 hidden）再收到关闭：交给在途定时器
    // 收尾，不直接落 hidden 掐断动画（Flash 评审 F6）
  }
}
async function openCategoryDrawer(color) {
  const items = await invoke("list_messages_by_category", { color });
  drawerColor = color;
  resetCatRenameEdit();
  $("drawer-title").textContent = I18N.t("tag.category2", { v: catName(color), length: items.length });
  const list = $("drawer-list");
  list.innerHTML = "";
  if (!items.length) {
    list.innerHTML = `<div class="list-item"><div class="li-sub">${I18N.t("tag.noMessagesInThisCategoryYetTapTagOnAnyMessageToFileItHere")}</div></div>`;
  }
  for (const it of items) {
    const m = it.message;
    const item = document.createElement("div");
    item.className = "list-item";
    item.innerHTML = `<div class="li-sub">${fmtDay(m.created_at)} ${fmtTime(m.created_at)}</div><div>${esc(it.note || msgSummary(m, 80))}</div>`;
    item.addEventListener("click", () => locateMessage(m.conversation_id, m.id, CAT_COLORS[color]));
    // QA 315：右键出移动/改备注/移除菜单（复用 #file-menu）。
    item.addEventListener("contextmenu", (e) => {
      e.preventDefault(); e.stopPropagation();
      openCatItemMenu(it, color, item, e.clientX, e.clientY);
    });
    list.appendChild(item);
  }
  drawerOpen = true;
  syncDrawer();
}
function closeDrawer() { drawerOpen = false; syncDrawer(); resetCatRenameEdit(); }
$("drawer-close").addEventListener("click", closeDrawer);

/** 收藏钮的已收藏态绘制（收藏/已收藏 + 强调色，CSS .marked）。 */
function paintFavBtn(b, on) {
  b.classList.toggle("marked", !!on);
  b.textContent = on ? I18N.t("tag.favorited") : I18N.t("tag.favorite");
}

/** 刷新已收藏 id 集：消息渲染时据此画收藏钮状态（与落库数据一致）。 */
async function refreshFavIds() {
  try {
    const favs = await invoke("list_marked", { kind: "favorite" });
    state.favIds = new Set(favs.map((m) => m.id));
  } catch (_) { /* 拿不到就按未收藏画，点了以后端返回为准 */ }
}

async function toggleMark(mid, kind) {
  try {
    const on = await invoke("toggle_mark", { messageId: mid, kind });
    if (kind === "pin") {
      // 补反馈（v2.5.2，与收藏同口径）：旧版置顶落库没问题、置顶栏也会
      // 刷新，但没 toast、按钮与菜单文案纹丝不动，用户感觉「跟没起效
      // 一样」（2026-11-20 实报）。现在触发点立刻变已置顶态 + toast，
      // 取消同理复原；置顶栏随后端数据刷新（await 到位再返回）。
      if (on) state.pinIds.add(mid); else state.pinIds.delete(mid);
      document.querySelectorAll(`[data-mid="${mid}"] .pin-btn`).forEach((b) => paintPinBtn(b, on));
      showToast(on ? I18N.t("tag.pinned") : I18N.t("tag.unpinned"));
      await refreshPinBar();
    }
    if (kind === "favorite") {
      // 补反馈（v2.5.1）：旧版收藏落库没问题但界面纹丝不动，看起来像没用。
      // 现在触发点立刻变已收藏态 + toast，取消同理复原。
      if (on) state.favIds.add(mid); else state.favIds.delete(mid);
      document.querySelectorAll(`[data-mid="${mid}"] .fav-btn`).forEach((b) => paintFavBtn(b, on));
      showToast(on ? I18N.t("tag.favorited") : I18N.t("tag.removedFromFavorites"));
      if (state.view === "favorites") loadFavList();
    }
    return on;
  } catch (e) { showToast(I18N.t("common.operationFailed") + e); }
}

async function loadFavList() {
  const list = $("fav-list");
  let msgs;
  try {
    msgs = await invoke("list_marked", { kind: "favorite" });
  } catch (e) {
    list.innerHTML = `<div class="list-item"><div class="li-sub">${I18N.t("tag.failedToLoadFavorites", { v: esc(humanizeWsaError(e)) })}</div></div>`;
    return;
  }
  list.innerHTML = "";
  if (!msgs.length) {
    list.innerHTML = `<div class="list-item"><div class="li-sub">${I18N.t("tag.noFavoritesYetTap")}“${I18N.t("tag.favorite")}”${I18N.t("common.onAnyMessage")}</div></div>`;
    return;
  }
  for (const m of msgs) {
    const item = document.createElement("div");
    item.className = "list-item";
    item.innerHTML = `<div class="li-sub">${fmtDay(m.created_at)} ${fmtTime(m.created_at)}</div><div>${esc(msgSummary(m, 80))}</div>`;
    item.addEventListener("click", () => locateMessage(m.conversation_id, m.id));
    list.appendChild(item);
  }
}

// ---------- 彩签分类选择层 ----------
// QA 262：点颜色只选中、不落库，备注填好点「保存」才归类——旧版点一下
// 颜色立即保存关层，想补备注还得重开。待保存颜色放 catSelColor。
let catSelColor = -1;
let catPopListWasOpen = false; // QA 339：改色层打开前彩签列表是否开着，取消时按 QA 330 口径恢复。
async function openCatPop(mid, anchor) {
  // 评审（QA 321）：菜单点「修改」后菜单先藏、色盘异步才开，中间窗口里
  // file-menu 的 mouseleave 可能已把隐藏定时器排上，250ms 后会在改色
  // 过程中把后面的彩签面板藏掉；色盘入口先清定时器，堵住这道缝。
  clearTimeout(ribbonHideTimer);
  catPopListWasOpen = !$("ribbon-list").classList.contains("hidden");
  state.catEditId = mid;
  await loadCategories();
  const mc = await invoke("get_message_category", { messageId: mid }).catch(() => null);
  $("cat-note").value = mc && mc.note ? mc.note : "";
  catSelColor = mc ? mc.color : -1;
  $("cat-save").disabled = catSelColor < 0;
  renderCatGrid(catSelColor);
  const pop = $("cat-pop");
  pop.classList.remove("hidden");
  const r = anchor && anchor.getBoundingClientRect ? anchor.getBoundingClientRect() : null;
  if (r) {
    pop.style.top = (r.bottom + 6) + "px";
    pop.style.left = (r.left - 120) + "px";
  } else {
    pop.style.top = "80px";
    pop.style.left = "300px";
  }
  clampPopIntoView(pop); // v1.0.3 #2：实测钳位，替代写死猜高/猜宽
}
function renderCatGrid(selected) {
  const grid = $("cat-grid");
  grid.innerHTML = "";
  for (const c of state.categories) {
    const b = document.createElement("button");
    b.className = "cat-swatch" + (c.color === selected ? " sel" : "");
    b.innerHTML = `<span class="cs-dot" data-color="${c.color}"></span><span class="cs-name">${esc(c.name)}</span>`;
    b.addEventListener("click", () => {
      catSelColor = c.color;
      grid.querySelectorAll(".cat-swatch").forEach((x) => x.classList.remove("sel"));
      b.classList.add("sel");
      $("cat-save").disabled = false;
    });
    grid.appendChild(b);
  }
}
$("cat-save").addEventListener("click", async () => {
  if (catSelColor < 0) return;
  await invoke("set_message_category", {
    messageId: state.catEditId,
    color: catSelColor,
    note: $("cat-note").value.trim() || null,
  });
  $("cat-pop").classList.add("hidden");
  // QA 321：改完分类条目可能已不在原列表里，开着的悬浮列表会过期，
  // 与 afterCatItemChanged（移动/删除）同口径直接关掉。
  $("ribbon-list").classList.add("hidden");
  refreshAllCategoryUI(state.catEditId);
});
$("cat-note").addEventListener("keydown", (e) => {
  if (e.key === "Enter") { e.preventDefault(); $("cat-save").click(); }
});
$("cat-clear").addEventListener("click", async () => {
  await invoke("set_message_category", { messageId: state.catEditId, color: null, note: null });
  $("cat-pop").classList.add("hidden");
  // QA 321：同 cat-save，清除后开着的悬浮列表会过期，直接关掉。
  $("ribbon-list").classList.add("hidden");
  refreshAllCategoryUI(state.catEditId);
});
$("cat-cancel").addEventListener("click", () => {
  $("cat-pop").classList.add("hidden");
  // QA 339：取消 = 一切照旧（与 QA 330 删除点取消同口径）——打开前列表
  // 开着就保持开着：先清掉隐藏定时器、把列表恢复原样，不许藏掉；
  // 打开前列表本就关着才恢复正常隐藏逻辑。
  if (catPopListWasOpen) {
    clearTimeout(ribbonHideTimer);
    $("ribbon-list").classList.remove("hidden");
    return;
  }
  scheduleHideRibbonList();
});
document.addEventListener("click", (e) => {
  const pop = $("cat-pop");
  if (pop && !pop.classList.contains("hidden") && !pop.contains(e.target)) {
    pop.classList.add("hidden");
    // QA 322：点空白关色盘后恢复正常隐藏逻辑（QA 339 不改此处——
    // 空白关闭是邻路，须保持 QA 322 原行为：鼠标已离开面板时 250ms 后藏掉）。
    scheduleHideRibbonList();
  }
});
/** 彩签面板条目右键菜单（QA 315 立、QA 321 返工）：悬浮列表与抽屉
 * 共用，容器复用 #file-menu + placeMenuAt（消息/文件/取消置顶菜单
 * 同款），只换菜单项。QA 321：只留「修改」「删除」两项（8 个
 * 「移到「X」」已删）；「修改」直接出色盘 openCatPop（选色即换
 * 分类，颜色即分类；备注在同一层里改）。 */
async function openCatItemMenu(it, color, anchorEl, x, y) {
  await loadCategories();
  const m = it.message;
  const menu = $("file-menu");
  menu.innerHTML = "";
  // QA 321：菜单打开期间后面的彩签面板不许消失——鼠标从条目移到
  // 菜单上会触发 ribbon-list 的 mouseleave 定时隐藏，先清掉定时器。
  clearTimeout(ribbonHideTimer);
  const addItem = (label, fn, danger) => {
    const b = document.createElement("button");
    b.textContent = label;
    if (danger) b.className = "fm-danger";
    b.addEventListener("click", async (e) => {
      // QA 339：菜单点按不许冒泡到 document——改色层是异步才开，
      // 开完后这下点按若落到 document 的色盘空白关闭处理里，会把
      // 刚打开的色盘当场关掉（rig 实测开后 1ms 即被藏）。
      e.stopPropagation();
      menu.classList.add("hidden");
      await fn();
    });
    menu.appendChild(b);
  };
  addItem(I18N.t("common.edit"), () => { openCatPop(m.id, anchorEl); });
  addItem(I18N.t("common.delete"), async () => {
    // QA 330：取消 = 一切照旧——确认框开着时列表不许藏（ribbonListShouldStay
    // 已认确认框）；且 250ms 内快速取消时，菜单藏掉那刻排上的隐藏定时器
    // 还没触发、确认框一关它就可能随后藏列表，所以取消时先清掉定时器、
    // 把点菜单前开着的列表恢复原样。确定才走删除（afterCatItemChanged
    // 按 QA 321 口径关掉已过期的列表，其余条目不动）。
    const listWasOpen = !$("ribbon-list").classList.contains("hidden");
    if (!(await showConfirm(I18N.t("tag.removeTagFromThisMessage"), I18N.t("common.delete")))) {
      if (listWasOpen) {
        clearTimeout(ribbonHideTimer);
        $("ribbon-list").classList.remove("hidden");
      }
      return;
    }
    try {
      await invoke("set_message_category", { messageId: m.id, color: null, note: null });
      showToast(I18N.t("tag.tagRemoved"));
      afterCatItemChanged(m.id);
    } catch (e) { showToast(I18N.t("common.failedToRemove") + e); }
  }, true);
  placeMenuAt(menu, x, y);
}
/** 条目改动后刷新：小片/彩签条/总览走共用刷新；抽屉开着按当前分类重列；
 * 悬浮列表若还开着就关掉（条目已不在该分类下）。 */
function afterCatItemChanged(mid) {
  refreshAllCategoryUI(mid);
  if (drawerOpen && drawerColor !== null) openCategoryDrawer(drawerColor);
  $("ribbon-list").classList.add("hidden");
}

/** 归类变化后统一刷新：该消息小片、彩签条、总览（在该视图时）。 */
function refreshAllCategoryUI(mid) {
  if (mid) {
    const span = document.querySelector(`[data-mid="${mid}"] .msg-tags`);
    if (span) refreshMessageCategory(mid, span);
  }
  refreshRibbon();
  if (state.view === "tags") loadCategoryList();
}

/** 复制文字到系统剪贴板（与 AI 回答「复制」同一条 navigator.clipboard 路径），
 * 成败都给 toast，不静默。 */
async function copyText(text) {
  try {
    await navigator.clipboard.writeText(text);
    showToast(I18N.t("common.copied"));
    return;
  } catch (_) { /* 独立弹出窗口或无焦点态下回落后端原生剪贴板通道 */ }
  try {
    await invoke("copy_text_clipboard", { text });
    showToast(I18N.t("common.copied"));
  } catch (_) {
    showToast(I18N.t("settings.copyFailedTheSystemClipboardIsUnavailable"));
  }
}

/** 消息右键菜单（v2.5.1 补齐）：文字消息给「复制」；文件消息（含图片——
 * 都是落盘文件）复用文件菜单，「打开文件位置」「复制文件」都在里面；
 * 其余项与悬停动作一致（收藏/置顶/引用/问AI）。菜单容器与文件菜单共用
 * #file-menu（点外关闭逻辑现成）。 */
function openMsgMenu(m, x, y, ai = false) {
  if (m.kind === "file") { openFileMenu(m.id, x, y); return; }
  if (m.kind === "imagegroup") { openGroupMenu(m, x, y); return; }
  if (m.kind === "system") return;
  const menu = $("file-menu");
  menu.innerHTML = "";
  // v2.6.6 #13/#14：菜单按区域生成、文案随状态——AI 区引用走 AI 引用条
  // （原实现复用聊天引用、点了没反应且语义错位），不出现「问AI」；
  // 收藏/置顶文案按当前状态出（取消收藏/取消置顶），与气泡动作列同源。
  const favLabel = state.favIds.has(m.id) ? I18N.t("tag.removeFromFavorites") : I18N.t("tag.favorite");
  const pinLabel = state.pinIds.has(m.id) ? I18N.t("tag.unpin") : I18N.t("tag.pin");
  let items;
  if (ai) {
    items = [
      [I18N.t("common.copy"), () => copyText(m.body)],
      [favLabel, () => toggleMark(m.id, "favorite")],
      [pinLabel, () => toggleMark(m.id, "pin")],
      [I18N.t("chat.quote"), () => showAiQuoteBar(m)],
    ];
    if (m.sender === "ai") items.push([I18N.t("ai.regenerate"), () => regenerateAi(m)]);
    const rowEl = document.querySelector(`#ai-messages [data-mid="${m.id}"]`);
    if (rowEl && rowEl.querySelector(".msg-toggle")) {
      items.push([state.collapsedIds.has(m.id) ? I18N.t("chat.expand") : I18N.t("chat.collapse"), () => {
        const t = rowEl.querySelector(".msg-toggle");
        if (t) t.click();
      }]);
    }
  } else {
    items = [
      [I18N.t("common.copy"), () => copyText(m.body)],
      [favLabel, () => toggleMark(m.id, "favorite")],
      [pinLabel, () => toggleMark(m.id, "pin")],
      [I18N.t("chat.quote"), () => setReply(m)],
      [I18N.t("ai.askAi"), () => askAiAbout(m)],
    ];
  }
  for (const [label, fn] of items) {
    const b = document.createElement("button");
    b.textContent = label;
    b.addEventListener("click", async () => {
      menu.classList.add("hidden");
      try { await fn(); } catch (e) { showToast(I18N.t("common.operationFailed") + e); }
    });
    menu.appendChild(b);
  }
  placeMenuAt(menu, x, y);
}

// ---------- 文件菜单 ----------
async function openFileMenu(mid, x, y) {
  const menu = $("file-menu");
  let info = null;
  try { info = await invoke("file_info", { messageId: mid }); } catch (_) { /* 忽略 */ }
  const exists = !!(info && info.exists && info.path);
  menu.innerHTML = "";
  const items = [
    [I18N.t("common.open"), exists, async () => {
      // #9：后端按扩展名分类——文本/脚本回 "viewer" 走内置查看器，
      // 可执行类后端只做文件夹定位、其余系统打开，都不会执行脚本。
      const r = await invoke("open_file", { path: info.path });
      if (r === "viewer") openTextViewer(info, mid);
    }, ""],
    [I18N.t("file.showInFolder"), exists, async () => { await invoke("reveal_file", { path: info.path }); }, ""],
    [I18N.t("file.copyFile"), exists, async () => {
      // 首选后端原生实现：Windows 写 CF_HDROP 文件本体（等同资源管理器
      // Ctrl+C，用户 2026-11-20 要求，Windows 上不再回退路径）；后端
      // 报 UNSUPPORTED 的平台（macOS/Linux 现状）维持旧有回退链。
      try {
        await invoke("copy_file_to_clipboard", { path: info.path });
        showToast(I18N.t("file.fileCopied"));
        return;
      } catch (e) {
        if (!String(e).startsWith("UNSUPPORTED")) {
          showToast(I18N.t("common.copyFailed") + e);
          return;
        }
      }
      try {
        const resp = await fetch("file://" + encodeURI(info.path));
        const blob = await resp.blob();
        await navigator.clipboard.write([new ClipboardItem({ [blob.type || "application/octet-stream"]: blob })]);
        showToast(I18N.t("settings.fileCopiedToClipboard"));
      } catch (_) {
        try {
          await navigator.clipboard.writeText(info.path);
          showToast(I18N.t("file.thisSystemDoesNotSupportCopyingTheFileItselfTheFilePathWasCopied"));
        } catch (_) {
          // WebKitGTK 等环境剪贴板整体不可用时，给中文提示，不把英文 DOM 异常抛给用户
          showToast(I18N.t("settings.copyFailedTheSystemClipboardIsUnavailable"));
        }
      }
    }, ""],
    [I18N.t("file.saveAs"), exists, async () => {
      const dst = await window.__TAURI__.dialog.save({ defaultPath: info.name });
      if (dst) {
        await invoke("copy_file_as", { src: info.path, dst });
        showToast(I18N.t("file.saved2"));
      }
    }, ""],
    // ㉖ 补齐：文件气泡右键菜单此前没有收藏/置顶，与文本气泡口径对齐
    // v2.6.6 #14：收藏文案随状态（取消收藏），与其它菜单同源
    [state.favIds.has(mid) ? I18N.t("tag.removeFromFavorites") : I18N.t("tag.favorite"), true, async () => { await toggleMark(mid, "favorite"); }, ""],
    [state.pinIds.has(mid) ? I18N.t("tag.unpin") : I18N.t("tag.pin"), true, async () => { await toggleMark(mid, "pin"); }, ""],
    [I18N.t("common.deleteRecord"), true, async () => {
      await invoke("delete_message", { messageId: mid });
      const row = document.querySelector(`[data-mid="${mid}"]`);
      if (row) {
        row.remove();
        state.renderedChat.delete(mid);
        state.renderedAi.delete(mid);
      }
      showToast(I18N.t("file.recordDeletedTheFileItselfIsKept"));
    }, "fm-danger"],
  ];
  for (const [label, enabled, fn, cls] of items) {
    const b = document.createElement("button");
    b.textContent = label;
    if (cls) b.className = cls;
    b.disabled = !enabled;
    b.addEventListener("click", async () => {
      menu.classList.add("hidden");
      try { await fn(); } catch (e) { showToast(I18N.t("common.operationFailed") + e); }
    });
    menu.appendChild(b);
  }
  if (!exists) {
    const hint = document.createElement("div");
    hint.className = "li-sub";
    hint.style.padding = "4px 10px";
    hint.textContent = I18N.t("file.theFileIsNoLongerAtItsOriginalLocationItMayNotHaveFinished");
    menu.appendChild(hint);
  }
  placeMenuAt(menu, x, y);
}
document.addEventListener("click", (e) => {
  const menu = $("file-menu");
  if (menu && !menu.classList.contains("hidden") && !menu.contains(e.target)) {
    menu.classList.add("hidden");
    // QA 321：点菜单外空白处关菜单后，面板按正常逻辑续藏（鼠标还停在
    // 面板/签条上时 scheduleHideRibbonList 内会拦下，不误藏）。
    scheduleHideRibbonList();
  }
  const fmtMenu = $("viewer-fmt-menu");
  if (fmtMenu && !fmtMenu.classList.contains("hidden") && !fmtMenu.contains(e.target)) fmtMenu.classList.add("hidden");
  const srcMenu = $("ai-source-menu");
  if (srcMenu && !srcMenu.classList.contains("hidden") && !srcMenu.contains(e.target)) srcMenu.classList.add("hidden");
  const clipModeMenu = $("clip-mode-menu");
  if (clipModeMenu && !clipModeMenu.classList.contains("hidden") && !clipModeMenu.contains(e.target)) clipModeMenu.classList.add("hidden");
  const clipCountMenu = $("clip-count-menu");
  if (clipCountMenu && !clipCountMenu.classList.contains("hidden") && !clipCountMenu.contains(e.target)) clipCountMenu.classList.add("hidden");
});

// ---------- 聊天页右上角彩签（分类） ----------
// 平时半透明贴边；悬停某个彩签弹出该分类在本会话的条目列表（备注优先），点条目定位；
// 点彩签本体连点轮换定位；右键彩签给分类改名（改名全类同步）。
state.ribbonMsgs = {};   // 颜色 → 本会话内该分类条目（时间正序）
state.ribbonCycle = {};  // 颜色 → 已定位次数（连点轮换）
async function refreshRibbon() {
  const ribbon = $("tag-ribbon");
  if (!ribbon) return;
  // QA 260 防重入：本函数在循环里逐色 await，两轮刷新重叠时旧轮会
  // 在新轮清屏之后继续贴签，同一分类贴出两条（用户实报「右侧两个」，
  // jsdom 并发复现坐实）。每轮领一个代号，过每个 await 后核对，
  // 已被新轮接管就整轮静默退出。
  const gen = (state.ribbonGen = (state.ribbonGen || 0) + 1);
  ribbon.innerHTML = "";
  state.ribbonMsgs = {};
  if (!state.peerConvId) { layoutDateRail(); return; }
  await loadCategories();
  if (gen !== state.ribbonGen) return;
  for (const c of state.categories) {
    if (!c.count) continue;
    let items = [];
    try { items = await invoke("list_messages_by_category", { color: c.color }); } catch (_) { continue; }
    if (gen !== state.ribbonGen) return;
    const mine = items.filter((it) => it.message.conversation_id === state.peerConvId);
    if (!mine.length) continue;
    state.ribbonMsgs[c.color] = mine;
    const tab = document.createElement("div");
    tab.className = "ribbon-tab";
    tab.style.borderLeft = `3px solid ${CAT_COLORS[c.color]}`;
    const name = document.createElement("span");
    name.className = "r-name";
    name.textContent = c.name;
    const count = document.createElement("span");
    count.className = "r-count";
    count.textContent = mine.length;
    tab.append(name, count);
    tab.title = I18N.t("common.clickToCycleThroughItsMessagesHoverToSeeTheListRightClickTo", { name: c.name });
    tab.addEventListener("click", () => {
      const list = state.ribbonMsgs[c.color] || [];
      if (!list.length) return;
      const n = (state.ribbonCycle[c.color] || 0) + 1;
      state.ribbonCycle[c.color] = n;
      const it = list[list.length - 1 - ((n - 1) % list.length)];
      locateMessage(state.peerConvId, it.message.id, CAT_COLORS[c.color]);
    });
    tab.addEventListener("mouseenter", () => showRibbonList(c.color, tab));
    tab.addEventListener("mouseleave", () => scheduleHideRibbonList());
    tab.addEventListener("contextmenu", (e) => { e.preventDefault(); openRenamePop(c.color, tab); });
    ribbon.appendChild(tab);
  }
  layoutDateRail(); // 彩签条高度变了，日期点列跟着重对位置（复测 #2）
}

let ribbonHideTimer = null;
// QA 322：面板是否应保持显示——菜单/色盘开着，或鼠标还在面板/签条上。
// 排定时器时与触发时各查一次（两处共用，口径一致）。
function ribbonListShouldStay() {
  if (!$("file-menu").classList.contains("hidden")) return true;
  if (!$("cat-pop").classList.contains("hidden")) return true;
  // QA 330：通用确认框（#modal）开着时也不许藏——点菜单「删除」后菜单先藏、
  // 确认框才开，中间 file-menu 的 mouseleave 会把 250ms 隐藏定时器排上；
  // 排上时与触发时各查一次（本函数两处共用），确认框开着触发时直接拦下。
  if (!$("modal").classList.contains("hidden")) return true;
  if ($("ribbon-list").matches(":hover")) return true;
  if (document.querySelector(".ribbon-tab:hover")) return true;
  return false;
}
function scheduleHideRibbonList() {
  // QA 321：右键菜单（#file-menu）或改色层（#cat-pop）开着时不许藏
  // 面板——鼠标从条目移到菜单上本就会触发 mouseleave 定时隐藏，
  // 菜单打开期间面板必须保持显示；关菜单/关改色层后恢复正常逻辑。
  // 鼠标还停在面板或签条上时不藏（点菜单外空白处关菜单后可能正停在面板上）。
  if (ribbonListShouldStay()) { clearTimeout(ribbonHideTimer); return; }
  ribbonHideTimer = setTimeout(() => {
    // QA 322：触发时再复查一次——定时器排上后、触发前菜单/色盘可能已打开
    // （菜单点「修改」后菜单先藏、色盘异步才开，中间窗口里 file-menu 的
    // mouseleave 会把定时器排上）；开着或鼠标已回面板上时不藏。
    if (ribbonListShouldStay()) return;
    $("ribbon-list").classList.add("hidden");
  }, 250);
}
function showRibbonList(color, tab) {
  clearTimeout(ribbonHideTimer);
  const box = $("ribbon-list");
  const items = state.ribbonMsgs[color] || [];
  box.innerHTML = "";
  const head = document.createElement("div");
  head.className = "rl-head";
  head.innerHTML = `<span class="cs-dot" data-color="${color}"></span><b>${esc(catName(color))}</b><span class="muted">${items.length} ${I18N.t("common.items")}</span>`;
  box.appendChild(head);
  for (const it of [...items].reverse()) {
    const d = document.createElement("div");
    d.className = "rl-item";
    d.innerHTML = `<div class="rl-note">${esc(it.note || msgSummary(it.message, 60))}</div><div class="rl-sub">${fmtDay(it.message.created_at)} ${fmtTime(it.message.created_at)}${it.note ? " · " + esc(msgSummary(it.message, 40)) : ""}</div>`;
    // 条目只显示一行（CSS 省略号）；悬停条目时用提示显示完整备注（无备注则显示摘要——图片组等内部载荷不许全文上提示，#11）
    d.title = it.note || msgSummary(it.message, 200);
    d.addEventListener("click", () => {
      box.classList.add("hidden");
      locateMessage(it.message.conversation_id, it.message.id, CAT_COLORS[color]);
    });
    // QA 315：右键出移动/改备注/移除菜单（复用 #file-menu）。
    d.addEventListener("contextmenu", (e) => {
      e.preventDefault(); e.stopPropagation();
      openCatItemMenu(it, color, d, e.clientX, e.clientY);
    });
    box.appendChild(d);
  }
  const r = tab.getBoundingClientRect();
  const main = $("main").getBoundingClientRect();
  box.style.top = Math.max(64, r.top - main.top) + "px";
  // QA 314：贴签条实测宽贴边——旧版 CSS 写死 right:150px（按签条最宽
  // 160px 留空），「代办 2」这类短签条只有六七十宽，列表与签条之间
  // 空出约 150px 死区（用户截图红框）。改按当前签条实测宽 + 8px 贴边。
  box.style.left = "";
  box.style.right = (r.width + 8) + "px";
  box.classList.remove("hidden");
  clampPopIntoView(box); // v1.0.3 #2：实测钳位防探底（高度另有 46vh 上限）
}
$("ribbon-list").addEventListener("mouseenter", () => clearTimeout(ribbonHideTimer));
$("ribbon-list").addEventListener("mouseleave", () => scheduleHideRibbonList());
// QA 321：鼠标在右键菜单上时清掉面板隐藏定时器，移出菜单时恢复正常逻辑。
$("file-menu").addEventListener("mouseenter", () => clearTimeout(ribbonHideTimer));
$("file-menu").addEventListener("mouseleave", () => scheduleHideRibbonList());

// ---------- 分类改名层 ----------
let renameColor = null;
function openRenamePop(color, anchor) {
  renameColor = color;
  $("rename-input").value = catName(color);
  const pop = $("rename-pop");
  pop.classList.remove("hidden");
  const r = anchor && anchor.getBoundingClientRect ? anchor.getBoundingClientRect() : null;
  if (r) {
    pop.style.top = (r.bottom + 6) + "px";
    pop.style.left = (r.left - 60) + "px";
  }
  clampPopIntoView(pop); // v1.0.3 #2：实测钳位，替代写死猜高/猜宽
  $("rename-input").focus();
  $("rename-input").select();
}
$("rename-cancel").addEventListener("click", () => $("rename-pop").classList.add("hidden"));
$("rename-save").addEventListener("click", async () => {
  const name = $("rename-input").value.trim();
  if (!name) return;
  try {
    await invoke("rename_category", { color: renameColor, name });
    $("rename-pop").classList.add("hidden");
    await refreshAfterCategoryRename();
  } catch (e) { showToast(I18N.t("common.failedToRename") + e); }
});
// 改名成功后的统一刷新：分类缓存、聊天里的小片、彩签悬浮列表、彩签页列表、打开中的详情标题。
async function refreshAfterCategoryRename() {
  await loadCategories();
  // v1.4.1：小片建行时已记下 color/note，改名直接原地更新文案与提示，零 IPC 往返。
  document.querySelectorAll(".msg-row .msg-tags .tag-chip").forEach((chip) => {
    const color = Number(chip.dataset.color);
    if (!Number.isFinite(color)) return;
    const note = chip.dataset.note || "";
    chip.textContent = catName(color);
    chip.title = note
      ? I18N.t("tag.noteClickToChangeTheCategoryRightClickToRenameTheCategory", { note })
      : I18N.t("tag.categoryClickToEditRightClickToRename", { v: catName(color) });
  });
  refreshRibbon();
  if (state.view === "tags") loadCategoryList();
  if (drawerColor !== null && drawerOpen) {
    const items = await invoke("list_messages_by_category", { color: drawerColor });
    $("drawer-title").textContent = I18N.t("tag.category2", { v: catName(drawerColor), length: items.length });
  }
}

// ---------- 彩签页详情抽屉内联改名 ----------
let drawerColor = null;
function resetCatRenameEdit() {
  $("cat-rename-edit").classList.add("hidden");
  $("drawer-title").classList.remove("hidden");
  $("btn-cat-rename").classList.remove("hidden");
}
$("btn-cat-rename").addEventListener("click", () => {
  if (drawerColor === null) return;
  $("cat-rename-input").value = catName(drawerColor);
  $("drawer-title").classList.add("hidden");
  $("btn-cat-rename").classList.add("hidden");
  $("cat-rename-edit").classList.remove("hidden");
  $("cat-rename-input").focus();
  $("cat-rename-input").select();
});
async function saveCatRename() {
  const name = $("cat-rename-input").value.trim();
  if (!name) { showToast(I18N.t("tag.theCategoryNameCannotBeEmpty")); $("cat-rename-input").focus(); return; }
  try {
    await invoke("rename_category", { color: drawerColor, name });
    resetCatRenameEdit();
    await refreshAfterCategoryRename();
  } catch (e) { showToast(I18N.t("common.failedToRename") + e); }
}
$("cat-rename-save").addEventListener("click", saveCatRename);
$("cat-rename-cancel").addEventListener("click", resetCatRenameEdit);
$("cat-rename-input").addEventListener("keydown", (e) => {
  if (e.key === "Enter") saveCatRename();
  else if (e.key === "Escape") resetCatRenameEdit();
});
document.addEventListener("click", (e) => {
  const pop = $("rename-pop");
  if (pop && !pop.classList.contains("hidden") && !pop.contains(e.target)) pop.classList.add("hidden");
});

// ---------- 搜索 ----------
let searchTimer = null;
$("search-input").addEventListener("input", () => {
  clearTimeout(searchTimer);
  searchTimer = setTimeout(async () => {
    const q = $("search-input").value.trim();
    const box = $("search-results");
    if (!q) { box.classList.add("hidden"); box.innerHTML = ""; return; }
    const msgs = await invoke("search_messages", { query: q });
    box.innerHTML = "";
    box.classList.remove("hidden");
    if (!msgs.length) box.innerHTML = `<div class="list-item"><div class="li-sub">${I18N.t("common.noMessageContaining")}“${esc(q)}”${I18N.t("chat.wasFound")}</div></div>`;
    for (const m of msgs.slice(0, 50)) {
      const item = document.createElement("div");
      item.className = "list-item";
      item.innerHTML = `<div class="li-sub">${fmtDay(m.created_at)} ${fmtTime(m.created_at)}</div><div>${esc(msgSummary(m, 80))}</div>`;
      item.addEventListener("click", () => locateMessage(m.conversation_id, m.id));
      box.appendChild(item);
    }
  }, 300);
});

// ---------- AI ----------
// ---------- ㉕ AI 会话体系：列表只属于 AI 页 ----------
// AI 会话与聊天（设备）会话是两回事：AI 页自带会话条，可新建、切换、
// 双击改名；发送跟随当前打开的会话（state.aiConvId）。ai-default
// 「AI 助手」是默认会话，问AI 的落点也固定在它。
let aiConvLoading = false;
async function loadAiConversations() {
  if (aiConvLoading) return;
  aiConvLoading = true;
  try {
    await loadAiConversationsInner();
  } finally {
    aiConvLoading = false;
  }
}
async function loadAiConversationsInner() {
  let convs;
  try {
    convs = await invoke("list_conversations");
  } catch (_) { return; }
  let aiConvs = convs.filter((c) => c.kind === "ai");
  // 「AI 助手」（ai-default）必须常驻会话条：它原先只在首次发 AI 消息
  // 时才落库，此前不显胶囊、删除回落也会被下面的有效性检查顶掉。
  // 缺行时补建（后端 INSERT OR IGNORE 幂等）后重拉一次。
  if (!aiConvs.some((c) => c.id === "ai-default")) {
    try {
      await invoke("ensure_ai_conversation");
      const again = await invoke("list_conversations");
      const refiltered = again.filter((c) => c.kind === "ai");
      aiConvs.length = 0;
      aiConvs.push(...refiltered);
    } catch (_) { /* 补建失败不挡列表渲染 */ }
  }
  // #3 胶囊顺序持久化：localStorage 存 id 顺序，拖拽排序后写回；
  // 新会话排在末尾（稳定排序，不打乱既有顺序）。
  let order = [];
  try { order = JSON.parse(localStorage.getItem("bl-ai-order") || "[]"); } catch (_) { order = []; }
  const rank = (id) => {
    const i = order.indexOf(id);
    return i < 0 ? Number.MAX_SAFE_INTEGER : i;
  };
  aiConvs.sort((a, b) => rank(a.id) - rank(b.id));
  // v2.6.6 #10②：「AI 助手」强制永远排第 1——存储顺序里就算被写到
  // 别处，恢复时也先把它摘出来钉回首位，其余按存储顺序。
  const di = aiConvs.findIndex((c) => c.id === "ai-default");
  if (di > 0) { const [d] = aiConvs.splice(di, 1); aiConvs.unshift(d); }
  if (!aiConvs.some((c) => c.id === state.aiConvId)) {
    state.aiConvId = aiConvs.length ? aiConvs[0].id : "ai-default";
  }
  const list = $("ai-conv-list");
  list.innerHTML = "";
  for (const c of aiConvs) {
    const chip = document.createElement("button");
    chip.className = "ai-conv-chip" + (c.id === state.aiConvId ? " active" : "");
    chip.textContent = c.title || I18N.t("ai.aiConversations");
    // v2.6.6 #10②：默认会话「AI 助手」全套保护——不可改名/删除/移动、
    // 永远第 1、唯一放行清空记录；禁用操作被触发时给 toast 不静默。
    const isDefault = c.id === "ai-default";
    chip.title = isDefault
      ? I18N.t("ai.aiAssistantIsTheDefaultConversationItCannotBeRenamedDeletedOr")
      : I18N.t("common.clickToOpenRightClickToRenameOrDeleteDragToReorder");
    chip.dataset.cid = c.id;
    // 已打开的会话点它不做任何事：重渲染会把紧接着的双击（改名）打断
    chip.addEventListener("click", () => {
      if (chip._dragged) { chip._dragged = false; return; }
      if (c.id !== state.aiConvId) openAiConversation(c.id);
    });
    chip.addEventListener("dblclick", (ev) => {
      ev.stopPropagation();
      if (isDefault) { showToast(I18N.t("ai.aiAssistantIsTheDefaultConversationAndCannotBeRenamed")); return; }
      renameAiChip(chip, c);
    });
    // #3 右键菜单：明确有「重命名」「删除」，不再只靠双击的隐形入口
    chip.addEventListener("contextmenu", (ev) => {
      ev.preventDefault();
      ev.stopPropagation();
      openAiChipMenu(chip, c, ev.clientX, ev.clientY);
    });
    // #3 拖拽排序：按下移动超过 6px 才算拖拽（不干扰点击/双击）
    // v2.6.6 #10②：默认会话本身不可拖（拖动尝试给 toast、不静默）；
    // 拖别人时落点钳制在它之后——越不过第 1 位（尝试越位同样提示）。
    chip.addEventListener("pointerdown", (ev) => {
      if (ev.button !== 0) return;
      const startX = ev.clientX;
      let dragging = false;
      let hintShown = false;
      const move = (mv) => {
        if (isDefault) {
          if (!hintShown && Math.abs(mv.clientX - startX) > 6) {
            hintShown = true;
            showToast(I18N.t("ai.aiAssistantIsTheDefaultConversationAndCannotBeMoved"));
          }
          return;
        }
        if (!dragging && Math.abs(mv.clientX - startX) > 6) {
          dragging = true;
          chip.classList.add("dragging");
        }
        if (!dragging) return;
        const siblings = [...list.querySelectorAll(".ai-conv-chip")];
        const target = siblings.find((el) => el !== chip
          && mv.clientX >= el.getBoundingClientRect().left
          && mv.clientX <= el.getBoundingClientRect().right);
        if (target) {
          const rect = target.getBoundingClientRect();
          if (target.dataset.cid === "ai-default") {
            // 只能落到默认会话之后；往它前面挤时提示一次
            if (mv.clientX < rect.left + rect.width / 2 && !hintShown) {
              hintShown = true;
              showToast(I18N.t("ai.aiAssistantIsPinnedAtTheTopAndCannotBeMovedAboveIt"));
            }
            list.insertBefore(chip, target.nextSibling);
          }
          else if (mv.clientX < rect.left + rect.width / 2) list.insertBefore(chip, target);
          else list.insertBefore(chip, target.nextSibling);
        }
      };
      const up = () => {
        document.removeEventListener("pointermove", move);
        document.removeEventListener("pointerup", up);
        if (dragging) {
          chip.classList.remove("dragging");
          chip._dragged = true;
          setTimeout(() => { chip._dragged = false; }, 50);
          const ids = [...list.querySelectorAll(".ai-conv-chip")].map((el) => el.dataset.cid);
          localStorage.setItem("bl-ai-order", JSON.stringify(ids));
        }
      };
      document.addEventListener("pointermove", move);
      document.addEventListener("pointerup", up);
    });
    list.appendChild(chip);
    if (c.id === state.aiConvId) $("ai-title").textContent = c.title || I18N.t("ai.aiAssistant");
  }
}

/** #3 AI 会话胶囊右键菜单（与文件菜单共用 #file-menu 容器）：
 * 重命名（走既有 renameAiChip，菜单关闭不重渲染、输入框不被打断）、
 * 删除（两步确认；默认会话「AI 助手」不可删，菜单里直接不给）。
 * v2.6.6 #10②：默认会话菜单只剩唯一放行的「清空聊天记录」（两步
 * 确认）；普通会话同样给清空入口（会话保留、只清消息）。 */
function openAiChipMenu(chip, conv, x, y) {
  const menu = $("file-menu");
  menu.innerHTML = "";
  const isDefault = conv.id === "ai-default";
  const entries = [];
  if (!isDefault) entries.push([I18N.t("common.rename"), () => renameAiChip(chip, conv), ""]);
  entries.push([I18N.t("chat.clearChatHistory"), null, ""]);
  if (!isDefault) {
    entries.push([I18N.t("chat.deleteConversation"), null, "fm-danger"]);
  }
  for (const [label, fn, cls] of entries) {
    const b = document.createElement("button");
    b.textContent = label;
    if (cls) b.className = cls;
    b.addEventListener("click", async () => {
      if (label === I18N.t("chat.clearChatHistory")) {
        if (state.aiGenerating) {
          showToast(I18N.t("ai.aiIsStillGeneratingPleaseWait"));
          return;
        }
        // v1.0.2 ④：与设置页范围清空复用同一对话框（会话模式 + 同一
        // 「同时删除相关文件」勾选），口径一致；对话框 + 通用二次确认
        // 本就是两步确认，不再另做菜单内两步武装。
        menu.classList.add("hidden");
        openClearModal({ kind: "conversation", convId: conv.id, title: conv.title || I18N.t("ai.aiConversations") });
        return;
      }
      if (label === I18N.t("chat.deleteConversation")) {
        // 两步确认：第一下把按钮变成确认文案，第二下才真删
        if (!b.dataset.armed) {
          b.dataset.armed = "1";
          b.textContent = I18N.t("chat.deleteItAllMessagesWillBeIncluded");
          // QA 343：确认文案比原按钮长，菜单须按新文案重算宽并重定位，
          // 否则靠右缘打开时可用宽不够、文案折行。
          placeMenuAt(menu, x, y);
          return;
        }
        menu.classList.add("hidden");
        try {
          await invoke("delete_ai_conversation", { conversationId: conv.id });
          if (state.aiConvId === conv.id) {
            state.aiConvId = "ai-default";
            await loadAiMessages();
          }
          await loadAiConversations();
          showToast(I18N.t("chat.conversationDeleted"));
        } catch (e) { showToast(I18N.t("common.failedToDelete") + e); }
        return;
      }
      menu.classList.add("hidden");
      try { await fn(); } catch (e) { showToast(I18N.t("common.operationFailed") + e); }
    });
    menu.appendChild(b);
  }
  placeMenuAt(menu, x, y);
}

function openAiConversation(id) {
  if (state.aiGenerating) { showToast(I18N.t("ai.aiIsStillGeneratingPleaseWait")); return; }
  state.aiConvId = id;
  loadAiConversations();
  loadAiMessages();
  refreshPinBar();
}

function renameAiChip(chip, conv) {
  // v2.6.6 #10② 纵深防御：默认会话任何路径都不进改名（后端亦有守卫）
  if (conv.id === "ai-default") { showToast(I18N.t("ai.aiAssistantIsTheDefaultConversationAndCannotBeRenamed")); return; }
  const input = document.createElement("input");
  input.className = "text-input";
  input.value = conv.title || "";
  chip.textContent = "";
  chip.appendChild(input);
  input.focus();
  input.select();
  let done = false;
  const commit = async (save) => {
    if (done) return;
    done = true;
    const title = input.value.trim();
    if (save && title && title !== conv.title) {
      try {
        await invoke("rename_ai_conversation", { conversationId: conv.id, title });
      } catch (e) { showToast(I18N.t("common.failedToRename") + e); }
    }
    loadAiConversations();
  };
  input.addEventListener("keydown", (e) => {
    if (e.key === "Enter") commit(true);
    else if (e.key === "Escape") commit(false);
    e.stopPropagation();
  });
  input.addEventListener("blur", () => commit(true));
  input.addEventListener("click", (e) => e.stopPropagation());
  input.addEventListener("dblclick", (e) => e.stopPropagation());
}

// v2.6.6 #6：AI 会话条滚轮横滚——纵向滚轮转横向滚动，溢出胶囊可达
$("ai-conv-list").addEventListener("wheel", (e) => {
  const el = $("ai-conv-list");
  if (el.scrollWidth <= el.clientWidth) return;
  const d = Math.abs(e.deltaY) >= Math.abs(e.deltaX) ? e.deltaY : e.deltaX;
  if (!d) return;
  e.preventDefault();
  el.scrollLeft += d;
}, { passive: false });

$("btn-ai-new-conv").addEventListener("click", async () => {
  if (state.aiGenerating) { showToast(I18N.t("ai.aiIsStillGeneratingPleaseWait")); return; }
  try {
    const conv = await invoke("create_ai_conversation", { title: null });
    state.aiConvId = conv.id;
    await loadAiConversations();
    await loadAiMessages();
    refreshPinBar();
    $("ai-input").focus();
  } catch (e) { showToast(I18N.t("chat.failedToCreateAConversation") + e); }
});

async function loadAiMessages() {
  if (state.locateInProgress) return; // ㉔：定位链路自己管加载，不并发重铺
  await refreshFavIds();
  await refreshPinIds();
  await refreshAiAttMap();
  const msgs = await invoke("list_messages", { conversationId: state.aiConvId, limit: 200 });
  const container = $("ai-messages");
  container.innerHTML = "";
  state.renderedAi.clear();
  for (const m of msgs) appendMessage(container, m, state.renderedAi, { ai: true });
  updateAiState();
  // QA 307：整表重渲染是异步完成的，switchView 的重贴底可能赶在
  // 渲染前；渲染落定后再补一轮（follow 关时内部跳过、不抢位置）。
  resnapIfFollowing();
}

// ---- AI 等待态 / 跟随滚动 / 思考开关（④⑤⑥，v2.6.1）----
// ④ 此前发出问题后界面零反馈：问题落库要等回答事件才显形、首片到达
// 前流式气泡根本不存在，走对方转发时十几秒没动静像卡死。现在三入口
// 发出即显等待气泡，首片到达原地转流式渲染。
// ⑥ 流式跟随只在距底 ≤80px 时发生；用户上滑看历史不再被抢滚动，
// AI 页右下角给「回到最新」按钮（聊天页已有同类按钮 btn-bottom）。
function nearBottomEl(el, px = 80) {
  return el.scrollHeight - el.scrollTop - el.clientHeight <= px;
}
/** 跟随容差（v1.0.4 复测 #5，用户拍板）：距底未超过最后 4 条消息
 * 行的总高不算停跟随（封顶一屏高、最少 120px、无消息行兜底
 * 320px）——手滑上滑一点点不再误停；超过才停，滑回容差内恢复。 */
function followTolerancePx(el) {
  const rows = el.querySelectorAll(".msg-row");
  if (!rows.length) return 320;
  const last = rows[rows.length - 1];
  const from = rows[Math.max(0, rows.length - 4)];
  const px = last.offsetTop + last.offsetHeight - from.offsetTop;
  return Math.min(Math.max(px, 120), el.clientHeight || px);
}
/** 滚动跟随的判定侧：距离说了算，但只有用户手势在场时才许停
 * 跟随——图片迟加载、程序定位等非手势变高/滚动同样触发 scroll
 * 事件，不能误停（代价模型：手势+超容差才停，任一 scroll 落进
 * 容差内即恢复跟随）。 */
function watchScrollDiscipline(el, key) {
  if (!el) return;
  let lastGestureAt = 0;
  let barDragging = false;
  const gesture = () => { lastGestureAt = Date.now(); };
  el.addEventListener("wheel", gesture, { passive: true });
  el.addEventListener("touchmove", gesture, { passive: true });
  el.addEventListener("keydown", (e) => {
    if (["PageUp", "PageDown", "ArrowUp", "ArrowDown", "Home", "End", " "].includes(e.key)) gesture();
  });
  el.addEventListener("pointerdown", (e) => {
    // 拖滚动条：指针落在容器右缘滚动条区域（clientWidth 之外）
    const r = el.getBoundingClientRect();
    if (e.clientX >= r.left + el.clientWidth) { barDragging = true; gesture(); }
  });
  window.addEventListener("pointerup", () => { barDragging = false; });
  window.addEventListener("pointercancel", () => { barDragging = false; }); // 评审整改：指针被系统取消也要复位，否则 barDragging 永真、程序性变高会误停跟随
  el.addEventListener("scroll", () => {
    // QA 362：以下状态的 scroll 事件不记锚点、不改跟随——位置不是
    // 用户的阅读位置，记了就是脏锚点：最小化时视口塌陷，气泡换行
    // 变高、浏览器滚动锚定把 scrollTop 抬上去（实测 1x1 塌陷：
    // 7995→10403），再由本事件把锚点改写成塌陷布局值；恢复时布局
    // 回落不完全（content-visibility 让屏外行保持塌陷高，实测一行
    // 217px 未回落、总高多 152px），scrollTop 钉在过期总高的
    // 底部，锚点距底约 0，resnap 便贴底、用户回到最新。clientHeight
    // < 40 为放宽口径：真机最小化瞬间可能有非零过渡尺寸，极矮视口
    // 下的滚动同样不是阅读位置。
    if (document.hidden || el.offsetParent === null || el.clientHeight < 40 || el.scrollHeight <= 0) return;
    const dist = el.scrollHeight - el.scrollTop - el.clientHeight;
    // QA 359：记滚动锚点——每次 scroll 事件都记（程序贴底/跟随同样
    // 触发 scroll），锚点恒为关窗前的最后位置；clientHeight 一并记，
    // 恢复时用离开时的视口高判真贴底，关窗期间窗口尺寸变了也不误判。
    state.scrollAnchor[key] = { top: el.scrollTop, height: el.scrollHeight, client: el.clientHeight };
    if (dist <= followTolerancePx(el)) {
      state.follow[key] = true;
    } else if (barDragging || Date.now() - lastGestureAt < 500) {
      state.follow[key] = false;
    }
  }, { passive: true });
}
watchScrollDiscipline($("messages"), "chat");
watchScrollDiscipline($("ai-messages"), "ai");
/** QA 359：恢复时判“真贴底”——按离开前的滚动锚点算距底，约 0 才算
 * 贴底；容差内但非零（如上滑 3 行，距底 180px < 240px 容差）是有意
 * 阅读位置，不许贴底。2px 容忍亚像素取整，一行气泡至少约 40px，
 * 不会误判。无锚点（从未滚过）沿旧行为返回 true：跟随即贴底。
 * 距底用锚点自带的 clientHeight 算——关窗期间窗口尺寸变了也不误判。 */
function wasAtBottom(key) {
  const a = state.scrollAnchor[key];
  if (!a) return true;
  // QA 362：脏锚点防御——client/height 非正（塌陷布局、零尺寸容器
  // 下记的值）不能算贴底，否则 height-top-client 可能恰为 0 而误判。
  if (a.client <= 0 || a.height <= 0) return false;
  return a.height - a.top - a.client <= 2;
}
/** 窗口恢复/重新获焦时把跟随中的容器重贴底（v1.0.4 验后 #7）：后台
 * 收到消息时追加只做一次同步贴底，可窗口隐藏/最小化期间 WebView2
 * 挂起布局、scrollHeight 停在旧值，图片等元素恢复后才定型变高，
 * 底就贴不住、看着像没跟随。恢复时按即时+rAF+180ms 三拍补贴；
 * 跟随已关（用户手势停过）绝不贴——滚动定版不破。容器内图片迟
 * 加载定型同理：load 后跟随开着就补一拍。
 * QA 359：三拍贴底只在“真贴底”（锚点距底约 0）时做；容差内上滑
 * （锚点距底 >0）按锚点还原离开时的阅读位置、不贴底。 */
function resnapIfFollowing() {
  // QA 325：定位期间不重贴底——locateMessage 先调 switchView，switchView 调
  // 本函数会把滚动条三拍贴到旧内容的底部（“先滚一点”），再与定位的跳跃打架；
  // 定位自己管滚动位置。
  if (state.locateInProgress || isWindowMinimizedOrHidden()) return;
  for (const [c, key] of [[$("messages"), "chat"], [$("ai-messages"), "ai"]]) {
    if (!c || c.offsetParent === null) continue;
    const syncBtn = key === "chat" ? syncBottomBtn : syncAiBottomBtn;
    if (!state.follow[key]) { syncBtn(); continue; }
    // QA 333：跟随开着但尾部被裁时，挂载底不是真底——跳到真最新
    // （与旧行为一致：以前全量挂载时这里贴的就是真底）。
    if (key === "chat" && state.chatHasNewer) { jumpToLatestChat(); continue; }
    // QA 359：容差内上滑不贴底，按锚点还原阅读位置（单次还原；
    // 视口上方图片迟定型会让内容略移，但绝不抢到底部）。
    if (!wasAtBottom(key)) {
      const a = state.scrollAnchor[key];
      if (a && Math.abs(c.scrollTop - a.top) > 1) c.scrollTop = a.top;
      syncBtn();
      continue;
    }
    // QA 346 / v1.4.4 / v1.4.5：延时拍认定位旗与最小化态，已在底部（误差 ≤1px）时不重复写 scrollTop，
    // 但始终同步「回到底部」按钮显隐，防止窗口恢复后残留误显按钮。
    const snap = () => {
      if (state.follow[key] && !state.locateInProgress && !isWindowMinimizedOrHidden()) {
        const maxTop = Math.max(0, c.scrollHeight - c.clientHeight);
        if (Math.abs(maxTop - c.scrollTop) > 1) c.scrollTop = maxTop;
        syncBtn();
      }
    };
    snap();
    requestAnimationFrame(snap);
    setTimeout(snap, 180);
  }
}
// v1.4.4 / v1.4.5：任务栏点击恢复时 focus / visibilitychange / window-restored 三路事件会先后到达，
// 合并为单次延时贴底与按钮同步（从最小化隐藏态恢复时避开 200ms DWM 缩放动画，且 250ms 内不重复跑）。
let _wakeResnapTimer = 0;
let _lastWakeResnapAt = 0;
function scheduleWindowWakeResnap(delayMs = 16) {
  if (_wakeResnapTimer) return;
  if (Date.now() - _lastWakeResnapAt < 250) return;
  _wakeResnapTimer = setTimeout(() => {
    _wakeResnapTimer = 0;
    if (!isWindowMinimizedOrHidden()) {
      _lastWakeResnapAt = Date.now();
      resnapIfFollowing();
    }
  }, delayMs);
}
if (!window.__VIEWER_REQ__) {
  window.addEventListener("focus", () => scheduleWindowWakeResnap(pageWasHidden ? 220 : 16));
  listen("window-restored", () => scheduleWindowWakeResnap(16)).catch(() => {});
  document.addEventListener("visibilitychange", () => { if (!document.hidden) scheduleWindowWakeResnap(220); });
}
for (const [c, key] of [[$("messages"), "chat"], [$("ai-messages"), "ai"]]) {
  if (!c) continue;
  c.addEventListener("load", (e) => {
    // QA 325：定位期间不贴底（同 resnapIfFollowing：定位自己管滚动位置，
    // 窗口里图片迟加载定型时不许把滚动条抢到底部）。
    // QA 359：同类——图片迟加载定型时只在真贴底才补贴，容差内上滑
    // 阅读时不许把视图抢到底部。
    if (e.target && e.target.tagName === "IMG" && state.follow[key] && !state.locateInProgress && wasAtBottom(key)) {
      requestAnimationFrame(() => { if (state.follow[key] && !state.locateInProgress && wasAtBottom(key)) c.scrollTop = c.scrollHeight; });
    }
  }, true);
}
function syncAiBottomBtn() {
  const c = $("ai-messages");
  if (!c || isWindowMinimizedOrHidden() || c.offsetParent === null || c.clientHeight < 40 || c.scrollHeight <= 0) return;
  $("btn-ai-bottom").classList.toggle("hidden", nearBottomEl(c, 80));
}
// 默认 AI 这次会走哪条路（与 updateAiState 的口径一致）：local 本机；
// peer 对方；auto 本机配好走本机、否则走对方。等待文案据此区分。
function aiRouteIsPeer() {
  if (state.aiSource === "local") return false;
  if (state.aiSource === "peer") return true;
  return !state.aiLocalReady;
}
function aiWaitingText(peer) {
  return peer ? I18N.t("ai.waitingForThePeerSAiToReply") : I18N.t("ai.waitingForAiToReply");
}
function showAiWaiting(opts = {}) {
  clearAiWaiting();
  const container = $("ai-messages");
  const row = document.createElement("div");
  row.className = "msg-row";
  row.id = "ai-waiting-row";
  row.innerHTML = `<div class="msg"><div class="bubble ai-waiting"><span class="wait-dots"><i></i><i></i><i></i></span>${aiWaitingText(aiRouteIsPeer())}</div></div>`;
  // 锚定纪律（#1，v2.6.6 修正）：新提问必须走 bindNext——问题行还
  // 没落库渲染，先挂末尾不绑任何旧消息，问题行到达时 appendMessage
  // 把等待行绑到它正下方。只有重新生成（问题已在列表里）才走默认
  // 分支锚到最后一条问题之后。旧版新提问也走默认分支：等待行被插
  // 到「上一问」之后、锚点错绑上一问 id，新问题到达时归位永不
  // 触发——等待与流式气泡（同一行原地转的）全程卡在上一条 AI
  // 回复上方，落库重载才恢复（v2.6.5 验后 #1 真机实锤）。
  placeAiWaitingRow(container, row, opts);
  container.scrollTop = container.scrollHeight;
  syncAiBottomBtn();
  state.streamEl = row.querySelector(".bubble");
  state.streamText = "";
  state.streamWaiting = true;
}
function clearAiWaiting() {
  const r = $("ai-waiting-row");
  if (r) r.remove();
  delete state.aiWaitRows["ai-messages"];
  if (state.streamWaiting) {
    state.streamEl = null;
    state.streamText = "";
    state.streamWaiting = false;
  }
}
// ⑤ 思考模式开关：AI 页开关是唯一状态源（localStorage 持久化），
// @AI/问AI/重新生成都读同一个值随请求带上。后端仅对 DeepSeek 兼容
// 接口真正下发 thinking 参数，其余接口忽略并回执提示（见
// ai_thinking_note 事件）。
function currentThinking() {
  // 只在勾选时携带 true：未勾选传 null（不干预）——否则不支持思考
  // 开关的接口每次回答都会误报「已忽略该设置」（自测抓到后修）
  const el = $("ai-thinking");
  return el && el.checked ? true : null;
}

/** #5 自动命名标题（v2.6.5 定案）：首条用户消息截短——上限 10 字、
 * 宁短勿长；优先在标点/空白处断开（断点须落在第 4 字之后，太靠前的
 * 断点丢信息不如满额截断）；纯附件无文字返回 null（保留「新会话」）。 */
function autoNameFromText(text) {
  const t = (text || "").replace(/\s+/g, " ").trim();
  if (!t) return null;
  if (t.length <= 10) return t;
  const head = t.slice(0, 10);
  const marks = ["，", "。", "、", "；", "：", "！", "？", ",", ".", " ", "…", "—"];
  let cut = -1;
  for (const mk of marks) cut = Math.max(cut, head.lastIndexOf(mk));
  return cut >= 4 ? head.slice(0, cut) : head;
}

/** #5 自动命名：只对仍叫「新会话」的会话命名一次（命名后标题不再是
 * 「新会话」，天然只发生一次）；用户手改过的标题永不覆盖；「AI 助手」
 * （ai-default）不参与。失败静默——命名是锦上添花，不打扰提问。 */
async function maybeAutoNameAiConversation(text) {
  const cid = state.aiConvId;
  if (!cid || cid === "ai-default") return;
  const name = autoNameFromText(text);
  if (!name) return;
  try {
    const convs = await invoke("list_conversations");
    const conv = (convs || []).find((c) => c.id === cid && c.kind === "ai");
    if (!conv || conv.title !== "新会话") return;
    await invoke("rename_ai_conversation", { conversationId: cid, title: name });
    loadAiConversations();
  } catch (_) { /* 静默 */ }
}

// ---------- AI 文本附件（v1.0.1） ----------
// 只收文本类文件：类型判定与查看器共用 TEXT_EXTS；图片/二进制明确
// 拒绝（文本模型看不了图，不假装能收）。上限：单件 512 KB、合计
// 512 KB、最多 5 个——超限 toast 拒绝、不静默截断（后端还有第二道闸）。
const AI_ATT_MAX_SINGLE = 512 * 1024;
const AI_ATT_MAX_TOTAL = 512 * 1024;
const AI_ATT_MAX_COUNT = 5;

function renderAiAttachBar() {
  const bar = $("ai-attach-bar");
  const list = $("ai-attach-list");
  list.innerHTML = "";
  for (const f of state.aiPendingAtt) {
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
      state.aiPendingAtt = state.aiPendingAtt.filter((q) => q.path !== f.path);
      renderAiAttachBar();
    });
    chip.appendChild(label);
    chip.appendChild(x);
    list.appendChild(chip);
  }
  $("ai-attach-count").textContent = state.aiPendingAtt.length
    ? I18N.t("ai.attachmentsQueuedSentToAiTogetherWithTheQuestion", { length: state.aiPendingAtt.length }) : "";
  bar.classList.toggle("hidden", state.aiPendingAtt.length === 0);
}
$("ai-attach-clear").addEventListener("click", () => {
  state.aiPendingAtt = [];
  renderAiAttachBar();
});

/** 把一批路径逐个校验入 AI 附件队列：类型不对/超限的逐个 toast 说明
 * 并跳过，不连累其余。返回实际入队数量。 */
async function stageAiFilePaths(paths) {
  let added = 0;
  for (const path of paths || []) {
    if (!path || state.aiPendingAtt.some((q) => q.path === path)) continue;
    const base = String(path).split(/[\\/]/).pop() || path;
    let info;
    try { info = await invoke("file_attach_info", { path }); }
    catch (err) { showToast(I18N.t("common.couldNotAdd", { base: base, err: humanizeWsaError(err) })); continue; }
    if (!TEXT_EXTS.has(fileExt(info.name))) {
      showToast(I18N.t("ai.isNotATextFileAiAttachmentsOnlySupportTextFiles", { name: info.name }));
      continue;
    }
    if (info.size > AI_ATT_MAX_SINGLE) {
      showToast(I18N.t("common.exceedsThe512KbPerFileLimitAndWasNotAdded", { name: info.name }));
      continue;
    }
    if (state.aiPendingAtt.length >= AI_ATT_MAX_COUNT) {
      showToast(I18N.t("ai.atMostAttachmentsWasNotAdded", { AI_ATT_MAX_COUNT: AI_ATT_MAX_COUNT, name: info.name }));
      continue;
    }
    const total = state.aiPendingAtt.reduce((s, q) => s + q.size, 0) + info.size;
    if (total > AI_ATT_MAX_TOTAL) {
      showToast(I18N.t("file.totalAttachmentSizeWouldExceedThe512KbLimitWasNotAdded", { name: info.name }));
      continue;
    }
    try {
      const data = await invoke("read_text_file", { path });
      const dec = decodeTextBytes(base64ToBytes(data.base64));
      const content = dec.text.replace(/\r\n/g, "\n").replace(/\r/g, "\n");
      state.aiPendingAtt.push({ path, name: info.name, size: info.size, content });
      added++;
    } catch (err) { showToast(I18N.t("common.failedToRead", { name: info.name, err: humanizeWsaError(err) })); }
  }
  if (added) renderAiAttachBar();
  return added;
}

$("btn-ai-file").addEventListener("click", async () => {
  if (state.pickingAiFiles) return;
  state.pickingAiFiles = true;
  try {
    const picked = await window.__TAURI__.dialog.open({ multiple: true, directory: false });
    if (!picked) return;
    const paths = Array.isArray(picked) ? picked : [picked];
    const added = await stageAiFilePaths(paths);
    if (paths.length && added === 0 && !state.aiPendingAtt.length) {
      /* 逐个的拒绝原因已在 stageAiFilePaths 里 toast 过，这里不叠提示 */
    }
    $("ai-input").focus();
  } catch (e) { showToast(I18N.t("file.failedToSelectAFile") + e); }
  finally { state.pickingAiFiles = false; }
});

/** 刷新当前 AI 会话的附件清单（渲染文件片用）。 */
async function refreshAiAttMap() {
  try {
    state.aiAttMap = await invoke("ai_attachments_map", { conversationId: state.aiConvId });
  } catch (_) { state.aiAttMap = {}; }
}

/** 给一条 AI 用户消息的气泡挂附件文件片（名+大小，点击开查看器）。 */
function fillAiAttChips(rowEl, m) {
  const atts = state.aiAttMap[m.id];
  if (!atts || !atts.length) return;
  const bubble = rowEl.querySelector(".bubble");
  if (!bubble || bubble.querySelector(".ai-att-list")) return;
  const list = document.createElement("div");
  list.className = "ai-att-list";
  for (const a of atts) {
    const chip = document.createElement("span");
    chip.className = "attach-chip ai-att-chip";
    chip.title = I18N.t("file.clickToViewTheAttachment");
    const label = document.createElement("span");
    label.className = "attach-name";
    label.textContent = `${a.name} · ${fmtSize(a.size)}`;
    chip.appendChild(label);
    chip.addEventListener("click", () => openTextViewer({ name: a.name, path: a.path }, null));
    list.appendChild(chip);
  }
  bubble.appendChild(list);
}

async function sendAi() {
  const text = $("ai-input").value.trim();
  const ref = state.pendingAskRef;
  const atts = state.aiPendingAtt;
  if (state.aiGenerating) return;
  if (!text && !ref && !atts.length) return;
  state.follow.ai = true;
  if (!(await aiReadyOrRemind())) return;
  $("ai-input").value = ""; autoGrow($("ai-input"));
  state.aiGenerating = true;
  $("btn-ai-stop").classList.remove("hidden");
  showAiWaiting({ bindNext: true }); // 新提问：锚点绑随后到达的问题行（#1）
  try {
    if (ref) {
      // ㉒ 引用模式：引用消息作上下文 + 用户文字作问题一起发出；
      // 没输文字则 extra 为空，后端按引用原文问（兜底）。
      // v1.0.1：带附件时把附件内容按同一包裹格式拼进 extra 随问题走
      // （内容确实送达模型；但引用路径的落库正文本就是组装全文，
      // 文件片不单独登记——附件落库/文件片只在普通发送路径，见报告）
      let extra = text;
      if (atts.length) {
        const blocks = atts.map((a) => I18N.t("file.attachment", { name: a.name, content: a.content })).join("\n\n");
        extra = extra ? `${extra}\n\n${blocks}` : blocks;
      }
      await invoke("ai_ask_message", {
        conversationId: ref.convId, messageId: ref.msgId,
        thinking: currentThinking(), extra: extra || null,
      });
      if (atts.length) {
        state.aiPendingAtt = [];
        renderAiAttachBar();
      }
      clearAskRef();
    } else {
      await invoke("ai_send", {
        text, thinking: currentThinking(), conversationId: state.aiConvId,
        attachments: atts.map((a) => ({ name: a.name, content: a.content })),
      });
      if (atts.length) {
        state.aiPendingAtt = [];
        renderAiAttachBar();
      }
      // #5：首条消息发出后给「新会话」自动命名（截短规则见上）；
      // 纯附件无文字时用首个附件名兜底
      maybeAutoNameAiConversation(text || (atts.length ? atts[0].name : ""));
    }
  } catch (e) {
    showToast(I18N.t("ai.failedToAskAi") + e);
  } finally {
    state.aiGenerating = false;
    clearAiWaiting();
    state.streamEl = null;
    state.streamText = "";
    $("btn-ai-stop").classList.add("hidden");
    if (ref) loadAiMessages();
    else if (atts.length) { await refreshAiAttMap(); loadAiMessages(); }
  }
}
async function regenerateAi() {
  if (state.aiGenerating) return;
  state.aiGenerating = true;
  $("btn-ai-stop").classList.remove("hidden");
  showAiWaiting(); // 重新生成：问题已在列表，默认分支锚到它之后（#1）
  try {
    await invoke("ai_regenerate", { thinking: currentThinking(), conversationId: state.aiConvId });
    await loadAiMessages();
  } catch (e) { showToast(I18N.t("ai.failedToRegenerate") + e); }
  state.aiGenerating = false;
  clearAiWaiting();
  state.streamEl = null;
  state.streamText = "";
  $("btn-ai-stop").classList.add("hidden");
}
// 聊天 @AI 回答的重新生成（⑭）见下方 chatRegenerateAi（与 chatAiBusy 同处）。
$("btn-local-api").addEventListener("click", () => {
  switchView("settings");
  setTimeout(() => $("local-api-section").scrollIntoView({ behavior: "smooth" }), 60);
});
/** AI 页副标题：如实说明默认 AI 当前走哪条路（本机 / 对方设备 / 自动）。 */
async function updateAiState() {
  try {
    const cfg = await invoke("get_ai_config");
    const ready = !!(cfg.has_key && cfg.base_url && cfg.model);
    state.aiLocalReady = ready;
    state.aiLocalModel = cfg.model || "";
    const src = await invoke("get_ai_source").catch(() => "auto");
    state.aiSource = src;
    paintAiSource(src);
    const peerLabel = state.peerName || I18N.t("conn.peerDevice");
    const aiStateText =
      src === "local"
        ? ready ? I18N.t("ai.defaultAiLocalAi", { model: cfg.model }) : I18N.t("ai.defaultAiLocalAiNotConfiguredYet")
        : src === "peer"
          ? state.connected ? I18N.t("ai.defaultAiSAiViaThePeer", { peerLabel: peerLabel }) : I18N.t("ai.defaultAiPeerDeviceAiNoDeviceConnected")
          : ready
            ? I18N.t("ai.defaultAiAutomaticUsingTheLocalAiSetup")
            : state.connected
              ? I18N.t("ai.defaultAiAutomaticLocalAiNotConfiguredAnsweredVia", { peerLabel: peerLabel })
              : I18N.t("ai.defaultAiAutomaticNoLocalAiConfiguredAndNoDeviceConnected");
    // ㉚ 顶栏单行化：状态小字与标题同行、超长截断，悬停看全文
    $("ai-state").textContent = aiStateText;
    $("ai-state").title = aiStateText;
  } catch (_) { /* 忽略 */ }
}
// ---------- 默认AI 来源自绘下拉（v1.0.2 ③）：与查看器「格式化 ▾」
// 同款实现（按钮 + 应用内菜单，不用原生 select——展开列表由 Windows
// 系统绘制、样式管不到，用户实报丑）。选项与旧 select 一致：自动 /
// 本机AI / 对方设备AI；当前项菜单里打 ✓。
function aiSourceLabel(key) {
  return { auto: I18N.t("common.automatic"), local: I18N.t("ai.localAi"), peer: I18N.t("ai.peerDeviceAi") }[key] || I18N.t("common.automatic");
}
function paintAiSource(src) {
  const btn = $("ai-source-btn");
  if (btn) btn.textContent = `${aiSourceLabel(src)} ▾`;
}
function closeAiSourceMenu() { $("ai-source-menu").classList.add("hidden"); }
function openAiSourceMenu() {
  const menu = $("ai-source-menu");
  menu.innerHTML = "";
  for (const [v, label] of Object.entries({ auto: aiSourceLabel("auto"), local: aiSourceLabel("local"), peer: aiSourceLabel("peer") })) {
    const b = document.createElement("button");
    b.textContent = (state.aiSource === v ? "✓ " : "") + label;
    b.addEventListener("click", async () => {
      closeAiSourceMenu();
      $("ai-source-btn").focus(); // 选完焦点还给按钮（第三方评审）
      await invoke("set_ai_source", { source: v }).catch(() => {});
      updateAiState();
    });
    menu.appendChild(b);
  }
  // 键盘导航（第三方评审：原生 select 有的方向键/Esc，自绘菜单不能丢）：
  // Esc 关闭并回按钮，上下键在选项间移动。onkeydown 直接赋值，避免
  // 每次打开重复挂监听。
  menu.onkeydown = (e) => {
    const items = [...menu.querySelectorAll("button")];
    const i = items.indexOf(document.activeElement);
    if (e.key === "Escape") {
      e.preventDefault();
      closeAiSourceMenu();
      $("ai-source-btn").focus();
    } else if (e.key === "ArrowDown") {
      e.preventDefault();
      (items[i + 1] || items[0]).focus();
    } else if (e.key === "ArrowUp") {
      e.preventDefault();
      (items[i - 1] || items[items.length - 1]).focus();
    }
  };
  menu.classList.remove("hidden");
  // 打开时焦点落在当前项，键盘用户不用先 Tab 进来。
  const cur = [...menu.querySelectorAll("button")].find((b) => b.textContent.startsWith("✓ "));
  (cur || menu.querySelector("button")).focus();
}
$("ai-source-btn").addEventListener("click", (e) => {
  e.stopPropagation();
  if ($("ai-source-menu").classList.contains("hidden")) openAiSourceMenu();
  else closeAiSourceMenu();
});

// ---------- 聊天框 @AI ----------
// 输入 @ 弹出 AI 选项（本机AI / 对方设备AI / 默认AI），选定后这条消息不发给对方，
// 而是作为问题发给所选 AI，回答以「AI 回答」气泡落在当前聊天里（仅本机保存）。
let pendingAiRoute = null;
let chatAiBusy = false;
let aiPickBusy = false;

function aiRouteName(key) {
  if (key === "local") return I18N.t("ai.localAi");
  if (key === "peer") return I18N.t("ai.routeNameAi", { name: state.peerName || I18N.t("conn.peerDevice") });
  return I18N.t("ai.defaultAi");
}

// #3 等待行落位（双容器共用）：问题已在列表里（重新生成）时直接插到
// 最后一条「我」的消息之后；问题还没落库渲染（新提问）时先挂末尾，
// 登记后由 appendMessage 在问题行到达时锚定到其正下方。等待行打
// data-waiting 标记：日期分隔/分组计算必须跳过它（它没有时间戳）。
function placeAiWaitingRow(container, row, opts = {}) {
  row.dataset.waiting = "1";
  const rows = [...container.querySelectorAll(".msg-row")].filter((r) => !r.dataset.waiting);
  if (opts.beforeMid) {
    // 重新生成：等待行就插在旧回答之前（即问题之后），锚点绑问题 id
    const arow = rows.find((r) => r.dataset.mid === opts.beforeMid);
    if (arow) {
      arow.before(row);
      const prevMe = [...rows.slice(0, rows.indexOf(arow))].reverse()
        .find((r) => r.dataset.sender === "me");
      row.dataset.anchorId = prevMe ? (prevMe.dataset.mid || "") : "";
      state.aiWaitRows[container.id] = row;
      return row;
    }
  }
  if (opts.bindNext) {
    // 新提问（聊天 @AI）：问题还没落库，先挂末尾、不绑旧消息；
    // appendMessage 会把锚点绑到随后到达的提问本身
    container.appendChild(row);
    row.dataset.anchorId = "";
    state.aiWaitRows[container.id] = row;
    return row;
  }
  const lastMe = [...rows].reverse().find((r) => r.dataset.sender === "me");
  if (lastMe) {
    lastMe.after(row);
    // AI 页重新生成/等待：锚点当场绑这条问题（按 id）。AI 页生成期间
    // 发送被 aiGenerating 锁住，不会有别的「我」的消息来抢锚。
    row.dataset.anchorId = lastMe.dataset.mid || "";
  } else {
    container.appendChild(row);
    row.dataset.anchorId = "";
  }
  state.aiWaitRows[container.id] = row;
  return row;
}

// 在聊天列表挂一行 AI 等待气泡，返回该行元素（用完 remove）。
// 聊天 @AI 与聊天重新生成共用（④）。
function appendChatAiWaiting(peer, opts = {}) {
  const row = document.createElement("div");
  row.className = "msg-row";
  row.dataset.sender = "ai";
  row.innerHTML = `<div class="msg"><div class="bubble ai-waiting"><span class="wait-dots"><i></i><i></i><i></i></span>${aiWaitingText(peer)}</div></div>`;
  const c = $("messages");
  placeAiWaitingRow(c, row, opts);
  if (state.follow.chat) c.scrollTop = c.scrollHeight;
  return row;
}

// 聊天 @AI 回答的重新生成（⑭）：按回答消息 ID 让后端找回原问题重答；
// 等待行先挂上，新答落库后经 message 事件替换旧气泡（后端先生成后删旧，
// 这里成功后直接整页重载当前会话最稳妥）。
async function chatRegenerateAi(m) {
  if (chatAiBusy) { showToast(I18N.t("ai.aiIsStillAnsweringThePreviousQuestionPleaseWait")); return; }
  chatAiBusy = true;
  const waitRow = appendChatAiWaiting(aiRouteIsPeer(), { beforeMid: m.id });
  try {
    await invoke("chat_regenerate_ai", { messageId: m.id, thinking: currentThinking() });
    if (state.peerConvId) await loadChatMessages();
  } catch (e) {
    showToast(I18N.t("ai.failedToRegenerate") + e);
  } finally {
    waitRow.remove();
    delete state.aiWaitRows["messages"];
    chatAiBusy = false;
  }
}

async function openAiPick() {
  if (aiPickBusy) return;
  aiPickBusy = true;
  try {
    await updateAiState();
    const box = $("ai-pick");
    const peerLabel = state.peerName || I18N.t("conn.peerDevice");
    const items = [
      { key: "local", title: I18N.t("ai.localAi"), sub: state.aiLocalReady ? (state.aiLocalModel || I18N.t("settings.localSetup")) : I18N.t("settings.notConfigured") },
      { key: "peer", title: I18N.t("ai.routePeerLabelAi", { peerLabel: peerLabel }), sub: state.connected ? I18N.t("conn.connectedDevice") : I18N.t("conn.notConnected") },
      { key: "default", title: I18N.t("ai.defaultAi"), sub: I18N.t("ai.useTheDefaultAiSettingFromTheAiPage") },
    ];
    box.innerHTML = "";
    for (const it of items) {
      const row = document.createElement("div");
      row.className = "ai-pick-item";
      row.innerHTML = `<span class="ai-pick-title">@${esc(it.title)}</span><span class="muted small">${esc(it.sub)}</span>`;
      row.addEventListener("click", () => chooseAiRoute(it.key));
      box.appendChild(row);
    }
    box.classList.remove("hidden");
  } finally { aiPickBusy = false; }
}
function closeAiPick() { $("ai-pick").classList.add("hidden"); }
function chooseAiRoute(key) {
  const el = $("input");
  el.value = el.value.replace(/@$/, "");
  pendingAiRoute = key;
  closeAiPick();
  const bar = $("ai-route-bar");
  bar.innerHTML = `<span>${I18N.t("ai.ask", { v: esc(aiRouteName(key)) })}（${I18N.t("conn.thisMessageIsNotSentToThePeer")}</span><button class="btn small-btn">${I18N.t("common.cancel")}</button>`;
  bar.querySelector("button").addEventListener("click", () => {
    pendingAiRoute = null;
    bar.classList.add("hidden");
    el.focus();
  });
  bar.classList.remove("hidden");
  el.focus();
}
$("input").addEventListener("input", () => {
  const v = $("input").value;
  if (/(^|\s)@$/.test(v)) openAiPick(); else closeAiPick();
});
$("input").addEventListener("keydown", (e) => {
  if ($("ai-pick").classList.contains("hidden")) return;
  if (e.key === "Enter") {
    e.preventDefault();
    e.stopPropagation();
    const first = $("ai-pick").querySelector(".ai-pick-item");
    if (first) first.click();
  }
  if (e.key === "Escape") closeAiPick();
}, true);

/** 聊天页「问AI」：把这条消息作为上下文发给默认 AI，跳到 AI 页看回答并可继续追问。 */
// ㉒ 问AI：点完不直接发——切到 AI 页把消息挂为引用上下文条，
// 用户在输入框补自己的问题后发送才真正发出；不输文字直接发送 =
// 按引用原文问（旧行为兜底）。× 可取消引用，取消后发送不带上下文。
/** 把消息挂为 AI 输入框上方的引用上下文条（问AI 与 AI 区右键「引用」共用）。 */
function showAiQuoteBar(m) {
  // 与 askAiAbout 同口径（评审补强）：生成中不挂引用条，免得两个
  // 入口保护不一致、生成结束后误以为引用已随上一问发出
  if (state.aiGenerating) { showToast(I18N.t("ai.aiIsStillGeneratingPleaseWait")); return; }
  state.pendingAskRef = { convId: m.conversation_id, msgId: m.id };
  const who = m.sender === "me" ? I18N.t("common.me") : m.sender === "ai" ? "AI" : I18N.t("conn.peer");
  $("ai-quote-text").textContent = I18N.t("chat.quotingSMessage", { who: who, v: msgSummary(m, 80) });
  $("ai-quote-bar").classList.remove("hidden");
  $("ai-input").focus();
}
function askAiAbout(m) {
  if (state.aiGenerating) { showToast(I18N.t("ai.aiIsStillGeneratingPleaseWait")); return; }
  aiReadyOrRemind().then((ok) => {
    if (!ok) return;
    switchView("ai");
    // 问AI 落点维持裁定：固定进 ai-default「AI 助手」（㉒+㉕ 口径），
    // 当前打开的若是别的 AI 会话，先切回默认会话再挂引用条
    if (state.aiConvId !== "ai-default") {
      state.aiConvId = "ai-default";
      loadAiConversations();
      loadAiMessages();
    }
    showAiQuoteBar(m);
  });
}
function clearAskRef() {
  state.pendingAskRef = null;
  $("ai-quote-bar").classList.add("hidden");
}
$("ai-quote-x").addEventListener("click", clearAskRef);
$("btn-ai-send").addEventListener("click", sendAi);
// ⑦ AI 页输入框与聊天框对齐：发送/换行键走同一套可设置组合键
// （handleComposerKey，默认 Enter 发送、Shift+Enter 换行）、高度
// 自适应（wireAutoGrow 已接，上限同为 COMPOSER_MAX_H）。补输入法
// 守卫：中文输入法组字中的回车是确认候选词，绝不能当发送——聊天
// 框同病，一并对齐。
$("ai-input").addEventListener("keydown", (e) => {
  if (e.isComposing || e.keyCode === 229) return;
  handleComposerKey(e, $("ai-input"), sendAi);
});
// ① AI 输入框 Ctrl+V 粘贴文件（v1.0.2）：接聊天框同条剪贴板读取链
// （clipboard_file_list 优先——资源管理器里复制的文件只有这条路能拿到）。
// 文件按 AI 文本附件规则校验入队（stageAiFilePaths：文本类、单件与合计
// 512KB、最多 5 个，超限/类型不符逐个 toast）；粘贴图片不走
// clipboard_take_image 回落（那是聊天图片附件的路），明确提示 AI 附件
// 只收文本文件。普通文字默认粘贴进框，不拦截。另：Linux 的 WebKitGTK
// 不向页面暴露图片项，图片粘贴会落进「无文件对象」分支，彼处再以
// clipboard_has_image 补判（只查存在性，不落盘），否则图片会被静默忽略。
$("ai-input").addEventListener("paste", async (e) => {
  const cd = e.clipboardData;
  if (!cd) return;
  const text = cd.getData("text/plain") || "";
  const fileItems = Array.from(cd.items || []).filter((i) => i.kind === "file");
  // 普通文字默认粘贴；但文字与文件同时在剪贴板时，文件不静默丢——
  // 明确提示（第三方评审：旧版直接 return，文件无声消失）。
  if (text.trim()) {
    if (fileItems.length) showToast(I18N.t("ai.textPastedTheFileWasNotAddedAsAnAiAttachmentUseTheAttachment"));
    return;
  }
  if (!fileItems.length && !(cd.files && cd.files.length)) {
    // 既无文字也无文件对象：WebKitGTK 可能什么都不暴露，仍向后端问
    // 一次文件列表；文件路线落空时再问一次剪贴板有无图片——Linux 下
    // 图片项根本不进 DataTransfer，不补这一问，粘贴图片会被静默忽略，
    // 违背「明确提示 AI 附件只收文本」；空剪贴板则静默返回，不提示。
    e.preventDefault();
    let paths = null;
    try { paths = await invoke("clipboard_file_list"); } catch (_) { paths = null; }
    if (paths && paths.length) { await stageAiFilePaths(paths); return; }
    try {
      if (await invoke("clipboard_has_image")) {
        showToast(I18N.t("ai.aiAttachmentsOnlyAcceptTextFilesImagesCannotBeUsedAsAi"));
      }
    } catch (_) { /* 探测失败按空剪贴板处理，不打扰 */ }
    return;
  }
  e.preventDefault();
  let paths = null;
  try { paths = await invoke("clipboard_file_list"); } catch (_) { paths = null; }
  if (paths && paths.length) { await stageAiFilePaths(paths); return; }
  const img = fileItems.find((i) => i.type.startsWith("image/"));
  if (img) {
    showToast(I18N.t("ai.aiAttachmentsOnlyAcceptTextFilesImagesCannotBeUsedAsAi"));
    return;
  }
  if (fileItems.length || (cd.files && cd.files.length)) {
    showToast(paths === null ? I18N.t("file.pastingFilesIsNotSupportedOnThisSystemYetUseTheAttachmentButton") : I18N.t("file.couldNotReadThePastedFileItWasIgnored"));
  }
});

// ---------- ⑦ 窗口重获焦点时把焦点还给输入框（v1.0.2） ----------
// 病根：最小化时 WebView2 把键盘焦点从输入框摘掉、落到页面空白处；
// 恢复时后端只做了窗口级 show+set_focus，前端没有任何还焦点逻辑。
// 口径：只记主输入框（聊天 #input / AI #ai-input）；失焦前最后停在
// 别处控件（改名框、设置字段等）时不抢——那些是瞬态控件，焦点还回去
// 可能撞上它们自己的关闭/校验流程。有对话框/菜单/查看器打开时不抢；
// 焦点已经在某个输入处时不抢。没记录或记录的输入框不在当前页时，按
// 当前页回落到主输入框（聊天页→#input、AI 页→#ai-input）。
let lastComposerId = null; // 最后聚焦的主输入框 id（"input" | "ai-input"）
let lastComposerAt = 0;
let lastOtherInputAt = 0; // 最后一次聚焦别处控件的时间戳（判定先后用）
// v1.4.6 / v1.4.8：视觉焦点锁定——窗口失焦/最小化前即刻挂 .focus-hold 保持蓝色
// 边框与柔影不熄灭（避免 DWM 快照存成灰框、恢复时灰→蓝闪烁），隐藏态暗中 blur()
// 破除 WebView2 假焦点（恢复时不产生可见光标闪断），直至 focus_main_webview 返回并
// 确认焦点落定后再无缝交棒给原生 :focus-within；点外部、切焦点或超时兜底自动摘除。
let _focusHoldCard = null;
let _focusHoldTimer = 0;
let _blurGraceTimer = 0;
function clearBlurGraceTimer() {
  if (_blurGraceTimer) {
    clearTimeout(_blurGraceTimer);
    _blurGraceTimer = 0;
  }
}
function holdComposerFocusRing(el) {
  const card = el && typeof el.closest === "function" ? el.closest(".composer-card") : null;
  if (!card) return;
  clearBlurGraceTimer();
  if (_focusHoldTimer) {
    clearTimeout(_focusHoldTimer);
    _focusHoldTimer = 0;
  }
  if (_focusHoldCard && _focusHoldCard !== card) _focusHoldCard.classList.remove("focus-hold");
  _focusHoldCard = card;
  card.classList.add("focus-hold");
}
function releaseComposerFocusRing() {
  clearBlurGraceTimer();
  if (_focusHoldTimer) {
    clearTimeout(_focusHoldTimer);
    _focusHoldTimer = 0;
  }
  if (_focusHoldCard) {
    _focusHoldCard.classList.remove("focus-hold");
    _focusHoldCard = null;
  }
}
document.addEventListener("pointerdown", (e) => {
  const t = e && e.target;
  if (t && typeof t.closest === "function" && t.closest("#tb-min, #tb-close")) return;
  if (_focusHoldCard && (!_focusHoldCard.contains || !_focusHoldCard.contains(t))) {
    releaseComposerFocusRing();
  }
}, { capture: true, passive: true });
document.addEventListener("focusin", (e) => {
  const t = e.target;
  if (_focusHoldCard && (!_focusHoldCard.contains || !_focusHoldCard.contains(t))) {
    releaseComposerFocusRing();
  }
  if (!t || (t.tagName !== "INPUT" && t.tagName !== "TEXTAREA")) return;
  if (t.id === "input" || t.id === "ai-input") {
    lastComposerId = t.id;
    lastComposerAt = Date.now();
  } else {
    lastOtherInputAt = Date.now();
  }
});
// v1.0.3 验后 #1：还焦点改双路共用实现。页面 window focus 事件在
// 「被动最小化→恢复」时可靠，但手动点标题栏最小化按钮/任务栏图标
// 最小化后恢复，WebView2 的 activeElement 常残留旧值（仍报输入框），
// 旧实现被「已在输入处」守卫误判跳过、键盘焦点其实已丢。故后端在
// 窗口从最小化恢复并获得焦点时另发 window-restored 事件，前端收到后
// 走 force 路径：目标与残留焦点是同一元素时先 blur 再 focus，逼
// WebView2 做一次真实重聚焦。守卫口径与旧实现一致（对话框/菜单/
// 查看器打开不抢、失焦前停在别处控件不抢、焦点真在别处输入控件不抢）。
let lastFocusDoneAt = 0; // 上次真正执行还焦点的时刻（双路同轮去重）
// 页面曾被隐藏过（关到托盘 hide / 最小化都会让 document.hidden 转真）：
// 页面路径据此也走强制重抢，兜后端 window-restored 信号漏发的场合。
let pageWasHidden = false;
if (typeof window !== "undefined" && !window.__VIEWER_REQ__) {
  window.addEventListener("blur", () => {
    // v1.4.8：Windows 点击任务栏最小化前会先发 window.blur 再最小化，Chromium 的
    // :focus-within 在失焦当帧就会失效，导致 DWM 把灰框存成最小化快照、再打开时灰→蓝闪烁。
    // 失焦当帧先挂 .focus-hold 并在 160ms 宽限期内观望：若紧接着进入隐藏（最小化/托盘），
    // visibilitychange 会取消宽限并全程锁到恢复完成；若只是切去旁窗未最小化，160ms 后自动摘除。
    if (document.hidden) return;
    const ae = document.activeElement;
    if (ae && (ae.id === "input" || ae.id === "ai-input")) {
      holdComposerFocusRing(ae);
      _blurGraceTimer = setTimeout(() => {
        _blurGraceTimer = 0;
        if (!document.hidden && (typeof document.hasFocus !== "function" || !document.hasFocus())) {
          releaseComposerFocusRing();
        }
      }, 160);
    }
  });
}
document.addEventListener("visibilitychange", () => {
  if (document.hidden) {
    pageWasHidden = true;
    clearBlurGraceTimer();
    const ae = document.activeElement;
    if (ae && (ae.id === "input" || ae.id === "ai-input")) {
      lastComposerId = ae.id;
      lastComposerAt = Date.now();
      holdComposerFocusRing(ae);
      // v1.4.8：趁窗口完全不可见时暗中 blur() 破除 WebView2 残留假焦点（textarea 会保留光标与选区位置），
      // 恢复时直接执行单次 el.focus({ preventScroll: true })，不再在肉眼可见时灭光标 50ms 再亮。
      ae.blur();
    } else if (lastComposerId && lastComposerAt >= lastOtherInputAt && (!ae || ae === document.body || ae.id === "tb-min" || ae.id === "tb-close")) {
      const comp = $(lastComposerId);
      if (comp && comp.offsetParent !== null) holdComposerFocusRing(comp);
    }
  } else if (_focusHoldCard) {
    clearBlurGraceTimer();
    if (_focusHoldTimer) clearTimeout(_focusHoldTimer);
    _focusHoldTimer = setTimeout(releaseComposerFocusRing, 700);
  }
});
// QA 337：关到托盘 hide / 最小化时鼠标正悬在标题栏按钮上，窗口隐藏后页面
// 收不到鼠标离开事件，恢复时渲染器仍以为鼠标在按钮上、:hover 卡住，关闭
// 按钮红底残留到鼠标移进窗口才清。页面隐藏时在 <html> 上挂 no-hover 压住
// 所有 .tb-btn 的 :hover 底色（关闭红与图钉/最小化/最大化灰一并压住）；
// 摘的时机必须是下次窗口内 pointermove，不能是 visibilitychange 回可见——
// 那时 :hover 仍匹配，红会立刻回来。
document.addEventListener("visibilitychange", () => {
  if (document.hidden) setTitlebarNoHover(true);
});
document.addEventListener("pointermove", () => {
  // QA 367 / v1.4.4：仅在 _tbNoHoverActive 为真且页面可见时摘 #titlebar.no-hover——
  // 常态 120Hz 指针移动靠布尔标记 O(1) 短路，零 DOM 访问、零根 <html> 全树样式重算。
  if (_tbNoHoverActive && !document.hidden) setTitlebarNoHover(false);
});
const FOCUS_BLOCKER_SEL = "#modal:not(.hidden), #clear-modal:not(.hidden), #update-modal:not(.hidden), #viewer:not(.hidden), #file-menu:not(.hidden), #viewer-fmt-menu:not(.hidden), #ai-source-menu:not(.hidden), #clip-mode-menu:not(.hidden), #clip-count-menu:not(.hidden), #clip-auto-max-menu:not(.hidden), #clip-manual-max-menu:not(.hidden), #slice-mode-menu:not(.hidden)";
let _deferredRestoreFocusTimer = 0;
function restoreComposerFocus(source, force) {
  if (_deferredRestoreFocusTimer) {
    clearTimeout(_deferredRestoreFocusTimer);
    _deferredRestoreFocusTimer = 0;
  }
  const note = (msg) => {
    // 还焦点流水归开发者模式（用户口径：普通日志只留重要的）；
    // 真失败由 verifyComposerFocus 的「仍未恢复」essential 行定案。
    if (source === "backend") invoke("log_frontend_verbose", { msg }).catch(() => {});
  };
  if (isWindowMinimizedOrHidden()) return;
  if (document.querySelector(FOCUS_BLOCKER_SEL)) {
    releaseComposerFocusRing();
    note("窗口恢复还焦点：有对话框/菜单/查看器打开，跳过");
    return;
  }
  if (lastOtherInputAt > lastComposerAt) { // 失焦前最后停在别处控件
    releaseComposerFocusRing();
    note("窗口恢复还焦点：失焦前停在别处控件，跳过");
    return;
  }
  let el = lastComposerId ? $(lastComposerId) : null;
  if (!el || el.offsetParent === null) {
    el = state.view === "ai" ? $("ai-input") : state.view === "chat" ? $("input") : null;
  }
  if (!el || el.offsetParent === null) {
    releaseComposerFocusRing();
    note("窗口恢复还焦点：当前页无主输入框，跳过");
    return;
  }
  const active = document.activeElement;
  const activeDesc = active ? active.tagName + (active.id ? "#" + active.id : "") : "无";
  if (active && (active.tagName === "INPUT" || active.tagName === "TEXTAREA") && active !== el) {
    releaseComposerFocusRing();
    note(`窗口恢复还焦点：焦点在别处输入控件（${activeDesc}），跳过`);
    return;
  }
  if (active === el && !force && !pageWasHidden) {
    releaseComposerFocusRing();
    return; // 页面路径旧口径：已在输入框就不动
  }
  const now = Date.now();
  if (now - lastFocusDoneAt < 300) return; // 页面事件与后端事件同轮先后到，只执行一次
  lastFocusDoneAt = now;
  pageWasHidden = false;
  // v1.0.4 复测 #3 / v1.4.6 / v1.4.7 / v1.4.8：常规最小化已在 visibilitychange 隐藏态
  // 暗中 blur()，此处保留兜底 blur() 兼容绕过隐藏态的路径；统一等 50ms 待后端首拍
  // SetFocus+MoveFocus 落定后再单次 el.focus({ preventScroll: true })，并等异步
  // focus_main_webview 返回且下一帧确认焦点落定后再无缝摘掉 .focus-hold。
  holdComposerFocusRing(el);
  if (active === el) el.blur(); // 残留焦点先摘（隐藏态未摘时的兜底）
  invoke("log_frontend_verbose", { msg: `窗口恢复还焦点（${source}）：恢复前 activeElement=${activeDesc}，已还给 #${el.id}` }).catch(() => {});
  setTimeout(() => {
    // 这 50ms 里对话框打开了、或窗口又被藏起来了：这次没真正执行
    // 聚焦，收手并把「曾隐藏」标记还回去，下次恢复时页面路径仍走
    // 强制重抢（评审整改）
    if (document.hidden || document.querySelector(FOCUS_BLOCKER_SEL)) {
      if (!document.hidden) releaseComposerFocusRing();
      pageWasHidden = true;
      return;
    }
    el.focus({ preventScroll: true });
    const releaseIfSettled = () => {
      if (!_focusHoldCard || document.hidden) return;
      if (document.activeElement === el && (typeof document.hasFocus !== "function" || document.hasFocus())) {
        releaseComposerFocusRing();
      } else {
        if (_focusHoldTimer) clearTimeout(_focusHoldTimer);
        _focusHoldTimer = setTimeout(releaseComposerFocusRing, 240);
      }
    };
    invoke("focus_main_webview").catch(() => {}).finally(() => {
      if (typeof requestAnimationFrame === "function") {
        requestAnimationFrame(releaseIfSettled);
      } else {
        releaseIfSettled();
      }
    });
    verifyComposerFocus(el);
  }, 50);
}
// v1.0.4 验后 #5：还焦点后的延时复核。旧版在 el.focus() 后同步写下
// 「已还焦点」就收工，可 WebView2 在窗口恢复后会异步把键盘焦点重置
// 回 BODY/发送按钮——日志全绿、人却打不了字（双机日志定案）。改成
// 120ms/400ms 两档复核：焦点被抢到非输入元素就再聚焦一次；被用户
// 点到别处输入控件则尊重用户、不抢；对话框打开则收手。400ms 档落
// 一条「最终状态」日志：成功归开发者模式，「仍未恢复」留 essential
// 定案（用户口径：普通日志只留重要的）。
let focusVerifySeq = 0;
function verifyComposerFocus(el) {
  const seq = ++focusVerifySeq;
  const check = (final) => {
    if (seq !== focusVerifySeq) return; // 已有更新一轮还焦点接管
    if (document.querySelector(FOCUS_BLOCKER_SEL)) return; // 对话框接管，收手
    const ae = document.activeElement;
    const desc = (n) => (n ? n.tagName + (n.id ? "#" + n.id : "") : "无");
    if (ae === el) {
      if (final) invoke("log_frontend_verbose", { msg: `窗口恢复还焦点：最终确认焦点在 #${el.id}（已恢复）` }).catch(() => {});
      return;
    }
    if (ae && (ae.tagName === "INPUT" || ae.tagName === "TEXTAREA")) {
      if (final) invoke("log_frontend_verbose", { msg: `窗口恢复还焦点：最终焦点在别处输入控件 ${desc(ae)}（用户已自行切换，不再抢）` }).catch(() => {});
      return;
    }
    // 焦点落在 BODY/按钮等非输入元素：被异步重置抢走了，再聚焦一次并同步原生 WebView 焦点
    el.focus({ preventScroll: true });
    invoke("focus_main_webview").catch(() => {});
    if (final) {
      const ae2 = document.activeElement;
      // 成功归开发者模式；「仍未恢复」是故障定案行，留 essential
      if (ae2 === el) {
        invoke("log_frontend_verbose", { msg: `窗口恢复还焦点：最终确认焦点在 ${desc(ae2)}（已恢复）` }).catch(() => {});
      } else {
        invoke("log_frontend", { msg: `窗口恢复还焦点：最终确认焦点在 ${desc(ae2)}（仍未恢复）` }).catch(() => {});
      }
    }
  };
  setTimeout(() => check(false), 120);
  setTimeout(() => check(true), 400);
}
if (!window.__VIEWER_REQ__) {
  window.addEventListener("focus", () => {
    clearBlurGraceTimer();
    // v1.4.4 / v1.4.5：从最小化/托盘隐藏态恢复时（pageWasHidden），t=0 正在起播 ~200ms
    // Windows DWM 任务栏缩放动画；后端会在 220ms 先完成 wv.set_focus() 并派发
    // window-restored（届时会清除此兜底定时器）。此处延后到 280ms 严格错峰兜底，
    // 彻底消除 JS 与后端 220ms 同点竞态导致 wv.set_focus() 冲掉 DOM 焦点的问题。
    if (pageWasHidden) {
      if (_deferredRestoreFocusTimer) clearTimeout(_deferredRestoreFocusTimer);
      _deferredRestoreFocusTimer = setTimeout(() => {
        _deferredRestoreFocusTimer = 0;
        restoreComposerFocus("page", false);
      }, 280);
      return;
    }
    restoreComposerFocus("page", false);
  });
  listen("window-restored", () => restoreComposerFocus("backend", true)).catch(() => {});
}
$("btn-ai-stop").addEventListener("click", () => invoke("ai_stop"));
// ⑥ AI 页「回到最新」：上滑后出现，点按回底并恢复跟随
$("ai-messages").addEventListener("scroll", syncAiBottomBtn);
$("btn-ai-bottom").addEventListener("click", () => {
  state.follow.ai = true;
  const c = $("ai-messages");
  c.scrollTop = c.scrollHeight;
  syncAiBottomBtn();
});
// ⑤ 思考开关持久化：重开应用保持上次选择
(() => {
  const el = $("ai-thinking");
  if (!el) return;
  el.checked = localStorage.getItem("ai_thinking") === "1";
  el.addEventListener("change", () => localStorage.setItem("ai_thinking", el.checked ? "1" : "0"));
})();

// ---------- 通用确认框与轻提示 ----------
// QA 336：opts.instantBackdrop——由另一遮罩交接过来时（清空框→确认框）
// 遮罩瞬显不淡入；否则旧遮罩的压暗即时消失、新遮罩从透明淡入，压暗
// 0.35→0→0.35 跌一下、后面界面闪一次。盒体 pop-in 不受影响，收尾
// 时摘掉 no-fade，下次独立打开仍正常淡入。
function showConfirm(text, okLabel = I18N.t("common.ok"), opts = {}) {
  return new Promise((resolve) => {
    $("modal-text").textContent = text;
    $("modal-ok").textContent = okLabel;
    if (opts.instantBackdrop) $("modal").classList.add("no-fade");
    $("modal").classList.remove("hidden");
    const done = (v) => {
      $("modal").classList.add("hidden");
      $("modal").classList.remove("no-fade");
      $("modal-ok").onclick = null;
      $("modal-cancel").onclick = null;
      resolve(v);
    };
    $("modal-ok").onclick = () => done(true);
    $("modal-cancel").onclick = () => done(false);
  });
}
/* v2.6.6 toast 收编 + #21 锚定：全应用操作提示只有这一套实现——
 * 统一样式（style.css #toast）、统一进出动画、统一停留时长（普通
 * 2600ms；带动作按钮的 4500ms，留足点击时间，同为本实现的标准档）。
 * 位置口径：锚定当前可见输入框（#composer / #ai-composer）的**当前
 * 上沿** + 12px 间距——输入框自适应长高（上限 168px）时由 autoGrow
 * 钩子实时跟随上移，绝不按固定值写死压框；无输入框的页面（连接/
 * 设置/彩签/收藏等）回落距窗口底 28px。 */
let toastTimer = null;
const TOAST_GAP = 12, TOAST_FALLBACK_BOTTOM = 28;
function positionToast() {
  const t = $("toast");
  if (!t) return;
  let bottom = TOAST_FALLBACK_BOTTOM;
  const viewer = $("viewer");
  if (viewer && !viewer.classList.contains("hidden")) {
    const st = $("viewer-status");
    if (st && st.offsetParent !== null) {
      const sr = st.getBoundingClientRect();
      if (sr.height > 0) bottom = Math.round(window.innerHeight - sr.top + TOAST_GAP);
    }
    t.style.bottom = bottom + "px";
    return;
  }
  for (const id of ["composer", "ai-composer"]) {
    const c = $(id);
    if (c && c.offsetParent !== null) {
      const r = c.getBoundingClientRect();
      if (r.height > 0) { bottom = Math.round(window.innerHeight - r.top + TOAST_GAP); break; }
    }
  }
  t.style.bottom = bottom + "px";
}
function toastVisible() { return !$("toast").classList.contains("toast-off"); }
function presentToast(dwellMs, fill) {
  const t = $("toast");
  t.innerHTML = "";
  fill(t);
  positionToast();
  t.classList.remove("toast-off");
  clearTimeout(toastTimer);
  toastTimer = setTimeout(() => t.classList.add("toast-off"), dwellMs);
}
function showToast(text) {
  presentToast(2600, (t) => { t.textContent = text; });
}
/** 带一个动作按钮的 toast（如未配置 AI 时的「去配置」直达设置页）。 */
function showToastAction(text, label, fn) {
  presentToast(4500, (t) => {
    const span = document.createElement("span");
    span.textContent = text;
    const b = document.createElement("button");
    b.className = "toast-action";
    b.textContent = label;
    b.addEventListener("click", () => { t.classList.add("toast-off"); fn(); });
    t.appendChild(span);
    t.appendChild(b);
  });
}
window.addEventListener("resize", () => { if (!isWindowMinimizedOrHidden() && toastVisible()) positionToast(); });

/** AI 未配置拦截（v2.5.1）：点任一 AI 入口先判定，不许静默、不许发出去再失败。
 * - 默认来源 = 对方设备：走对方配置，本机未配置不拦；
 * - 自动模式且已连接：可经对方转发，不拦（对方未开代理等由后端错误提示）；
 * - 其余未配置情形：立刻提醒「还没有配置 AI」并给「去配置」直达设置页。 */
async function aiReadyOrRemind() {
  try {
    const src = await invoke("get_ai_source");
    if (src === "peer") return true;
    const cfg = await invoke("get_ai_config");
    if (cfg && cfg.configured) return true;
    if (src === "auto" && state.connected) return true;
    showToastAction(I18N.t("ai.aiIsNotConfiguredYet"), I18N.t("settings.configure"), () => switchView("settings"));
    return false;
  } catch (_) { return true; /* 判定本身失败不误拦，交给后端报错 */ }
}

// ---------- 设置 ----------
// 设置页实时刷新（v1.0.7，用户实报「很多内容不实时刷新、要切页
// 再回来才更新」）：只刷易变的只读状态与统计——网关转发统计、
// 本地 API 状态/可用模型、剪贴板同步全量、存储统计。绝不碰 AI
// 配置等可编辑表单：用户正打字时被事件刷掉输入比不刷新更糟。
// 触发源：连接变化、对端剪贴板通告事件即时刷；在设置页停留期间
// 再加 5 秒轻巡（统计类数字随收发持续变化，没有专门事件）。
let settingsLiveInFlight = false;
async function refreshSettingsLive() {
  if (state.view !== "settings" || settingsLiveInFlight) return;
  settingsLiveInFlight = true;
  try {
    await loadGatewaySettings();
    await loadClipboardSync();
    loadStorageStats();
  } finally {
    settingsLiveInFlight = false;
  }
}
let settingsLiveTimer = null;
function syncSettingsLiveTimer() {
  if (state.view === "settings" && !settingsLiveTimer) {
    settingsLiveTimer = setInterval(() => { refreshSettingsLive(); }, 5000);
  } else if (state.view !== "settings" && settingsLiveTimer) {
    clearInterval(settingsLiveTimer);
    settingsLiveTimer = null;
  }
}

// QA 296：程序回填设置开关期间抑制其过渡动画（计数防并发回填互相摘牌）。
// 回填赋 checked 时若不抑制，开关会逐个当着用户面滑到位（开页闪烁）；
// 用户手动点击不走回填、动画照常。
let switchSyncDepth = 0;
function beginSwitchSync() {
  switchSyncDepth++;
  $("settings-view").classList.add("syncing");
}
function endSwitchSync() {
  // 等两帧再摘牌：确保最后一批赋值已按无过渡样式绘制完
  requestAnimationFrame(() => requestAnimationFrame(() => {
    if (--switchSyncDepth <= 0) {
      switchSyncDepth = 0;
      $("settings-view").classList.remove("syncing");
    }
  }));
}

async function loadSettings() {
  beginSwitchSync();
  try {
    // 身份信息每次进设置页都刷新：下载目录等字段可能已被改动，缓存会显示旧值
    try { state.identity = await invoke("get_identity"); } catch (_) { /* 保留缓存兜底 */ }
    const id = state.identity;
    $("set-name").textContent = id.name;
    $("set-code").textContent = id.code_display;
    $("set-dl").textContent = id.download_dir;
    const cfg = await invoke("get_ai_config");
    $("ai-base").value = cfg.base_url || "";
    $("ai-model").value = cfg.model || "";
    $("ai-key").placeholder = cfg.has_key ? I18N.t("settings.configuredLeaveBlankToKeep") : "sk-…";
    $("ai-temp").value = cfg.temperature ?? 0.7;
    $("ai-temp-val").textContent = Number($("ai-temp").value).toFixed(1);
    $("ai-max-tokens").value = cfg.max_tokens ?? "";
    $("ai-prompt").value = cfg.system_prompt || "";
    $("ai-stream").checked = cfg.stream !== false;
    await loadGatewaySettings();
    await loadClipboardSync();
    // QA 296：notify 也纳入 await——它是最迟到的一批，漏在同步窗口外就会
    // 单独再闪一下；其余批次本就都在窗口内
    await loadNotifySetting();
    // 存储统计不在开页主链上等：先画缓存值/占位，统计回来再回填（v2.5.1 修
    // 设置页开页卡顿——后端统计已挪阻塞线程，前端也不再串行 await 它）
    loadStorageStats();
    updateAiState();
    } finally {
      endSwitchSync();
  }
}
async function loadNotifySetting() {
  try { $("notify-toggle").checked = await invoke("get_sys_notify"); } catch (_) { /* 忽略 */ }
}
$("notify-toggle").addEventListener("change", async () => {
  try { await invoke("set_sys_notify", { on: $("notify-toggle").checked }); }
  catch (e) { showToast(I18N.t("settings.failedToSaveSettings") + e); }
});
async function loadGatewaySettings() {
  try {
    const g = await invoke("get_gateway_settings");
    $("proxy-allow-toggle").checked = !!g.proxy_allow;
    $("proxy-stats").textContent = I18N.t("common.timesAboutTokens", { proxy_count: g.proxy_count, proxy_tokens: g.proxy_tokens });
    $("local-api-toggle").checked = !!g.local_enabled;
    $("local-api-addr").textContent = g.local_addr;
    $("local-api-status").textContent = g.local_enabled
      ? (g.local_running ? I18N.t("common.running") : I18N.t("common.failedToStartThePortMayBeInUse"))
      : I18N.t("common.off");
    // ㉚ AI 页顶栏的本地 API 入口做成状态胶囊：一眼看出开/关
    const apiBtn = $("btn-local-api");
    apiBtn.textContent = g.local_enabled ? I18N.t("settings.localApiOn") : I18N.t("settings.localApiOff");
    apiBtn.classList.toggle("api-on", !!g.local_enabled);
    // ㉙ 可用模型一行：数据取网关现成的 gateway_model() 与连接状态，
    // 三态口径——本机真实模型名 / 经对方转发（占位名）/ 暂无可用模型
    const modelEl = $("local-api-model");
    if (!g.local_enabled) modelEl.textContent = I18N.t("common.shownAfterEnabling");
    else if (g.model && g.model !== "bluelink-proxy") modelEl.textContent = I18N.t("common.local", { model: g.model });
    else if (g.connected) modelEl.textContent = I18N.t("ai.bluelinkProxyViaThePeerSAi");
    else modelEl.textContent = I18N.t("ai.noModelAvailableLocalAiIsNotConfiguredAndNoDeviceIsConnected");
    $("local-api-key").placeholder = g.local_has_key ? I18N.t("settings.setLeaveBlankToKeep") : I18N.t("common.optional");
    $("btn-local-api-clear").classList.toggle("hidden", !g.local_has_key);
  } catch (_) { /* 忽略 */ }
}
function clipStatusText(v) {
  if (!v || !v.local) return I18N.t("settings.offSyncStartsOnlyWhenBothSidesEnableIt");
  if (!v.connected) return I18N.t("conn.onWaitingForAConnection");
  if (!v.peer) return I18N.t("conn.theOtherSideHasNotEnabledIt");
  return I18N.t("settings.synced");
}
function clipModeLabel(mode) {
  return { auto: I18N.t("common.automatic"), manual: I18N.t("common.manual") }[mode] || I18N.t("common.automatic");
}
function clipCountLabel(n) {
  return { 1: I18N.t("common.latest1"), 2: I18N.t("common.latest2"), 3: I18N.t("common.latest3"), 5: I18N.t("common.latest5") }[n] || I18N.t("common.latest1");
}
let clipView = { mode: "auto", count: 1, hotkey: "Ctrl+Alt+V", auto_max_kb: 64, manual_max_kb: 64 };
async function loadClipboardSync() {
  try {
    const v = await invoke("get_clipboard_sync");
    clipView = v;
    $("clip-sync-toggle").checked = !!v.local;
    $("clip-force-toggle").checked = !!v.force;
    $("clip-sync-status").textContent = clipStatusText(v);
    $("clip-mode-btn").textContent = `${clipModeLabel(v.mode)} ▾`;
    $("clip-count-btn").textContent = `${clipCountLabel(v.count)} ▾`;
    clipAutoMaxKb = v.auto_max_kb || 64;
    clipManualMaxKb = v.manual_max_kb || 64;
    renderClipAutoMax();
    renderClipManualMax();
    const manual = v.mode === "manual";
    $("clip-hotkey-row").classList.toggle("hidden", !manual);
    $("clip-mode-hint").textContent = manual
      ? I18N.t("settings.manualCopiedContentIsHeldHereAndOnlySentToTheOtherSideWhenYou")
      : I18N.t("common.automaticAsSoonAsYouCopyHereTheOtherSideCanPasteIt");
    // 快捷键未生效提示：手动方式且同步已开、但这个组合键没注册上
    $("clip-hotkey-warn").classList.toggle("hidden", !(manual && v.local && !v.hotkey_registered));
    const hk = $("clip-hotkey-input");
    if (document.activeElement !== hk) hk.value = v.hotkey || "Ctrl+Alt+V";
  } catch (_) { /* 忽略 */ }
}
let lastStorageStats = null; // 上次统计结果：进设置页先画它，不让用户对着旧占位干等
async function loadStorageStats() {
  if (lastStorageStats) paintStorageStats(lastStorageStats);
  else {
    $("store-chat").textContent = I18N.t("common.calculating");
    $("store-files").textContent = I18N.t("common.calculating");
    $("store-cache").textContent = I18N.t("common.calculating");
  }
  try {
    const s = await invoke("storage_stats");
    lastStorageStats = s;
    paintStorageStats(s);
  } catch (_) { /* 忽略 */ }
}
function paintStorageStats(s) {
  // 都是固定行内的 textContent 回填，不新增/删除节点，不引发布局跳动
  $("store-chat").textContent = I18N.t("common.messages", { v: fmtSize(s.chat_bytes), chat_count: s.chat_count });
  $("store-files").textContent = I18N.t("common.files", { v: fmtSize(s.files_bytes), files_count: s.files_count });
  $("store-cache").textContent = fmtSize(s.cache_bytes);
  $("store-dir").textContent = s.download_dir || "-";
  $("store-dir").title = s.download_dir || "";
  $("store-log").textContent = s.log_dir || "-";
  $("store-log").title = s.log_dir || "";
}
$("store-log-change").addEventListener("click", async () => {
  try {
    const path = await window.__TAURI__.dialog.open({ multiple: false, directory: true });
    if (!path) return;
    const eff = await invoke("set_log_dir", { path });
    showToast(I18N.t("settings.logFolderChangedTo") + eff);
    lastStorageStats = null;
    loadStorageStats();
  } catch (e) { showToast(I18N.t("settings.failedToChangeTheLogFolder") + e); }
});
$("store-log-reset").addEventListener("click", async () => {
  try {
    const eff = await invoke("set_log_dir", { path: null });
    showToast(I18N.t("settings.logFolderRestoredToDefault") + eff);
    lastStorageStats = null;
    loadStorageStats();
  } catch (e) { showToast(I18N.t("common.failedToRestoreTheDefault") + e); }
});
$("store-dir-change").addEventListener("click", async () => {
  try {
    const path = await window.__TAURI__.dialog.open({ multiple: false, directory: true });
    if (!path) return;
    const eff = await invoke("set_download_dir", { path });
    showToast(I18N.t("settings.saveFolderChangedTo") + eff);
    // ⑤ v1.0.2：改完立即同步两处显示与身份缓存——旧版只刷了存储区
    // 的 loadStorageStats()，本机信息卡的 #set-dl 要切页重进设置页
    // 跑 loadSettings() 才更新（用户实报）。
    if (state.identity) state.identity.download_dir = eff;
    $("set-dl").textContent = eff;
    $("store-dir").textContent = eff;
    $("store-dir").title = eff;
    loadStorageStats();
  } catch (e) { showToast(I18N.t("settings.failedToChangeTheSaveFolder") + humanizeWsaError(e)); }
});
$("store-dir-reset").addEventListener("click", async () => {
  try {
    const eff = await invoke("set_download_dir", { path: null });
    showToast(I18N.t("settings.saveFolderRestoredToDefault") + eff);
    // ⑤ v1.0.2：同上，恢复默认也要同步两处显示与身份缓存。
    if (state.identity) state.identity.download_dir = eff;
    $("set-dl").textContent = eff;
    $("store-dir").textContent = eff;
    $("store-dir").title = eff;
    loadStorageStats();
  } catch (e) { showToast(I18N.t("common.failedToRestoreTheDefault") + e); }
});
$("store-log-open").addEventListener("click", async () => {
  try { await invoke("open_log_dir"); }
  catch (e) { showToast(I18N.t("settings.failedToOpenTheLogFolder") + e); }
});
$("ai-temp").addEventListener("input", () => {
  $("ai-temp-val").textContent = Number($("ai-temp").value).toFixed(1);
});
$("btn-ai-save").addEventListener("click", async () => {
  const maxTok = parseInt($("ai-max-tokens").value, 10);
  await invoke("set_ai_config", {
    baseUrl: $("ai-base").value.trim(),
    apiKey: $("ai-key").value,
    model: $("ai-model").value.trim(),
    stream: $("ai-stream").checked,
    temperature: Number($("ai-temp").value),
    maxTokens: Number.isFinite(maxTok) && maxTok > 0 ? maxTok : null,
    systemPrompt: $("ai-prompt").value,
  });
  $("ai-key").value = "";
  $("ai-test-result").textContent = I18N.t("file.saved");
  updateAiState();
  loadGatewaySettings(); // ㉙ AI 配置保存后刷新可用模型一行
});
$("btn-ai-test").addEventListener("click", async () => {
  $("ai-test-result").textContent = I18N.t("common.testing");
  try {
    // ③ 用表单当前值直测（v2.6.1）：改了地址/模型/密钥不必先保存。
    // 密钥框留空 = 沿用已保存的密钥（表单从不回显明文），后端同口径。
    $("ai-test-result").textContent = await invoke("test_ai_connection", {
      baseUrl: $("ai-base").value.trim(),
      apiKey: $("ai-key").value.trim(),
      model: $("ai-model").value.trim(),
    });
  } catch (e) { $("ai-test-result").textContent = humanizeWsaError(e); }
});
$("proxy-allow-toggle").addEventListener("change", async (e) => {
  await invoke("set_proxy_allow", { on: e.target.checked });
  showToast(e.target.checked ? I18N.t("ai.connectedDevicesMayNowUseThisDeviceSAi") : I18N.t("ai.aiForwardingOff"));
  loadGatewaySettings();
});
$("clip-sync-toggle").addEventListener("change", async (e) => {
  await invoke("set_clipboard_sync", { on: e.target.checked });
  showToast(e.target.checked ? I18N.t("settings.clipboardSyncOnTakesEffectOnceTheOtherSideEnablesItToo") : I18N.t("settings.clipboardSyncOff"));
  loadClipboardSync();
});
$("clip-force-toggle").addEventListener("change", async (e) => {
  await invoke("set_clipboard_force_sync", { on: e.target.checked });
  showToast(e.target.checked ? I18N.t("settings.forceSyncWhileBusyIsOnRetriesFor5SecondsWhileBusy") : I18N.t("settings.forceSyncWhileBusyIsOff"));
  loadClipboardSync();
});
// ---------- 剪贴板同步方式/条数自绘下拉（与默认AI 来源同款实现：
// 按钮 + 应用内菜单，✓ 标当前项，Esc/上下键导航，选完焦点还给按钮） ----------
function setupMenuDropdown(btnId, menuId, options, getCurrent, onPick) {
  const btn = $(btnId), menu = $(menuId);
  const close = () => menu.classList.add("hidden");
  const open = () => {
    menu.innerHTML = "";
    const cur = getCurrent();
    for (const [v, label] of options) {
      const b = document.createElement("button");
      b.textContent = (String(cur) === String(v) ? "✓ " : "") + label;
      b.addEventListener("click", async () => {
        close();
        btn.focus();
        await onPick(v);
      });
      menu.appendChild(b);
    }
    menu.onkeydown = (e) => {
      const items = [...menu.querySelectorAll("button")];
      const i = items.indexOf(document.activeElement);
      if (e.key === "Escape") { e.preventDefault(); close(); btn.focus(); }
      else if (e.key === "ArrowDown") { e.preventDefault(); (items[i + 1] || items[0]).focus(); }
      else if (e.key === "ArrowUp") { e.preventDefault(); (items[i - 1] || items[items.length - 1]).focus(); }
    };
    menu.classList.remove("hidden");
    const curBtn = [...menu.querySelectorAll("button")].find((b) => b.textContent.startsWith("✓ "));
    (curBtn || menu.querySelector("button")).focus();
  };
  btn.addEventListener("click", (e) => {
    e.stopPropagation();
    if (menu.classList.contains("hidden")) open(); else close();
  });
}
setupMenuDropdown("clip-mode-btn", "clip-mode-menu",
  [["auto", I18N.t("common.automatic")], ["manual", I18N.t("common.manual")]],
  () => clipView.mode,
  async (v) => {
    await invoke("set_clipboard_sync_mode", { mode: v }).catch(() => {});
    showToast(v === "manual" ? I18N.t("settings.switchedToManualSyncCopiedContentIsHeldAndOnlySentWhenYouPress") : I18N.t("settings.switchedToAutomaticSyncCopiedContentIsSentImmediately"));
    loadClipboardSync();
  });
setupMenuDropdown("clip-count-btn", "clip-count-menu",
  [[1, I18N.t("common.latest1")], [2, I18N.t("common.latest2")], [3, I18N.t("common.latest3")], [5, I18N.t("common.latest5")]],
  () => clipView.count,
  async (v) => {
    await invoke("set_clipboard_sync_count", { count: v }).catch(() => {});
    showToast(I18N.t("settings.syncCountSetToLatestItems", { v: v }));
    loadClipboardSync();
  });
// ---------- 剪贴板同步上限：自动/手动各一份（QA 268 追加） ----------
// 存后端设置 clip_auto_max_kb / clip_manual_max_kb（KB 整数）：
// 预设下拉 + 自定义输入（16–2048），前端先钳制、后端再钳制，
// 改完即时生效。两份控件同构，共用 setupClipMax 接线（与发送
// 切片偏好同款交互）。
const CLIP_MAX_PRESETS = [16, 32, 64, 128, 256, 512, 1024, 2048];
let clipAutoMaxKb = 64;
let clipManualMaxKb = 64;
function clipMaxLabel(kb) {
  if (kb === 64) return I18N.t("common.n64KbDefault");
  if (kb === 2048) return I18N.t("common.n2048Kb2Mb");
  return kb + " KB";
}
function renderClipMax(prefix, kb) {
  $(prefix + "-btn").textContent = clipMaxLabel(kb) + " ▾";
  const custom = !CLIP_MAX_PRESETS.includes(kb);
  $(prefix + "-custom-row").classList.toggle("hidden", !custom);
  if (custom) $(prefix + "-input").value = kb;
}
function renderClipAutoMax() { renderClipMax("clip-auto-max", clipAutoMaxKb); }
function renderClipManualMax() { renderClipMax("clip-manual-max", clipManualMaxKb); }
function setupClipMax(prefix, cmd, name, getKb, applyKb) {
  const save = async (kb) => {
    try {
      await invoke(cmd, { kb });
      applyKb(kb);
      showToast(I18N.t("common.setToKb", { name: name, kb: kb }));
    } catch (e) { showToast(I18N.t("file.failedToSave", { name: name }) + e); }
  };
  setupMenuDropdown(prefix + "-btn", prefix + "-menu",
    [...CLIP_MAX_PRESETS.map((n) => [n, clipMaxLabel(n)]), ["custom", I18N.t("common.custom")]],
    () => (CLIP_MAX_PRESETS.includes(getKb()) ? getKb() : "custom"),
    async (v) => {
      if (v === "custom") {
        $(prefix + "-custom-row").classList.remove("hidden");
        const inp = $(prefix + "-input");
        if (!inp.value) inp.value = getKb();
        inp.focus();
        inp.select();
        return;
      }
      await save(v);
    });
  $(prefix + "-save").addEventListener("click", async () => {
    const raw = Number($(prefix + "-input").value);
    if (!Number.isInteger(raw)) { showToast(I18N.t("common.enterAnIntegerBetween16And2048Kb")); return; }
    const n = Math.min(2048, Math.max(16, raw));
    $(prefix + "-input").value = n;
    await save(n);
  });
  $(prefix + "-input").addEventListener("keydown", (e) => {
    if (e.key === "Enter") { e.preventDefault(); $(prefix + "-save").click(); }
  });
}
setupClipMax("clip-auto-max", "set_clipboard_auto_max_kb", I18N.t("settings.automaticSyncLimit"),
  () => clipAutoMaxKb, (kb) => { clipAutoMaxKb = kb; renderClipAutoMax(); });
setupClipMax("clip-manual-max", "set_clipboard_manual_max_kb", I18N.t("settings.manualSyncLimit"),
  () => clipManualMaxKb, (kb) => { clipManualMaxKb = kb; renderClipManualMax(); });
// ---------- 开发者模式：经典蓝牙发送切片偏好（QA 266） ----------
// 存后端设置 classic_send_slice："default"（8KB）/ "mtu"（跟随协商
// 帧长）/ 数字字符串（自定义）。改后下一次连接生效（写泵在连接
// 建立时读偏好定切片）。协商 MTU 展示值取自当前经典连接，进设置
// 页、开关开发者模式与连接状态变化时刷新。
let slicePref = "default";
const SLICE_PRESETS = ["1024", "2048", "4096", "16384", "32768", "65536"];
function slicePrefLabel(v) {
  if (v === "mtu") return I18N.t("common.followNegotiatedFrameSize");
  if (v === "default") return I18N.t("common.n8192Default");
  if (v === "65536") return I18N.t("common.n65536WholeFrame");
  return String(v);
}
function sliceMenuCurrent() {
  if (slicePref === "default" || slicePref === "mtu") return slicePref;
  return SLICE_PRESETS.includes(slicePref) ? slicePref : "custom";
}
function renderSlicePref() {
  $("slice-mode-btn").textContent = slicePrefLabel(slicePref) + " ▾";
  const custom = sliceMenuCurrent() === "custom";
  $("slice-custom-row").classList.toggle("hidden", !custom);
  if (custom) $("slice-custom-input").value = slicePref;
}
async function loadSlicePref() {
  try { slicePref = await invoke("get_send_slice_pref"); }
  catch { slicePref = "default"; }
  renderSlicePref();
}
async function saveSlicePref(v) {
  try {
    await invoke("set_send_slice_pref", { pref: v });
    slicePref = v;
    renderSlicePref();
    showToast(I18N.t("settings.sendSliceSizeSetTo") + slicePrefLabel(v) + I18N.t("conn.itTakesEffectOnTheNextConnection"));
  } catch (e) { showToast(I18N.t("settings.failedToSaveTheSendSliceSize") + e); }
}
setupMenuDropdown("slice-mode-btn", "slice-mode-menu",
  [["default", I18N.t("common.n8192Default")], ["mtu", I18N.t("common.followNegotiatedFrameSize")],
   ["1024", "1024"], ["2048", "2048"], ["4096", "4096"],
   ["16384", "16384"], ["32768", "32768"], ["65536", I18N.t("common.n65536WholeFrame")],
   ["custom", I18N.t("common.custom")]],
  () => sliceMenuCurrent(),
  async (v) => {
    if (v === "custom") {
      $("slice-custom-row").classList.remove("hidden");
      const inp = $("slice-custom-input");
      if (!inp.value) inp.value = (slicePref === "default" || slicePref === "mtu") ? "8192" : slicePref;
      inp.focus();
      inp.select();
      return;
    }
    await saveSlicePref(v);
  });
$("slice-custom-save").addEventListener("click", async () => {
  const raw = Number($("slice-custom-input").value);
  if (!Number.isInteger(raw)) { showToast(I18N.t("common.enterAnIntegerBetween512And65536")); return; }
  const n = Math.min(65536, Math.max(512, raw));
  $("slice-custom-input").value = n;
  await saveSlicePref(String(n));
});
$("slice-custom-input").addEventListener("keydown", (e) => {
  if (e.key === "Enter") { e.preventDefault(); $("slice-custom-save").click(); }
});
async function refreshDevMtu() {
  if (!state.devMode) return;
  const el = $("dev-mtu");
  if (!el) return;
  try {
    const v = await invoke("get_classic_mtu");
    el.textContent = v ? v + I18N.t("settings.bytes") : I18N.t("conn.notConnectedDash");
  } catch { el.textContent = "—"; }
}
// ---------- 输入框发送/换行键（v1.0.4 复测 #4，用户拍板自由录制）
// 口径：只能设回车键的组合（裸 Enter 或带 Ctrl/Alt/Shift/Super 的
// Enter），发送键与换行键不得相同；默认 Enter 发送、Shift+Enter
// 换行。存 localStorage（本机界面偏好，与 AI 思考开关同口径），聊天
// 与 AI 两个输入框共用，输入框占位提示随设置同步。 ----------
/** 把一次 keydown 归一成组合键字符串（如 "Enter"、"Ctrl+Enter"）。 */
function keyEventCombo(e) {
  const parts = [];
  if (e.ctrlKey) parts.push("Ctrl");
  if (e.altKey) parts.push("Alt");
  if (e.shiftKey) parts.push("Shift");
  if (e.metaKey) parts.push("Super");
  let k = e.key;
  if (k === " ") k = "Space";
  else if (k.length === 1) k = k.toUpperCase();
  parts.push(k);
  return parts.join("+");
}
function isEnterCombo(combo) {
  return typeof combo === "string" && combo.split("+").pop() === "Enter";
}
const COMPOSER_KEY_DEFAULTS = { send: "Enter", newline: "Shift+Enter" };
let composerKeys = (() => {
  let send = localStorage.getItem("composer_send_key");
  let newline = localStorage.getItem("composer_newline_key");
  if (!isEnterCombo(send) || !isEnterCombo(newline) || send === newline) {
    send = COMPOSER_KEY_DEFAULTS.send;
    newline = COMPOSER_KEY_DEFAULTS.newline;
  }
  return { send, newline };
})();
/** 在光标处插入一个换行（带修饰键的组合默认不换行，手动补上）。 */
function insertComposerNewline(el) {
  el.focus();
  let inserted = false;
  try {
    inserted = document.execCommand("insertText", false, "\n");
  } catch (_) {
    inserted = false; // 个别内核没实现 execCommand，走下面的手动拼接
  }
  if (!inserted) {
    const s = el.selectionStart ?? el.value.length;
    const en = el.selectionEnd ?? el.value.length;
    el.value = el.value.slice(0, s) + "\n" + el.value.slice(en);
    el.selectionStart = el.selectionEnd = s + 1;
    el.dispatchEvent(new Event("input", { bubbles: true }));
  }
}
/** 输入框回车类按键分流：命中发送键→发送；命中换行键→换行（裸
 * Enter/Shift+Enter 是 textarea 默认换行、不拦；带 Ctrl/Alt/Super 的
 * 组合默认不换行，手动插入）；都没命中不干预（默认行为）。 */
function handleComposerKey(e, el, sendFn) {
  if (e.key !== "Enter") return;
  const combo = keyEventCombo(e);
  if (combo === composerKeys.send) {
    e.preventDefault();
    sendFn();
  } else if (combo === composerKeys.newline) {
    if (e.ctrlKey || e.altKey || e.metaKey) {
      e.preventDefault();
      insertComposerNewline(el);
    }
  }
}
/** 占位提示与设置页录制框回显，跟当前设置保持一致。 */
function paintComposerKeyHints() {
  const ci = $("input");
  if (ci) ci.placeholder = I18N.t("chat.typeAMessageToSendForANewLine", { send: composerKeys.send, newline: composerKeys.newline });
  const ai = $("ai-input");
  if (ai) ai.placeholder = I18N.t("ai.askAiAQuestionToSendForANewLine", { send: composerKeys.send, newline: composerKeys.newline });
  const sk = $("send-key-input");
  if (sk && document.activeElement !== sk) sk.value = composerKeys.send;
  const nk = $("newline-key-input");
  if (nk && document.activeElement !== nk) nk.value = composerKeys.newline;
}
function saveComposerKeys() {
  localStorage.setItem("composer_send_key", composerKeys.send);
  localStorage.setItem("composer_newline_key", composerKeys.newline);
  paintComposerKeyHints();
}
/** 录制框接线：点中后按下组合键即录入（同剪贴板快捷键录制口径，
 * 但这里只收回车键组合）；Esc 取消；与另一键相同则拦下不存。 */
function wireComposerKeyRecorder(input, which) {
  if (!input) return;
  let recording = false;
  input.addEventListener("focus", () => {
    recording = true;
    input.classList.add("recording");
    input.value = I18N.t("common.pressAKeyCombination");
  });
  input.addEventListener("blur", () => {
    recording = false;
    input.classList.remove("recording");
    paintComposerKeyHints();
  });
  input.addEventListener("keydown", (e) => {
    if (!recording) return;
    if (e.key === "Tab") return; // 放行 Tab 移焦（评审整改）：录制靠 blur 收尾，吞了 Tab 用户会被困在框里
    e.preventDefault();
    if (e.key === "Escape") { input.blur(); return; }
    if (["Control", "Alt", "Shift", "Meta"].includes(e.key)) return; // 只按了修饰键，等主键
    if (e.key !== "Enter") {
      showToast(I18N.t("common.onlyCombinationsBasedOnEnterAreAllowedEGEnterShiftEnterCtrlEnter"));
      return;
    }
    const combo = keyEventCombo(e);
    const other = which === "send" ? composerKeys.newline : composerKeys.send;
    if (combo === other) {
      showToast(I18N.t("file.theSendKeyAndTheNewlineKeyCannotBeTheSame"));
      return;
    }
    composerKeys[which] = combo;
    saveComposerKeys();
    showToast(which === "send" ? I18N.t("file.sendKeySetTo", { combo: combo }) : I18N.t("common.newlineKeySetTo", { combo: combo }));
    input.blur();
  });
}
wireComposerKeyRecorder($("send-key-input"), "send");
wireComposerKeyRecorder($("newline-key-input"), "newline");
$("composer-keys-reset")?.addEventListener("click", () => {
  composerKeys = { ...COMPOSER_KEY_DEFAULTS };
  saveComposerKeys();
  showToast(I18N.t("file.sendNewlineKeysRestoredToDefaultEnterToSendShiftEnterForANewLine"));
});
paintComposerKeyHints();

// ---------- 手动同步快捷键录制：点中输入框后按下组合键即录入
// （必须带 Ctrl/Alt/Super 至少一个，不然会跟平时打字冲突）；
// Esc 取消，录完即保存，后端随即重新注册。 ----------
let clipHotkeyRecording = false;
const clipHotkeyInput = $("clip-hotkey-input");
clipHotkeyInput.addEventListener("focus", () => {
  clipHotkeyRecording = true;
  clipHotkeyInput.classList.add("recording");
  clipHotkeyInput.value = I18N.t("common.pressAKeyCombination");
});
clipHotkeyInput.addEventListener("blur", () => {
  clipHotkeyRecording = false;
  clipHotkeyInput.classList.remove("recording");
  loadClipboardSync();
});
clipHotkeyInput.addEventListener("keydown", async (e) => {
  if (!clipHotkeyRecording) return;
  e.preventDefault();
  if (e.key === "Escape") { clipHotkeyInput.blur(); return; }
  if (["Control", "Alt", "Shift", "Meta"].includes(e.key)) return; // 只按了修饰键，等主键
  if (!e.ctrlKey && !e.altKey && !e.metaKey) {
    showToast(I18N.t("settings.theShortcutMustIncludeCtrlOrAltOrItWillConflictWithNormalTyping"));
    return;
  }
  const parts = [];
  if (e.ctrlKey) parts.push("Ctrl");
  if (e.altKey) parts.push("Alt");
  if (e.shiftKey) parts.push("Shift");
  if (e.metaKey) parts.push("Super");
  let key = e.key;
  if (key === " ") key = "Space";
  else if (key.length === 1) key = key.toUpperCase();
  parts.push(key);
  const combo = parts.join("+");
  try {
    await invoke("set_clipboard_sync_hotkey", { hotkey: combo });
    showToast(I18N.t("settings.manualSyncShortcutSetTo", { combo: combo }));
  } catch (err) { showToast(humanizeWsaError(err)); }
  clipHotkeyInput.blur();
});
$("clip-hotkey-reset").addEventListener("click", async () => {
  try {
    await invoke("set_clipboard_sync_hotkey", { hotkey: "Ctrl+Alt+V" });
    showToast(I18N.t("settings.shortcutRestoredToDefaultCtrlAltV"));
  } catch (err) { showToast(humanizeWsaError(err)); }
  loadClipboardSync();
});
// ---------- 立即同步一次（按钮与全局快捷键共用结果口径） ----------
function clipManualResultToast(v) {
  if (!v) return;
  if (v.kind === "sent") showToast(v.count > 1 ? I18N.t("settings.syncedTheLatestItemsToTheOtherSide", { count: v.count }) : I18N.t("settings.syncedToTheOtherSide"));
  else if (v.kind === "not_connected") showToast(I18N.t("settings.noDeviceConnectedYetConnectFirstThenSync"));
  else if (v.kind === "local_off") showToast(I18N.t("settings.clipboardSyncIsNotEnabledOnThisDevice"));
  else if (v.kind === "peer_off") showToast(I18N.t("settings.theOtherSideHasNotEnabledClipboardSync"));
  else if (v.kind === "empty") showToast(I18N.t("settings.nothingToSyncYetCopySomethingFirst"));
  else if (v.kind === "occupied") showToast(I18N.t("settings.theClipboardIsBusyWithAnotherProgramNoNewContentWasReadThisTime"));
}
$("btn-clip-sync-now").addEventListener("click", async () => {
  try { clipManualResultToast(await invoke("sync_clipboard_now")); }
  catch (e) { showToast(I18N.t("settings.syncFailed") + e); }
});
$("local-api-toggle").addEventListener("change", async (e) => {
  await invoke("set_local_api", { enabled: e.target.checked, key: null });
  loadGatewaySettings();
});
$("btn-copy-api-addr").addEventListener("click", () => {
  navigator.clipboard
    .writeText($("local-api-addr").textContent)
    .then(() => showToast(I18N.t("settings.apiAddressCopied")));
});
$("btn-local-api-save").addEventListener("click", async () => {
  const v = $("local-api-key").value;
  if (!v) {
    $("local-api-result").textContent = I18N.t("settings.theKeyIsEmptyAndWasNotChangedUseTheClearButtonToRemoveIt");
    return;
  }
  await invoke("set_local_api", { enabled: $("local-api-toggle").checked, key: v });
  $("local-api-key").value = "";
  $("local-api-result").textContent = I18N.t("settings.keySaved");
  loadGatewaySettings();
});
$("btn-local-api-clear").addEventListener("click", async () => {
  await invoke("set_local_api", { enabled: $("local-api-toggle").checked, key: "" });
  $("local-api-result").textContent = I18N.t("settings.keyCleared");
  loadGatewaySettings();
});
$("btn-clean-cache").addEventListener("click", async () => {
  const freed = await invoke("clean_cache");
  $("store-result").textContent =
    freed > 0 ? I18N.t("settings.cacheClearedFreed", { v: fmtSize(freed) }) : I18N.t("settings.noCacheToClear");
  loadStorageStats();
});
// #14 清空聊天记录可选范围（v2.6.5）：先选范围（近 24 小时/近 7 天/
// 近 30 天/全部），再二次确认；后端只删范围内的消息及其彩签/收藏/
// 置顶标记，范围外一条不动。
// v1.0.2 ④：对话框加独立勾选「同时删除相关文件」（默认不勾；勾上才删，
// 且只删所选范围内消息关联的、位于应用下载目录里的实体文件——后端
// 命令带 deleteFiles 参数执行，前端只传开关）；单会话清空（AI 会话
// 菜单的「清空聊天记录」）复用同一对话框（会话模式），口径一致。
function clearRangeLabel(range) {
  return { "24h": I18N.t("common.last24Hours"), "7d": I18N.t("common.last7Days"), "30d": I18N.t("common.last30Days"), "all": I18N.t("common.allTime") }[range] || range;
}
let clearMode = { kind: "range" }; // 或 { kind: "conversation", convId, title }
/** 打开清空对话框：range=设置页按范围清；conversation=只清指定 AI 会话。
 * 勾选每次打开都复位为不勾（默认不删文件，用户每回显式决定）。 */
function openClearModal(mode) {
  clearMode = mode;
  const conv = mode.kind === "conversation";
  $("clear-title").textContent = conv ? I18N.t("chat.clearChatHistoryOf", { title: mode.title }) : I18N.t("chat.clearChatHistory");
  $("clear-desc").textContent = conv
    ? I18N.t("chat.onlyThisConversationSMessagesAreClearedTheConversationItselfIs")
    : I18N.t("chat.onlyMessagesWithinTheSelectedRangeAreClearedRecordsOutsideThe");
  document.querySelector("#clear-modal .clear-range-list").classList.toggle("hidden", conv);
  $("clear-conv-go").classList.toggle("hidden", !conv);
  $("clear-delete-files").checked = false;
  $("clear-modal").classList.remove("hidden");
}
/** 二次确认文案里的删文件说明（按当前模式写清作用域）。 */
function clearFilesSuffix() {
  if (!$("clear-delete-files").checked) return "";
  const scope = clearMode.kind === "conversation" ? I18N.t("chat.filesLinkedToThisConversationSMessages") : I18N.t("chat.filesLinkedToMessagesInTheSelectedRange");
  return I18N.t("update.alsoDeleteRelatedFilesIsCheckedAndFilesInTheAppDownloadFolder", { scope: scope });
}
$("btn-clear-history").addEventListener("click", () => {
  // 流式进行中不许清（第三方评审采纳）：清完重拉会把正在写的流式
  // 气泡从文档上摘掉，后续分片写进脱离文档的节点、状态错乱
  if (state.aiGenerating || chatAiBusy || state.streamEl) {
    showToast(I18N.t("ai.aiIsStillReplyingWaitForItToFinishBeforeClearing"));
    return;
  }
  openClearModal({ kind: "range" });
});
$("clear-cancel").addEventListener("click", () => $("clear-modal").classList.add("hidden"));
$("clear-modal").addEventListener("click", (e) => {
  if (e.target === $("clear-modal")) $("clear-modal").classList.add("hidden");
});
document.querySelectorAll("#clear-modal .clear-range").forEach((b) => {
  b.addEventListener("click", async () => {
    const range = b.dataset.range;
    const deleteFiles = $("clear-delete-files").checked;
    $("clear-modal").classList.add("hidden");
    const ok = await showConfirm(
      I18N.t("tag.clearTheChatHistoryOfMessagesInRangeAlongWithTheirTagsFavorites", { v: clearRangeLabel(range), v1: clearFilesSuffix() }),
      I18N.t("chat.clear"),
      // QA 336：清空框→确认框交接，遮罩瞬显、压暗不断档
      { instantBackdrop: true }
    );
    if (!ok) return;
    try {
      const r = await invoke("clear_chat_history", { range, deleteFiles });
      const filesNote = r.files_deleted ? I18N.t("file.andDeletedRelatedFiles", { files_deleted: r.files_deleted }) : "";
      $("store-result").textContent = I18N.t("chat.clearedChatMessages2", { messages: r.messages, v: clearRangeLabel(range), filesNote: filesNote });
      // 列表按当前会话重新拉取（范围清理后旧渲染集必然过期）
      state.renderedChat.clear();
      state.renderedAi.clear();
      if (state.peerConvId) await loadChatMessages();
      await loadAiMessages();
      refreshRibbon();
      loadStorageStats();
      showToast(I18N.t("chat.clearedChatMessages", { messages: r.messages, filesNote: filesNote }));
    } catch (e) { showToast(I18N.t("chat.failedToClear") + e); }
  });
});
// 会话模式：只清指定 AI 会话（菜单入口复用同一对话框与同一勾选）
$("clear-conv-go").addEventListener("click", async () => {
  if (clearMode.kind !== "conversation") return;
  // 与菜单入口同一守卫：执行瞬间仍在生成就拦下（清完重拉会把正在写的
  // 流式气泡从文档上摘掉；旧版菜单两步武装在第二下时复查，本处等效）
  if (state.aiGenerating || chatAiBusy || state.streamEl) {
    showToast(I18N.t("ai.aiIsStillReplyingWaitForItToFinishBeforeClearing"));
    return;
  }
  const { convId } = clearMode;
  const deleteFiles = $("clear-delete-files").checked;
  $("clear-modal").classList.add("hidden");
  const ok = await showConfirm(
    I18N.t("tag.clearTheChatHistoryOfThisConversationSMessagesAlongWithTheirTags", { title: clearMode.title, v: clearFilesSuffix() }),
    I18N.t("chat.clear"),
    // QA 336：清空框→确认框交接，遮罩瞬显、压暗不断档
    { instantBackdrop: true }
  );
  if (!ok) return;
  try {
    const r = await invoke("clear_ai_conversation_messages", { conversationId: convId, deleteFiles });
    const filesNote = r.files_deleted ? I18N.t("file.andDeletedRelatedFiles", { files_deleted: r.files_deleted }) : "";
    if (state.aiConvId === convId) {
      state.renderedAi.clear();
      await loadAiMessages();
      refreshPinBar();
    }
    showToast(I18N.t("chat.clearedChatMessages", { messages: r.messages, filesNote: filesNote }));
  } catch (e) { showToast(I18N.t("chat.failedToClear") + e); }
});

// ---------- 导出 ----------
/** 导出当前设备会话为 Markdown 文本文件（路径由保存对话框选定）。 */
async function exportCurrentConv() {
  if (!state.peerConvId) { showToast(I18N.t("chat.noConversationToExportYet")); return; }
  const msgs = await invoke("list_messages", { conversationId: state.peerConvId, limit: 1000 });
  const lines = [I18N.t("chat.bluelinkChatHistory"), "", I18N.t("chat.exported", { v: new Date().toLocaleString("zh-CN") }), ""];
  for (const m of msgs) {
    const who = m.sender === "me" ? I18N.t("common.me") : I18N.t("conn.peer");
    // #11：导出同样按类型写——图片组清单 JSON 不许原样进导出文件
    const body = m.kind === "text" ? m.body : msgSummary(m, 200);
    lines.push(`- [${fmtDay(m.created_at)} ${fmtTime(m.created_at)}] ${who}：${body}`);
  }
  const path = await window.__TAURI__.dialog.save({ defaultPath: "bluelink-chat.md", filters: [{ name: "Markdown", extensions: ["md"] }] });
  if (!path) return;
  await invoke("save_text_file", { path, content: lines.join("\n") });
}
$("btn-export").addEventListener("click", () => exportCurrentConv().catch((e) => showToast(I18N.t("chat.exportFailed") + e)));

// ---------- 命令面板（Ctrl+K） ----------
const paletteState = { items: [], sel: 0 };
async function refreshPalette(q) {
  const items = [];
  for (const [v, label] of [["chat", I18N.t("common.chat")], ["ai", I18N.t("ai.aiChat")], ["tags", I18N.t("common.tagsOverview")], ["favorites", I18N.t("tag.favorite")], ["settings", I18N.t("settings.settings")]])
    items.push({ label: I18N.t("common.open2", { label: label }), run: () => { if (v === "chat") goChat(); else switchView(v); } });
  if (state.connected) items.push({ label: I18N.t("conn.disconnect2"), run: () => $("btn-disconnect").click() });
  if (state.peerConvId) items.push({ label: I18N.t("chat.exportCurrentConversation"), run: () => exportCurrentConv() });
  try {
    for (const c of await invoke("list_categories"))
      items.push({ label: I18N.t("tag.categoryMessages", { name: c.name, count: c.count }), run: () => { switchView("tags"); openCategoryDrawer(c.color); } });
  } catch (_) { /* 忽略 */ }
  paletteState.items = items.filter((it) => !q || it.label.includes(q));
  paletteState.sel = 0;
  renderPalette();
}
function renderPalette() {
  const list = $("palette-list");
  list.innerHTML = "";
  paletteState.items.forEach((it, i) => {
    const d = document.createElement("div");
    d.className = "palette-item" + (i === paletteState.sel ? " sel" : "");
    d.textContent = it.label;
    d.addEventListener("click", () => { closePalette(); it.run(); });
    list.appendChild(d);
  });
}
function openPalette() {
  $("palette").classList.remove("hidden");
  $("palette-input").value = "";
  refreshPalette("");
  $("palette-input").focus();
}
function closePalette() { $("palette").classList.add("hidden"); }
$("palette-input").addEventListener("input", (e) => refreshPalette(e.target.value.trim()));
$("palette-input").addEventListener("keydown", (e) => {
  if (e.key === "ArrowDown") { e.preventDefault(); paletteState.sel = Math.min(paletteState.sel + 1, paletteState.items.length - 1); renderPalette(); }
  else if (e.key === "ArrowUp") { e.preventDefault(); paletteState.sel = Math.max(paletteState.sel - 1, 0); renderPalette(); }
  else if (e.key === "Enter") { const it = paletteState.items[paletteState.sel]; if (it) { closePalette(); it.run(); } }
  else if (e.key === "Escape") closePalette();
});
$("palette").addEventListener("click", (e) => { if (e.target === $("palette")) closePalette(); });
document.addEventListener("keydown", (e) => {
  // v1.4.2：独立查看器窗口或查看器全屏打开时，Ctrl+K 不得弹出主界面命令面板，
  // Ctrl+A 交由查看器自身的数据层选区模型（tvKeys）处理，避免原生 DOM 选区叠加冲突。
  const viewerEl = $("viewer");
  if (window.__VIEWER_REQ__ || (viewerEl && !viewerEl.classList.contains("hidden"))) return;
  if ((e.ctrlKey || e.metaKey) && e.key.toLowerCase() === "k") { e.preventDefault(); openPalette(); }
  // #16 Ctrl+A 作用域（v2.6.5）：只作用于焦点/选区所在的内容区，绝不
  // 跨区把整个界面选蓝。输入框走原生全选（不拦）；光标在某个消息
  // 气泡/查看器文本里 → 只选那个区；其余位置（框架区）直接拦下。
  if ((e.ctrlKey || e.metaKey) && e.key.toLowerCase() === "a") {
    const ae = document.activeElement;
    if (ae && (ae.tagName === "TEXTAREA" || ae.tagName === "INPUT" || ae.tagName === "SELECT" || ae.isContentEditable)) return;
    const sel = window.getSelection();
    // 锚点节点可能是文本节点（取父元素）也可能是元素本身（直接用）
    const anchorNode = sel && sel.anchorNode ? sel.anchorNode : null;
    const anchor = anchorNode
      ? (anchorNode.nodeType === 3 ? anchorNode.parentElement : anchorNode)
      : null;
    const zone = anchor && anchor.closest ? anchor.closest(".bubble, #viewer-lines") : null;
    e.preventDefault();
    if (zone) {
      const range = document.createRange();
      range.selectNodeContents(zone);
      sel.removeAllRanges();
      sel.addRange(range);
    }
  }
});

// ---------- 后端事件 ----------
// #20 「对方正在输入」自灭计时与统一清除口（断开/超时/对端停输共用）
let peerTypingTimer = null;
function clearPeerTyping() {
  clearTimeout(peerTypingTimer);
  peerTypingTimer = null;
  const hint = $("typing-hint");
  if (hint) hint.classList.add("hidden");
}
