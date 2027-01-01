async function wireEvents() {
  await listen("bt_devices", (e) => renderBtDevices(e.payload || []));
  await listen("connection_state", async (e) => {
    const wasConnected = state.connected;
    state.connected = e.payload.connected;
    if (state.connected) state.linkState = "on";
    // 横幅与连接状态不许打架（v1.0.5 装版实报）：连上即收横幅——
    // 对端反向拨入等路径恢复连接时，重连状态的收尾事件可能缺失，
    // 顶栏已显示「已连接」而横幅还停在「正在自动重连」。断开事件
    // 同理收横幅：自然掉线时横幅尚未弹出（重连尝试在数秒后），
    // 此处收起是空操作。例外（评审补强）：断开事件到达时重连横幅
    // 已在岗（linkState=reconnecting），横幅归重连事件与「停止
    // 重连」按钮管，这里不抢收，防迟到的断开事件把重连中的横幅
    // 误收；手动断开的几个按钮各自在点击时收横幅，不靠这里收尾。
    if (state.connected || state.linkState !== "reconnecting") {
      $("reconnect-banner").classList.add("hidden");
    }
    $("nav-logo").classList.toggle("linked", state.connected);
    if (!state.connected) ringClearAll();
    state.peerName = e.payload.peer_name;
    // ㉛ 落点规则的数据面：记下实际连上的对端会话（断开时清空）
    state.connectedConvId = state.connected ? (e.payload.conversation_id || null) : null;
    loadGatewaySettings(); // ㉙ 连接状态变化时刷新可用模型一行
    $("connect-status").textContent = state.connected ? "" : $("connect-status").textContent;
    // 连接页的已连接卡与胶囊：连上时已连接卡替换本机设备卡，断开时恢复
    if (state.connected) {
      $("connected-name").textContent = state.peerName || I18N.t("conn.peerDevice");
      $("connected-sub").textContent = state.connectTransport ? transportName(state.connectTransport) : "";
      $("connected-card").classList.remove("hidden");
      $("my-card").classList.add("hidden");
      $("bt-code-card").classList.add("hidden");
      $("connect-view").classList.remove("code-open");
    } else {
      state.connectTransport = null;
      $("connected-card").classList.add("hidden");
      $("my-card").classList.remove("hidden");
    }
    updateCapsule();
    if (lastDevices.length) renderBtDevices(lastDevices);
    await loadConversations();
    if (state.connected) {
      // ㉛ 落点规则（定版）：一律打开实际连上的那个对端的会话——从
      // 会话 A 去连接、连上 B 就落 B 的会话，不回 A
      if (state.connectedConvId) {
        state.peerConvId = state.connectedConvId;
        state.chatDetailOpen = true; // 入口模型定版：连接落点即详情已打开
        const cur = (await invoke("list_conversations").catch(() => []))
          .find((c) => c.id === state.connectedConvId);
        if (cur) state.peerConvTitle = cur.title || "";
      }
      // 在连接页/聊天页时落到该会话；在别的页（AI/设置等）不打断
      if (state.view === "connect" || state.view === "chat") { switchView("chat"); loadChatMessages(); }
      syncOfflineUI();
    } else {
      // 入口定版·断开落点修订（2026-11-22 用户拍板，覆盖旧
      // 「断开不踢出聊天页」）：连接中途断开默认落连接页；断开同时
      // 作废「切回恢复」资格（chatDetailOpen 清零）——离线看会话的
      // 唯一路径恢复为手动展开会话列表点选。自动重连横幅本就浮在
      // 窗口顶层、随之落在连接页上；重连成功仍走上面连接分支自动
      // 落对端会话。#20：「对方正在输入」与连接硬绑定，断开立即清。
      state.linkState = "off";
      clearPeerTyping();
      loadLastPeer();
      syncOfflineUI();
      // 落点只在「真掉线沿」执行一次：重复的未连接事件（重连停止等）
      // 不许把用户正离线翻看的会话详情再次抢走。
      if (wasConnected) {
        state.chatDetailOpen = false;
        if (state.view === "chat") switchView("connect");
      }
    }
    updateAiState();
    // v1.0.7：连接一变，设置页的易变字段（剪贴板状态、网关可用
    // 模型、本地 API 状态）立即跟上，不等用户切页重进
    refreshSettingsLive();
  });
  await listen("message_new", (e) => {
    const m = e.payload;
    ringPulse(m.sender === "me" ? "me" : "peer");
    if (m.conversation_id === state.aiConvId) appendMessage($("ai-messages"), m, state.renderedAi, { ai: true });
    else if (m.conversation_id === state.peerConvId && state.chatHasNewer) {
      // QA 333：尾部被裁时新消息不在挂载窗口内，直接追加会在中间留洞——
      // 跟随开着则跳到真最新（重载最新页，新消息在内）；跟随关着不追加，
      // 下翻/回到底部时自然出现；日期栏也不补（新消息日期未挂载）。
      if (state.follow.chat) jumpToLatestChat();
    }
    else if (m.conversation_id === state.peerConvId) {
      // v1.5.3：严禁跨会话串台——已连设备 A 但在翻看设备 B 历史时，
      // 设备 A 发来的新消息绝不能画进设备 B 的消息流。
      appendMessage($("messages"), m, state.renderedChat, {});
      rebuildDateRail();
    }
  });
  await listen("notification_activated", (e) => {
    // 点系统通知（Windows WinRT 激活回调）回窗：后端已把窗口带回前台，
    // 这里只负责打开对应会话（设备会话回聊天页，AI 会话回 AI 页）。
    const cid = e.payload && e.payload.conversation_id;
    if (cid && (cid === state.aiConvId || cid.startsWith("ai"))) { switchView("ai"); return; }
    if (cid && cid !== state.peerConvId) {
      const prevConvId = state.peerConvId;
      if (typeof flushPeerDraft === "function") flushPeerDraft(prevConvId);
      state.peerConvId = cid;
      state.peerConvTitle = (cid === state.connectedConvId && state.peerName) ? state.peerName : "";
      state.replyTo = null;
      const rbar = $("reply-bar");
      if (rbar) rbar.classList.add("hidden");
      if (typeof pendingAiRoute !== "undefined") pendingAiRoute = null;
      const abar = $("ai-route-bar");
      if (abar) abar.classList.add("hidden");
    }
    state.chatDetailOpen = true; // 通知直达打开详情（入口模型定版的明确动作）
    switchView("chat");
    loadChatMessages(); // ㉛ 通知回窗看历史同样不问连接状态
  });
  await listen("message_updated", (e) => {
    // 已有消息内容变化（图片组接收端逐张并入清单）：不在当前列表
    // 里就忽略（下次加载自然带出）。
    const m = e.payload;
    if (!m || m.conversation_id === state.aiConvId) return;
    registerGroupMembers(m);
    delete state.groupFiles[m.id];
    const row = document.querySelector(`#messages [data-mid="${m.id}"]`);
    if (!row) return;
    const gb = row.querySelector(".bubble");
    // QA 234：图组行原地刷新（换清单+刷卡面+按账重绘环），不再整行
    // 重建——重建让每张图到达都全组闪一下（新 img 重新解码、定框
    // 尺寸从头收集、环重放一遍）。
    if (row.dataset.kind === "imagegroup" && gb && gb._grefresh) {
      gb._grefresh(m);
      paintGroupRing(gb, m.id, true);
      return;
    }
    const fresh = buildMessageEl(m, {});
    fresh.dataset.ts = row.dataset.ts;
    fresh.dataset.seq = row.dataset.seq;
    if (row.classList.contains("grouped")) fresh.classList.add("grouped");
    row.replaceWith(fresh);
  });
  await listen("file_renamed", (e) => {
    const p = e.payload || {};
    if (!p.message_id || !p.name) return;
    const fn = document.querySelector(`[data-mid="${p.message_id}"] .file-name`);
    if (fn) fn.textContent = p.name;
    if (typeof TV !== "undefined" && TV.msgId === p.message_id) {
      const prevLang = TV.lang;
      TV.name = p.name;
      if (p.path) TV.path = p.path;
      TV.ext = fileExt(p.name);
      TV.lang = langOfExt(TV.ext);
      TV.origLang = TV.lang;
      const vt = $("viewer-title");
      if (vt) vt.textContent = p.name;
      if (prevLang !== TV.lang && !TV.transformed && TV.lines.length && !$("viewer").classList.contains("hidden")) {
        tvSetText(TV.text);
      }
    }
  });
  await listen("message_status", (e) => {
    // 回执可能早于本地回显气泡渲染到达：找不到元素时稍后重试一次，避免状态标签停在「已发送」
    const apply = () => {
      const row = document.querySelector(`[data-mid="${e.payload.id}"] .msg-status`);
      if (row) {
        const srow = row.closest(".msg-row");
        applyStatus(row, e.payload.id, e.payload.status, !srow || srow.dataset.sender !== "peer");
      }
      // 图片组：组消息本身的状态是最终口径——成员 done 事件可能早于气泡渲染被丢，
      // 这里对账收起进度 UI，避免进度条永远停在「正在校验…」
      if (e.payload.status === "delivered" || e.payload.status === "failed" || e.payload.status === "cancelled") {
        const grow = document.querySelector(`[data-mid="${e.payload.id}"]`);
        if (grow && grow.dataset.kind === "imagegroup") {
          grow.querySelectorAll(".progress, .progress-meta").forEach((el) => el.classList.add("hidden"));
          // 圆环口径对账（QA 230，QA 242 补 cancelled）：成员终态
          // 缺失时组环会永停在「校验中」转圈——按组结果把未落定
          // 成员补齐再重绘，让聚合自己落定（计数口径仍以
          // paintGroupRing 为准）。取消的起因（本机/对端）从消息
          // 状态还原不出来，对账补账一律按本机口径 cancelled，
          // 精确起因以 transfer_state 事件为准。
          const gb = grow.querySelector(".bubble");
          if (gb) {
            const gp = groupProg(e.payload.id);
            const fill = e.payload.status === "delivered" ? "done" : (e.payload.status === "cancelled" ? "cancelled" : "failed");
            let touched = false;
            const mids = new Set([...gp.states.keys(), ...gp.members.keys()]);
            for (const mid2 of mids) {
              const s = gp.states.get(mid2);
              if (!s || !TRANSFER_TERMINAL.includes(s)) { gp.states.set(mid2, fill); touched = true; }
            }
            if (touched) paintGroupRing(gb, e.payload.id, false);
          }
        }
        // 单文件（QA 233）：单文件圆环的终态只靠 transfer_state 一条
        // 事件落定，发送中进度事件挤爆事件通道时终态会被丢，环永停
        // 「校验中」转圈（消息却已显示已送达）——图组对账没覆盖单
        // 文件，这里同理补上：消息状态是最终口径，传输账未落终态时
        // 按消息结果补账落环。
        if (grow && grow.dataset.kind === "file") {
          const rec = transferRecordOf(e.payload.id);
          if (!rec || !TRANSFER_TERMINAL.includes(rec.state)) {
            const fill = e.payload.status === "delivered" ? "done" : (e.payload.status === "cancelled" ? "cancelled" : "failed");
            const rec2 = noteTransferState(state.transferMap[e.payload.id] || "", fill, e.payload.id);
            const gb = grow.querySelector(".bubble");
            if (gb) paintTransferState(gb, rec2, false);
          }
        }
      }
      return !!row;
    };
    if (!apply()) setTimeout(apply, 400);
  });
  await listen("peer_typing", (e) => {
    // #20 / v1.5.3 双保险：提示只在「已连接且正在看该已连接设备会话」时显示；
    // 每次亮起都重置 4 秒自灭计时——对端输到一半断线/停手而「停止输入」事件没到时
    // 也不会永远挂着。断开连接或切到其他设备历史会话时立即清。
    if (e.payload && isViewingConnectedPeer()) {
      $("typing-hint").classList.remove("hidden");
      ringPulse("peer");
      clearTimeout(peerTypingTimer);
      peerTypingTimer = setTimeout(clearPeerTyping, 4000);
    } else {
      clearPeerTyping();
    }
  });
  await listen("clipboard_state", (e) => {
    const v = e.payload || {};
    // QA 296：后端推送的程序赋值同口径抑制过渡，不让开关自己滑
    beginSwitchSync();
    $("clip-sync-toggle").checked = !!v.local;
    endSwitchSync();
    $("clip-sync-status").textContent = clipStatusText(v);
    // v1.0.7：设置页在看时全量刷一遍剪贴板区（模式/条数/快捷键
    // 未生效标记都随连接与对端状态变）
    if (state.view === "settings") loadClipboardSync();
  });
  // 全局快捷键触发的手动同步结果：与按钮同一套人话提示
  await listen("clipboard_manual_result", (e) => clipManualResultToast(e.payload));
  // 快捷键注册失败（被其他程序占用）：弹提示 + 刷新设置页未生效标记
  await listen("clipboard_hotkey_error", (e) => {
    showToast(humanizeWsaError(e.payload || I18N.t("settings.failedToRegisterTheShortcut")));
    loadClipboardSync();
  });
  await listen("reconnect_state", (e) => {
    const v = e.payload || {};
    const banner = $("reconnect-banner");
    if (v.state === "trying") {
      state.linkState = "reconnecting"; // #17：重连中顶栏断开钮保留（可取消）
      syncOfflineUI();
      banner.classList.remove("hidden");
      $("reconnect-text").textContent = I18N.t("conn.connectionToWasLostReconnectingAutomatically", { v: v.peer_name || I18N.t("conn.peer") });
    } else if (v.state === "connected") {
      banner.classList.add("hidden");
      showToast(I18N.t("common.reconnectedToAutomatically", { v: v.peer_name || I18N.t("conn.peer") }));
    } else if (v.state === "background") {
      // QA 311：前台 180 秒耗尽转后台低频重连（每 60 秒一拨，
      // 无固定总上限）——横幅保持显示，不弹失败 toast。
      state.linkState = "reconnecting";
      syncOfflineUI();
      banner.classList.remove("hidden");
      $("reconnect-text").textContent = I18N.t("conn.connectionToWasLostTheOtherSideIsNotRespondingForNowReconnecting", { v: v.peer_name || I18N.t("conn.peer") });
    } else if (v.state === "gave_up") {
      // 防御分支：服务层 QA 311 起不再发 gave_up（改发 background），
      // 旧后端/旧事件仍到时按原口径处理。
      state.linkState = "off";
      syncOfflineUI();
      banner.classList.add("hidden");
      showToast(I18N.t("conn.automaticReconnectFailedCouldNotRestoreTheConnectionToPlease", { v: v.peer_name || I18N.t("conn.peer") }));
    }
  });
  await listen("clipboard_synced", (e) => {
    const kind = e.payload && e.payload.kind === "image" ? I18N.t("file.image") : I18N.t("common.text");
    $("clip-sync-status").textContent = I18N.t("settings.syncedJustReceived", { kind: kind });
  });
  // #2（v2.6.6）：传输事件一律先记账（state.transfers 权威账）再
  // 按账绘制；气泡不在场（还没渲染/已重渲染）不丢事件，气泡迟建
  // 时在 buildMessageEl 里按账回放。旧版「事件到达时现查气泡 +
  // lastFileBubble 单例兜底」在连珠速发下必冻（见 state.transfers
  // 字段注释的真机定案）。
  await listen("transfer_progress", (e) => {
    const { transfer_id, msg_id, received, total } = e.payload;
    // 中继更新包的传输不进聊天传输账，只喂更新框进度
    if (msg_id && msg_id.startsWith("update:")) { relayOnProgress(transfer_id, msg_id, received, total); return; }
    const rec = noteTransferProgress(transfer_id, msg_id, received, total);
    // 图片组成员的进度按组聚合显示在组气泡上（成员 msg_id → 组 id）
    const gid = msg_id ? (state.groupMemberOf || {})[msg_id] : null;
    if (gid) { updateGroupProgress(gid, msg_id, received, total); return; }
    const b = bubbleOfMsg(msg_id);
    if (b) paintTransferProgress(b, rec);
  });
  await listen("transfer_state", (e) => {
    const { transfer_id, state: tstate, msg_id } = e.payload;
    // 中继更新包同上：只喂更新框状态
    if (msg_id && msg_id.startsWith("update:")) { relayOnState(transfer_id, msg_id, tstate); return; }
    const rec = noteTransferState(transfer_id, tstate, msg_id);
    const mid = rec.msgId;
    // 图片组成员的状态同样按组聚合（完成时顺带刷新组气泡缩略图）
    const gid = mid ? (state.groupMemberOf || {})[mid] : null;
    if (gid) { updateGroupTransferState(gid, mid, tstate); return; }
    const b = bubbleOfMsg(mid);
    if (b) paintTransferState(b, rec);
  });
  await listen("update_package_ready", (e) => { relayOnPackageReady(e.payload || {}); });
  const cancelAiStreamRaf = () => {
    if (state.streamRaf) {
      cancelAnimationFrame(state.streamRaf);
      state.streamRaf = 0;
    }
  };
  const flushAiStreamRender = () => {
    state.streamRaf = 0;
    if (!state.streamEl || state.streamWaiting) return;
    const container = $("ai-messages");
    state.streamEl.innerHTML = md(state.streamText, { streaming: true });
    // 滚动定版：跟随开着才贴底；手势停跟随后流式再长也不动 scrollTop
    if (state.follow.ai && container) container.scrollTop = container.scrollHeight;
    syncAiBottomBtn();
  };
  await listen("ai_chunk", (e) => {
    const container = $("ai-messages");
    // #3：只渲染当前打开会话的流——其他会话（问AI 落 ai-default 等）
    // 的片混进当前列表会让气泡出现在错位置。
    if (e.payload.conversation_id && e.payload.conversation_id !== state.aiConvId) return;
    if (!state.streamEl) {
      const row = document.createElement("div");
      row.className = "msg-row";
      row.innerHTML = `<div class="msg"><div class="bubble"></div></div>`;
      // 兜底建行同守锚定纪律（#1）：bindNext——问题已渲染时它就是
      // 末行、挂末尾即其正下方；未渲染时等 appendMessage 绑定归位
      placeAiWaitingRow(container, row, { bindNext: true });
      state.streamEl = row.querySelector(".bubble");
      state.streamText = "";
    }
    // 首片到达：等待气泡原地转流式（④）——清掉等待样式与文案，
    // 之后按帧合并重渲染 Markdown（⑫，半截围栏由 md() 容错）
    if (state.streamWaiting) {
      state.streamEl.classList.remove("ai-waiting");
      state.streamEl.innerHTML = "";
      state.streamWaiting = false;
      const wr = $("ai-waiting-row");
      if (wr) wr.removeAttribute("id");
    }
    state.streamText += e.payload.delta;
    // 合帧渲染：每帧最多重排与重解析一次，避免高频 token 拖慢主线程
    if (!state.streamRaf) state.streamRaf = requestAnimationFrame(flushAiStreamRender);
  });
  await listen("ai_done", (e) => {
    cancelAiStreamRaf();
    state.streamEl = null;
    state.streamText = "";
    state.streamWaiting = false;
    loadAiMessages();
  });
  await listen("ai_error", (e) => {
    // 若已收到首片但本帧 rAF 尚未落屏，先刷出已收内容再清等待态，避免中途报错丢掉最后 16ms 正文
    if (state.streamRaf && !state.streamWaiting && state.streamEl && state.streamText) {
      cancelAiStreamRaf();
      flushAiStreamRender();
    }
    clearAiWaiting();
    showToast(e.payload.error);
  });
  // ⑤ 思考开关被当前接口忽略时的一次性小字提示（后端判定后回执）
  await listen("ai_thinking_note", () => {
    const n = $("ai-think-note");
    if (n) n.classList.remove("hidden");
  });
}

// ---------- 主题 ----------
// QA 320：主题切换同步翻色——旧版先等后端改原生标题栏颜色（invoke
// set_window_theme，最多等 120ms）再翻页面，按钮立即变、内容慢一拍；
// QA 313 已换自绘标题栏（颜色走 CSS 变量、随内容一起翻），原生标题栏
// 那步已无用，直接删掉等待与 syncWindowTheme（含「跟随系统」监听，
// 内容跟随系统走 CSS @media，本来就不需要 JS）。
// 另：切换瞬间加 theme-instant 压住全部过渡——各组件渐变时长不一
// （.btn 0.12s、input.text-input 无渐变），收尾时间不同就是时差；
// 翻色当帧无过渡、两帧后恢复，全部落在同一帧。
function applyTheme(mode) {
  document.querySelectorAll("#theme-seg button").forEach((b) =>
    b.classList.toggle("active", b.dataset.themeSet === mode));
  const root = document.documentElement;
  root.classList.add("theme-instant");
  if (mode === "system") root.removeAttribute("data-theme");
  else root.setAttribute("data-theme", mode);
  // 首帧已按无过渡翻完色，恢复过渡不产生二次渐变。
  requestAnimationFrame(() => requestAnimationFrame(() => root.classList.remove("theme-instant")));
}

// QA 324 揭纱过渡：主题切换不再瞬切，黑夜层从左上角斜着盖向右下角
// （盖上）或揭开（揭开），硬边、1.2 秒、第一版曲线。实现是克隆层：
// 整窗（标题栏 + 应用区）克隆一份强制深色，盖在真界面之上，用
// clip-path 三角裁剪扫过；层本身 pointer-events:none，动画期间点按
// 直达真界面，中途再点从当前位置倒放，不跳变、不闪白。减弱动效时
// 直接瞬切；偏好只在动画播完后保存（先保存会触发状态回推、把位置
// snap 到终点，演示第九版的教训）。
// 揭纱期间真界面滚动/操作了，克隆层逐帧跟状态（F4）；遮罩挂 inert，
// Tab 进不去克隆层（F5）。
// 曾走 View Transitions API：其快照层在 Chromium 里拦截点按
// （pointer-events 设了也没用），1.2 秒内整窗点不动，中途再点的定案
// 无法实现，故改用克隆层；另 ::view-transition-new(root) 这类选择器
// 才是合法写法，-root 后缀不存在，写错会被解析器整条丢掉。
const VEIL_DUR_MS = 1200;
const Veil = {
  overlay: null,
  snapshot: null,
  snapImg: null,
  snapUrl: null,
  snapSide: null,
  snapTheme: null,
  snapPending: false,
  snapFinishing: false,
  finishRaf: null,
  pendingTarget: null,
  snapQueued: null,
  snapGen: 0,
  snapUnsupported: false,
  raf: null,
  q: 0,
  v: 0,
  dir: null,
  target: null,
  pairMap: null,
  live: null,
  scrollCache: null,
  scrollDelta: null,
  btnPairs: null,
};
// QA 327：揭纱同步只跟“活”的节点——滚过的位置 + 表单值/禁用态。
// 旧版每帧全量同步 28666 对（scrollTop 读写触发布局），单帧最差 180ms，
// 是切换掉帧的主因；且建遮罩时按 scrollHeight 筛可滚动元素会逐个强制
// 渲染 content-visibility 行、建遮罩耗时 6 秒，万不可取。故改事件驱动：
// scroll（捕获，冒泡不到）/ input / change 常驻监听，只记“动过”的源节点；
// 建遮罩时活集 = 滚过的节点（去已离线）+ 输入类元素（选择器直取，无布局
// 开销），每帧只抄活集（通常几十个）。没滚过的位置恒为 0、与克隆默认值
// 一致，无需抄；揭纱期间新滚/新输的节点由监听实时补进活集。
const VeilScrolled = new Set();
function veilTrackEvent(e) {
  const t = e.target;
  if (!(t instanceof Element)) return;
  if (t.closest && t.closest("#veil-overlay")) return; // 克隆层自身的滚动不同步
  VeilScrolled.add(t);
  if (Veil.live && Veil.overlay) {
    // 揭纱期间新动过的节点：按路径在克隆层里找对应节点，实时补进活集
    // （pairMap 只含建遮罩时的活集，不预建全量映射）。
    if (!Veil.pairMap.has(t)) {
      const d = veilCloneOf(Veil.overlay, t);
      if (d) Veil.pairMap.set(t, d);
    }
    if (Veil.pairMap.has(t)) Veil.live.add(t);
    // 揭纱期间真节点滚动/改值时记入滚动缓存：事件时刻布局干净，读便宜；
    // 逐帧同步只按缓存写（见 veilSyncNode），绝不在 rAF 回调里读 scrollTop。
    // 克隆层自身的事件已在函数开头拦掉，这里只剩真节点。
    if (Veil.scrollCache) Veil.scrollCache.set(t, { top: t.scrollTop, left: t.scrollLeft });
  }
}
document.addEventListener("scroll", veilTrackEvent, true);
document.addEventListener("input", veilTrackEvent);
document.addEventListener("change", veilTrackEvent);
// 按下标路径在克隆层里找源节点的对应克隆：建遮罩时不再全量遍历
// 28666 对（收集 + 建 Map 约 55ms，是建遮罩的最贵一段）；只对活集
// （通常几十个）按路径找，每源约十步下标。wrap 里 #titlebar/#app
// 克隆的 id 保留（QA 324 定案），作用域选择器取克隆根、与真节点区分。
function veilCloneOf(wrap, s) {
  for (const id of ["titlebar", "app"]) {
    const root = document.getElementById(id);
    if (!root || (root !== s && !root.contains(s))) continue;
    const cloneRoot = wrap.querySelector("#" + id);
    if (!cloneRoot) return null;
    const path = [];
    let el = s;
    while (el !== root) {
      const parent = el.parentElement;
      if (!parent) return null;
      path.push(Array.prototype.indexOf.call(parent.children, el));
      el = parent;
    }
    let d = cloneRoot;
    for (let i = path.length - 1; i >= 0; i--) {
      d = d.children[path[i]];
      if (!d) return null;
    }
    return d;
  }
  return null;
}
// 活集：滚过的源节点 + 输入类元素（值/勾选/选中态不随克隆走，须抄，
// 数量极少）。BUTTON 不进活集：它的 value/disabled 都是反射属性，
// cloneNode 已原样抄过来，无需再同步。旧版全量同步 28666 对、单帧
// 最差 180ms，是切换掉帧的主因；切忌在收集时读 scrollHeight 判可滚
// 动——会逐个强制渲染 content-visibility 行，建遮罩耗时 6 秒。
function veilCollectLive() {
  const live = new Set();
  for (const el of VeilScrolled) if (el.isConnected) live.add(el);
  for (const id of ["titlebar", "app"]) {
    const root = document.getElementById(id);
    if (!root) continue;
    root.querySelectorAll("input, textarea, select").forEach((el) => live.add(el));
  }
  return live;
}
function veilSyncLive() {
  if (!Veil.pairMap || !Veil.live) return;
  for (const s of Veil.live) {
    const d = Veil.pairMap.get(s);
    if (d) veilSyncNode(s, d);
  }
  // QA 357：浮钮显隐同步——真列表的 44px 底边距（QA 353）由 :has() 跟浮钮
  // 显隐走；动画中途用户滚动致浮钮翻转时，真列表 clientHeight 会变，克隆
  // 浮钮若冻结在建遮罩时的状态，克隆视口就比真列表矮/高 44px、窗口边缘
  // 差一行。只镜像 .hidden 类（纯 DOM 写，不读布局）；类实际翻转时 CSS
  // 过渡与真列表同为 0.15s，克隆边距跟着走，逐帧只做 classList 检查，
  // 翻转那一帧才有一次克隆子树样式重算（且只在用户中途滚动时发生），
  // 不是 QA 329 那种逐帧读布局。
  if (Veil.btnPairs) {
    for (const pair of Veil.btnPairs) {
      const hidden = pair[0].classList.contains('hidden');
      if (pair[1].classList.contains('hidden') !== hidden) pair[1].classList.toggle('hidden', hidden);
    }
  }
}
// 第一版曲线近似（演示同款）：cubic-bezier(.45,0,.2,1) 的 y 分量
function veilCurve(t) { const u = 1 - t; return 3 * u * t * t + t * t * t; }
function effTheme(mode) {
  if (mode !== "system") return mode;
  return window.matchMedia("(prefers-color-scheme: dark)").matches ? "dark" : "light";
}
function domTheme() {
  // 当前 DOM 实际生效的主题（data-theme 有值即它，否则跟随系统）
  const a = document.documentElement.getAttribute("data-theme");
  if (a === "dark" || a === "light") return a;
  return window.matchMedia("(prefers-color-scheme: dark)").matches ? "dark" : "light";
}
function paintThemeSeg(mode) {
  document.querySelectorAll("#theme-seg button").forEach((b) =>
    b.classList.toggle("active", b.dataset.themeSet === mode));
}
// 当前主题偏好（localStorage["bl-theme"]）：light | dark | system（默认 system）
function themePref() { return localStorage.getItem("bl-theme") || "system"; }
// ---------- 主题按钮图标形变（QA 338）：JS 逐帧改 d 属性 ----------
// CSS d 在部分 WebView（iOS）不生效，月亮会 fallback 成 d 属性里的圆，
// 所以形状变形不走 CSS d，改由 JS 采样插值：沿月牙/太阳两条参考路径各
// 等分采样 32 点，逐帧线性插值后写回 d 属性（0.6 秒、缓动用 veilCurve，
// 与揭纱同曲线）。光线仍走 CSS 过渡（opacity/transform 各处都支持）。
// 参考路径藏在按钮 SVG 里（stroke="none"，只供采样）；初始 d 属性按
// 生效主题写对（init 时 paintThemeBtn 瞬切）。
// 注意：演示用的缓动是完整求解 cubic-bezier(.45,0,.2,1)（中点约 76%），
// 与纱的 veilCurve（中点 50%）不一致；应用里直接用 veilCurve，与纱
// 进度严格一致。
const TH_SHAPE_N = 32;
const TH_SHAPE_DUR = 600; // 形变一段 0.6 秒
const TH_MOON_D = "M10.18 6.9 A3.6 3.6 0 1 0 15.1 11.82 A4.41 4.41 0 0 1 10.18 6.9 Z";
const TH_SUN_D = "M12 6.4 A3.6 3.6 0 0 0 12 13.6 A3.6 3.6 0 0 0 12 6.4 Z";
const ThShape = { moon: null, sun: null, cur: null, raf: null, timer: null };
let ThPrevDark = null; // 按钮上次的生效主题（null=首次绘制）
function thShapeSample() {
  // 沿参考路径等分采样；失败时返回 false，走直接写 d 兜底
  try {
    const b = $("tb-theme");
    if (!b) return false;
    const rm = b.querySelector(".th-ref-moon"), rs = b.querySelector(".th-ref-sun");
    if (!rm || !rs) return false;
    const sample = (el) => {
      const len = el.getTotalLength(), pts = [];
      for (let i = 0; i < TH_SHAPE_N; i++) {
        const p = el.getPointAtLength(len * i / TH_SHAPE_N);
        pts.push([p.x, p.y]);
      }
      return pts;
    };
    ThShape.moon = sample(rm);
    ThShape.sun = sample(rs);
    return true;
  } catch (e) { return false; }
}
function thShapeD(pts) {
  let d = "M" + pts[0][0].toFixed(2) + " " + pts[0][1].toFixed(2);
  for (let i = 1; i < pts.length; i++) d += " L" + pts[i][0].toFixed(2) + " " + pts[i][1].toFixed(2);
  return d + " Z";
}
function thShapeSet(d) {
  // 写 d 属性到真按钮与克隆按钮（揭纱进行中克隆存在时一并写，纱边不跳变）
  const b = $("tb-theme");
  if (b) { const s = b.querySelector(".th-shape"); if (s) s.setAttribute("d", d); }
  if (Veil.overlay) {
    const cb = Veil.overlay.querySelector("#tb-theme");
    if (cb) { const s = cb.querySelector(".th-shape"); if (s) s.setAttribute("d", d); }
  }
}
function thShapeSnap(dark) {
  // 瞬切到目标形状（减弱动效 / 初始化 / 采样失败兜底）：写精确参考路径
  if (ThShape.timer) { clearTimeout(ThShape.timer); ThShape.timer = null; }
  if (ThShape.raf) { cancelAnimationFrame(ThShape.raf); ThShape.raf = null; }
  thShapeSet(dark ? TH_MOON_D : TH_SUN_D);
  if (!ThShape.moon || !ThShape.sun) thShapeSample();
  if (dark && ThShape.moon) ThShape.cur = ThShape.moon.map(p => [p[0], p[1]]);
  else if (!dark && ThShape.sun) ThShape.cur = ThShape.sun.map(p => [p[0], p[1]]);
}
function thShapeAnimate(toDark) {
  // 形变一段 0.6 秒：从当前点集插值到目标；中途再点从当前态倒回（from=cur）。
  // 减弱动效不走动画、直接瞬切；采样失败直接写 d 兜底。
  if (ThShape.timer) { clearTimeout(ThShape.timer); ThShape.timer = null; }
  if (ThShape.raf) { cancelAnimationFrame(ThShape.raf); ThShape.raf = null; }
  const reduced = window.matchMedia("(prefers-reduced-motion: reduce)").matches;
  if (!ThShape.moon || !ThShape.sun) thShapeSample();
  if (reduced || !ThShape.moon || !ThShape.sun || !ThShape.cur) { thShapeSnap(toDark); return; }
  const from = ThShape.cur;
  const to = toDark ? ThShape.moon : ThShape.sun;
  const t0 = performance.now();
  const step = (now) => {
    const p = Math.max(0, Math.min(1, (now - t0) / TH_SHAPE_DUR));
    const e = veilCurve(p); // 与纱同曲线（veilCurve 即纱进度函数）
    const pts = [];
    for (let i = 0; i < TH_SHAPE_N; i++) {
      pts.push([from[i][0] + (to[i][0] - from[i][0]) * e,
                from[i][1] + (to[i][1] - from[i][1]) * e]);
    }
    ThShape.cur = pts;
    thShapeSet(thShapeD(pts));
    if (!Veil.raf) thCentroidSync(); // QA 364：无纱形变时也逐帧补偿质心
    if (p < 1) { ThShape.raf = requestAnimationFrame(step); return; }
    ThShape.raf = null;
  };
  ThShape.raf = requestAnimationFrame(step);
}
function thShapeSchedule(toDark) {
  // 分段（与演示同结构）：月亮→太阳形变先行（0–0.6s），光线随后；
  // 太阳→月亮光线先收（0–0.6s，CSS 延时），形变晚 600ms 再动（0.6–1.2s）。
  // 减弱动效不排期、直接瞬切（否则形状要晚 600ms 才翻，与光线瞬切不同步）。
  if (window.matchMedia("(prefers-reduced-motion: reduce)").matches) {
    thShapeSnap(toDark);
    return;
  }
  if (toDark) {
    if (ThShape.timer) clearTimeout(ThShape.timer);
    ThShape.timer = setTimeout(() => { ThShape.timer = null; thShapeAnimate(true); }, TH_SHAPE_DUR);
  } else {
    thShapeAnimate(false);
  }
}
// 标题栏主题按钮（QA 334）：图标状态 = 当前生效主题——浅色是太阳、深色是
// 月亮；title 指向点按后的目标（照抄 paintTitlePinBtn 的 title 换法）。
function paintThemeBtn(mode) {
  const b = $("tb-theme");
  if (!b) return;
  const dark = effTheme(mode) === "dark";
  const first = ThPrevDark === null;
  const changed = !first && dark !== ThPrevDark;
  ThPrevDark = dark;
  b.classList.toggle("is-dark", dark);
  b.title = dark ? I18N.t("theme.switchToLight") : I18N.t("theme.switchToDark");
  syncVeilThemeBtn(); // 揭纱进行中：克隆光线与真按钮同步翻（QA 338）
  // 形变：首次按生效主题瞬切写对；主题变了按分段动画；只换语言主题不变不动
  if (first) thShapeSnap(dark);
  else if (changed) thShapeSchedule(dark);
  thCentroidSync(); // QA 364：减弱动效瞬切时一次到位；动画路径下此时图标未变，是空操作
}
// 揭纱克隆层里的主题按钮光线与真按钮同步（QA 338）：克隆已渲染时改类
// 即过渡，与真按钮同拍。光线由 is-dark 类驱动（CSS 过渡）；形状由 JS
// 循环逐帧写 d 属性同步（见 thShapeSet），不走类。新开一轮时克隆刚建好、
// 由 requestTheme 另行处理（盖上克隆已是终态不动、揭开拨回旧态不翻回）。
function syncVeilThemeBtn() {
  if (!Veil.overlay) return;
  const real = $("tb-theme");
  const clone = Veil.overlay.querySelector("#tb-theme");
  if (real && clone) clone.classList.toggle("is-dark", real.classList.contains("is-dark"));
}
// 揭纱克隆层里的主题按钮光线逐帧与真按钮同步（QA 338 同步版）：光线由 CSS
// 过渡驱动，真按钮中途反转时克隆光线若只靠 is-dark 类会停在终态（已收），
// 与真按钮（还在收）在纱边处错位——反转@900ms 实测右光线差 0.5。故揭纱
// 进行中每帧把真按钮每条光线的当前 opacity/scale 原样抄到克隆（inline
// 样式 + 关过渡，克隆即真按钮的镜像）；纱一收尾克隆即丢弃，inline 样式
// 无残留。只读 opacity/transform（合成器属性），不读 scrollTop，不触发
// 强制布局（QA 329）。
const TH_RAY_NAMES = ["r-top", "r-top-left", "r-top-right", "r-left", "r-right"];
function syncVeilThemeRays() {
  if (!Veil.overlay) return;
  const real = $("tb-theme");
  const clone = Veil.overlay.querySelector("#tb-theme");
  if (!real || !clone) return;
  for (const n of TH_RAY_NAMES) {
    const r = real.querySelector(".th-ray." + n);
    const c = clone.querySelector(".th-ray." + n);
    if (!r || !c) continue;
    const cs = getComputedStyle(r);
    let sc = 1;
    const m = (cs.transform || "").match(/matrix\(([^)]+)\)/);
    if (m) { const v = m[1].split(",").map(Number); sc = Math.hypot(v[0], v[1]); }
    c.style.transition = "none";
    c.style.opacity = cs.opacity;
    c.style.transform = "scale(" + sc.toFixed(3) + ")";
  }
}
// ---------- 主题按钮图标视觉质心补偿（QA 364） ----------
// 太阳（带光线）与月亮（无光线）的视觉质心差约 1.06px：光线收放贡献
// 约 0.92px、形状形变贡献约 0.14px。形变/收放期间质心上下漂移约 1px
// （T490 150% 缩放下约 1.6 设备像素），即用户报的“点击那一刻上下浮动”。
// 气泡、整窗、滚动条实测均为 0.00，浮动的是按钮图标本身。
// 修法：切换开始时钉住图标可见质心，动画逐帧按各部件实测不透明度与
// 包围盒算出质心漂移，反向 translateY 补回，使质心全程钉在原位。
// 只动图标 SVG 的 transform（合成器属性），不触发布局；克隆按钮同步写。
// 权重按描边长度近似：形状 22（圆周）、光线各 2、地平线 16。
// 光线/地平线中心固定（缩放绕自身中心，中心不动），首次用时缓存；
// 形状中心随形变逐帧算（ThShape.cur 的 32 点包围盒），不读布局——
// 读包围盒会强制同步布局，揭纱逐帧读是 QA 329 类尖峰的成因。
// 读数只涉按钮 SVG 小子树（光线不透明度 5 次 getComputedStyle，与
// syncVeilThemeRays 同量级），不读 scrollTop。
let ThSvgTop = null, ThSvgH = null; // 图标 SVG 自然顶缘与高（视口坐标，首次用时缓存）
function thShapeCenterY() {
  // 形状包围盒中心 y（自然值，视口坐标）：ThShape.cur 32 点在 SVG
  // 坐标系（0–24），按 SVG 视口位置换算。SVG 位置固定，顶缘/高只读一回。
  const pts = ThShape.cur;
  if (!pts || pts.length < 2) return null;
  if (ThSvgTop === null) {
    const b = $("tb-theme");
    const svg = b && b.querySelector("svg");
    if (!svg) return null;
    const r = svg.getBoundingClientRect();
    ThSvgTop = r.top - ThCentroidCur;
    ThSvgH = r.height;
  }
  let mn = Infinity, mx = -Infinity;
  for (const pt of pts) { if (pt[1] < mn) mn = pt[1]; if (pt[1] > mx) mx = pt[1]; }
  if (!isFinite(mn) || !isFinite(mx)) return null;
  return ThSvgTop + ((mn + mx) / 2 / 24) * ThSvgH;
}
const TH_CENTROID_PARTS = [
  { sel: ".th-shape", w: 22, dyn: false, cy: null },
  { sel: ".th-ray.r-top", w: 2, dyn: true, cy: null },
  { sel: ".th-ray.r-top-left", w: 2, dyn: true, cy: null },
  { sel: ".th-ray.r-top-right", w: 2, dyn: true, cy: null },
  { sel: ".th-ray.r-left", w: 2, dyn: true, cy: null },
  { sel: ".th-ray.r-right", w: 2, dyn: true, cy: null },
  { sel: ".th-horizon", w: 16, dyn: false, cy: null },
];
let ThCentroidAnchor = null; // 本轮钉住的可见质心 y（视口坐标）
let ThCentroidCur = 0;       // 当前已施加的补偿 translateY（px）
function thCentroidParts() {
  const b = $("tb-theme");
  if (!b) return null;
  const out = [];
  for (const p of TH_CENTROID_PARTS) {
    const el = b.querySelector(p.sel);
    if (!el) continue;
    // 光线不透明度走 CSS 过渡，逐帧读；形状/地平线恒为 1，不读。
    const op = p.dyn ? parseFloat(getComputedStyle(el).opacity) : 1;
    if (op <= 0) continue;
    let cy;
    if (p.sel === ".th-shape") {
      // 形状中心随形变逐帧算（ThShape.cur 包围盒）；取不到时回退到读包围盒。
      cy = thShapeCenterY();
      if (cy === null) {
        const r = el.getBoundingClientRect();
        cy = r.top + r.height / 2 - ThCentroidCur;
      }
    } else {
      if (p.cy === null) {
        const r = el.getBoundingClientRect();
        p.cy = r.top + r.height / 2 - ThCentroidCur;
      }
      cy = p.cy;
    }
    out.push({ cy, w: p.w * op });
  }
  return out;
}
function thCentroidVisible() {
  // 当前可见质心 y（已含补偿）；自然质心 = 可见质心 − 当前补偿。
  const parts = thCentroidParts();
  if (!parts) return null;
  let sy = 0, sw = 0;
  for (const p of parts) { sy += p.cy * p.w; sw += p.w; }
  if (sw <= 0) return null;
  return sy / sw + ThCentroidCur;
}
function thCentroidBegin() {
  // 切换开始时钉住当前可见质心。
  ThCentroidAnchor = thCentroidVisible();
}
function thCentroidSync() {
  // 按自然质心与锚点的差反向补偿；真按钮与克隆按钮同步写。
  // 锚点未钉时（如系统翻色直接调 paintThemeBtn）就地钉住当前值。
  if (ThCentroidAnchor === null) { ThCentroidAnchor = thCentroidVisible(); return; }
  const vis = thCentroidVisible();
  if (vis === null) return;
  let want = ThCentroidAnchor - (vis - ThCentroidCur);
  if (Math.abs(want) < 0.005) want = 0; // 回零吸附：浮点余量不留 translateY(0.00px)
  if (Math.abs(want - ThCentroidCur) < 0.005) return;
  ThCentroidCur = want;
  const t = want ? `translateY(${want.toFixed(2)}px)` : "";
  const b = $("tb-theme");
  if (b) { const svg = b.querySelector("svg"); if (svg) svg.style.transform = t; }
  if (Veil.overlay) {
    const cb = Veil.overlay.querySelector("#tb-theme");
    if (cb) { const svg = cb.querySelector("svg"); if (svg) svg.style.transform = t; }
  }
}
// 系统翻色监听（QA 334）：偏好为 system 时系统翻色只走 CSS @media，JS
// 不知情，按钮图标会 stale。监听只重绘按钮图标，不触发揭纱、不碰偏好。
const sysThemeMM = window.matchMedia("(prefers-color-scheme: dark)");
if (sysThemeMM && typeof sysThemeMM.addEventListener === "function") {
  sysThemeMM.addEventListener("change", () => {
    if (themePref() === "system") { thCentroidBegin(); paintThemeBtn("system"); }
  });
}
// 只翻 DOM 主题色（不碰偏好、不碰 seg 高亮）。翻色当帧压住全部过渡、
// 两帧后摘类（QA 320 的做法），翻色落在同一帧。代际号防旧的摘除回调
// 抢在新一次翻色绘制前把类摘掉（揭纱收尾紧接着又点主题时会出现）。
// instant=false：只翻 data-theme，不挂 theme-instant。揭开新开时真界面
// 全程盖在纱下才翻色，应用内过渡最长 0.3s、1.2s 揭开完成前早已落定，
// 压制无意义；挂类又摘类会在动画中途脏掉 5076 个元素样式，下一次读
// scrollTop 时强制全量重算（QA 329 trace：+267ms 尖峰的直接成因），
// 故直接跳过。中途倒放仍用默认压制——纱已半开，翻色在已揭示角可见。
let themeInstantGen = 0;
function setThemeMode(mode, instant = true) {
  const root = document.documentElement;
  if (!instant) {
    if (mode === "system") root.removeAttribute("data-theme");
    else root.setAttribute("data-theme", mode);
    return;
  }
  root.classList.add("theme-instant");
  if (mode === "system") root.removeAttribute("data-theme");
  else root.setAttribute("data-theme", mode);
  const gen = ++themeInstantGen;
  requestAnimationFrame(() => requestAnimationFrame(() => {
    if (gen === themeInstantGen) root.classList.remove("theme-instant");
  }));
}
// QA 370：写克隆 scrollTop 后读回真值再补偿（取代 QA 361/QA 369 的模型补偿）。
// QA 361 假设 scrollTop 只认整数 CSS px（存入 = Math.round(want)），QA 369
// 在此假设上把 err 吸附到 DPR 网格；用户日志证伪了该假设：T490 的 WebView2
// 把 scrollTop 存成整数设备像素——克隆读回 10384.6669921875，精确等于
// float32(Math.round(10384.3337×1.5)/1.5)。后果是符号反、幅度大两倍
// （该位置需要 +0.33，代码施加 -0.67，净位移 -1.00 CSS px），v1.3.6 在该
// 位置比 v1.3.5 差约 1.5 倍。rig 的 Chromium（同版本 159）读回 Math.round，
// 与 T490 相反——任何“浏览器怎么量化”的假设都不安全。
// 修法：设完 scrollTop 立即读回 stored，ty = stored - want。实测而非假设，
// 几何位移精确为 0，与量化模型无关，任何平台都正确（rig 上 Part 2 变体 C
// 测得 +0.004，见 hidden_files/qa370/analysis.md §5）。
// QA 329 红线：读回应只在 (element, want) 首次出现时做一次并缓存
// （__veilTyCache，WeakMap，克隆随遮罩卸载自动失效），动画帧内走缓存；
// want 变化时（揭纱中滚动、内容变化）缓存失效，重新读回一次（一次性读，
// 非逐帧）。translateY 是合成器属性，不触发布局。
// 死区 0.01px：读回值有 float32 噪声（rig 测得 ≤0.004），低于 0.01 即视
// 为零、清空 transform——残留 <0.01 CSS px 不可见。
const __veilTyCache = new WeakMap(); // 克隆元素 -> { want, ty, stored }（读回补偿缓存）
function veilSetScrollTop(d, want) {
  d.scrollTop = want;
  let hit = __veilTyCache.get(d);
  let ty, stored;
  if (hit && hit.want === want) {
    // 缓存命中：动画帧内不读布局，直接用上次读回算出的补偿。
    ty = hit.ty; stored = hit.stored;
  } else {
    // 首次 / want 变化时读回一次（一次性读，非逐帧；QA 329 不回归）。
    stored = d.scrollTop;
    ty = stored - want;
    __veilTyCache.set(d, { want, ty, stored });
  }
  const t = Math.abs(ty) < 0.01 ? "" : `translateY(${ty.toFixed(2)}px)`;
  if (d.style.transform !== t) d.style.transform = t;
}
// 单节点状态同步：滚动位置 + 表单实时值 + 禁用态。cloneNode 只抄属性，
// 输入框里打的字、开关的勾选、禁用的按钮须另抄，否则克隆层与真界面错位。
// 滚动位置只按缓存写，绝不读真节点也不读克隆：读 scrollTop 会在样式脏
// 时强制同步布局重算（QA 329 trace：揭开中途 theme-instant 摘类后的一
// 读拖出 UpdateLayoutTree 78–105ms / 5076 元素 + Layout 15–21ms；建遮
// 罩时的一读拖出 36–53ms / 2158 元素）。缓存由建遮罩时（布局干净）与
// veilTrackEvent（事件时刻）维护；克隆层 inert、只由这里写，写同值是
// 空操作、无须先读比对。
function veilSyncNode(s, d) {
  const c = Veil.scrollCache ? Veil.scrollCache.get(s) : null;
  // QA 357：克隆滚动位置按锚点 delta 平移（见 veilScrollDelta），不是直抄
  // 真 scrollTop——真列表被跳过的行按占位（.msg-row 72px / .list-item 57px）
  // 计入 scrollHeight，克隆行按真高渲染，两边 scrollHeight 不同，同一数值
  // 对应不同的内容窗口。delta 在建遮罩时算好，逐帧只做减法、不读布局。
  const delta = Veil.scrollDelta ? (Veil.scrollDelta.get(s) || 0) : 0;
  if (c) {
    veilSetScrollTop(d, c.top - delta);
    d.scrollLeft = c.left;
  } else {
    // 防御分支：无缓存时读一次并记入缓存，之后不再读。
    const top = s.scrollTop, left = s.scrollLeft;
    if (Veil.scrollCache) Veil.scrollCache.set(s, { top, left });
    veilSetScrollTop(d, top - delta);
    d.scrollLeft = left;
  }
  if (s.tagName === "INPUT" || s.tagName === "TEXTAREA") {
    // file input 的 value 只读，设值会抛错，直接跳过（应用里目前无此元素，防御用）
    if (s.type !== "file") d.value = s.value;
    if (s.type === "checkbox" || s.type === "radio") d.checked = s.checked;
  } else if (s.tagName === "SELECT") {
    if (s.multiple) {
      for (let j = 0; j < s.options.length; j++)
        if (d.options[j]) d.options[j].selected = s.options[j].selected;
    } else d.selectedIndex = s.selectedIndex;
  }
  if ("disabled" in s) d.disabled = s.disabled;
}
// QA 357：克隆滚动锚点映射——真列表 scrollTop 不能直抄给克隆。真列表被跳过
// 的行按 contain-intrinsic-size 占位（.msg-row 72px / .list-item 57px）计入
// scrollHeight，克隆行是全新节点、按真高渲染（.msg-row 另有 QA 350 的
// content-visibility: visible），两边 scrollHeight 不同（短消息真高约 63px，
// 每行差 9px，百来行累积差可达一屏）；同一 scrollTop 数值在克隆坐标系里对
// 应更靠后的内容窗口，上滑读历史时克隆窗口往后错 5 行以上、历史越长错得
// 越多（用户报“10 个气泡以上”“大概一屏”）。贴底时两边各自钳制到最大值、
// 窗口恰好重合，所以跟随最新时看不出。修法：建遮罩时（布局干净，只读这
// 一回）以首个可见子元素为锚点，把真窗口按内容映射到克隆——克隆 scrollTop
// = 克隆锚行内容偏移 - 真锚行视口内偏移；返回 delta = 真 scrollTop - 克隆
// scrollTop，逐帧同步时用 delta 平移（纯算术，不读布局，QA 329 不回归）。
// 两边 scrollHeight 相等时 delta 为 0、沿用直抄。锚点找不到（空列表）也
// 回 0。注意：delta 在建遮罩时算好，动画期间若真列表内容高度变化（新消息
// 到达、图片迟加载定型），delta 会轻微过时——浏览器对 scrollTop 的上下限
// 钳制兜底（顶/底两端仍对齐），比直抄的整屏错位严格更优。
// QA 371：设备网格垫高量（纯量算）——让 want 落在设备像素整数上。
// r = (ceil(want0*dpr) - want0*dpr) / dpr，恒 ≥0，可直接当克隆 padding-top
// 加量；want 已在设备网格上时 r=0。1e-6 容差盖浮点噪声（真分数最小约
// 1/64=0.0156，远大于容差）；r ≤0.001 视为 0（低于 LayoutUnit 1/64px）。
function veilDeviceGridPad(want0, dpr) {
  if (!(dpr > 0) || !isFinite(want0)) return 0;
  const wDev = want0 * dpr;
  const r = (Math.ceil(wDev - 1e-6) - wDev) / dpr;
  return (r > 0.001) ? r : 0;
}
// QA 371：克隆垫高对齐——把克隆 padding-top 加 r，调用方把 delta 调成
// delta−r：垫高使克隆内容下移 r，同步多滚 r，二者抵消，锚点与可见行位置
// 不变；want 新值 want0+r 在设备网格上，T490 读回 stored=want，QA 370
// 补偿 ty=0。返回实际垫高量（0 表示无需垫）。建遮罩时调用一次（布局
// 读只在建遮罩时发生，逐帧不读，QA 329 不回归）；克隆随遮罩丢弃，无需恢复。
function veilPadCloneToGrid(s, d, delta) {
  const c = Veil.scrollCache ? Veil.scrollCache.get(s) : null;
  const want0 = (c ? c.top : s.scrollTop) - delta;
  const r = veilDeviceGridPad(want0, window.devicePixelRatio || 1);
  if (r > 0) {
    const curPad = parseFloat(getComputedStyle(d).paddingTop) || 0;
    d.style.paddingTop = (curPad + r) + "px";
  }
  return r;
}
function veilScrollDelta(s, d) {
  if (!(s instanceof Element) || s.scrollHeight <= s.clientHeight) return 0;
  if (d.scrollHeight === s.scrollHeight) return 0;
  const sr = s.getBoundingClientRect();
  const dr = d.getBoundingClientRect();
  let anchor = null, anchorTop = 0;
  for (const child of s.children) {
    const r = child.getBoundingClientRect();
    if (r.height <= 0) continue;
    if (r.bottom > sr.top + 1) { anchor = child; anchorTop = r.top; break; }
  }
  if (!anchor) return 0;
  // 克隆是 faithful 拷贝，子元素顺序一致，按下标找同一锚点最稳妥
  // （data-mid 只在 .msg-row 上有，日期分隔等节点没有）。
  const idx = Array.prototype.indexOf.call(s.children, anchor);
  const dAnchor = d.children[idx] || null;
  if (!dAnchor) return 0;
  const dAnchorTop = dAnchor.getBoundingClientRect().top;
  const wantCloneTop = (dAnchorTop - dr.top + d.scrollTop) - (anchorTop - sr.top);
  return s.scrollTop - wantCloneTop;
}
// 克隆整窗（标题栏 + 应用区）并强制深色。id 全部保留：全应用的布局
// 规则大半是 id 选择器（#nav 宽 64px、#main flex:1、#aside 绝对定位…），
// 去 id 后克隆层按内容重排、与真界面错位（实测 #app 撑到 3390px、导航
// 只剩 38px）。1.2 秒内重 id 无害：$ 助手是 getElementById、遮罩挂在
// body 最后所以永远先命中真节点；querySelector(All) 的 #id 后代选择器
// 最多把克隆节点也算进去（日期栏按日期去重、主题高亮双份切换，结果
// 不变）；克隆不带监听器、遮罩本身 pointer-events:none，点按直达真界面。
function veilBuildOverlay() {
  // 先收集活集并在布局干净时读滚动位置：读 scrollTop 会在样式/布局脏时
  // 强制同步计算，克隆挂上后布局已脏，挂后再读会把一次全量重算拖进点击
  // 任务（QA 329 trace：36–53ms / 2158 元素）。只读这一回、记入缓存；
  // 挂载后只按缓存写克隆，不再读（见 veilSyncNode）。
  Veil.live = veilCollectLive();
  Veil.scrollCache = new Map();
  for (const s of Veil.live) Veil.scrollCache.set(s, { top: s.scrollTop, left: s.scrollLeft });
  const wrap = document.createElement("div");
  wrap.id = "veil-overlay";
  wrap.setAttribute("data-theme", "dark"); // 深色变量走 [data-theme="dark"]，克隆层同样生效
  // inert：克隆层里的控件不可聚焦，揭纱期间按 Tab 不会把焦点移进无监听的克隆节点
  wrap.setAttribute("inert", "");
  for (const id of ["titlebar", "app"]) {
    const src = document.getElementById(id);
    if (!src) continue;
    wrap.appendChild(src.cloneNode(true));
  }
  document.body.appendChild(wrap);
  // 先挂到文档再抄状态（未挂载时 scrollTop 写不进去）；与裁剪同一任务
  // 内完成，下一帧绘制前已就位，不闪。只给活集建源→克隆映射（QA 327
  // 终版，按路径找）：旧版全量遍历 28666 对 + 建 Map 约 55ms，是建遮
  // 罩的最贵一段；活集通常几十个，映射成本约 1ms。
  Veil.pairMap = new Map();
  for (const s of Veil.live) {
    const d = veilCloneOf(wrap, s);
    if (d) Veil.pairMap.set(s, d);
  }
  // QA 357：先算滚动锚点 delta 再首次同步——veilSyncNode 写克隆 scrollTop
  // 时用 delta 平移，否则首帧克隆窗口就是错的。
  Veil.scrollDelta = new Map();
  // QA 371：垫高量只用于本轮遮罩的构建日志；delta 存的是调后值（delta−r）。
  const padMap = new Map();
  for (const s of Veil.live) {
    const d = Veil.pairMap.get(s);
    if (!d) continue;
    const delta = veilScrollDelta(s, d);
    if (!delta) continue;
    const r = veilPadCloneToGrid(s, d, delta);
    if (r > 0) padMap.set(s, r);
    Veil.scrollDelta.set(s, delta - r);
  }
  // QA 357：浮钮真/克隆配对（回到底部 / 回到回复 / AI 回到最新），逐帧
  // 同步显隐，见 veilSyncLive。
  Veil.btnPairs = [];
  for (const id of ['btn-bottom', 'back-to-reply', 'btn-ai-bottom']) {
    const real = document.getElementById(id);
    if (!real) continue;
    const clone = veilCloneOf(wrap, real);
    if (clone) Veil.btnPairs.push([real, clone]);
  }
  veilSyncLive();
  return wrap;
}
function veilSetClip(q) {
  Veil.q = q;
  if (Veil.overlay) Veil.overlay.style.clipPath = `polygon(0 0, ${200 * q}% 0, 0 ${200 * q}%)`;
}
// 像素快照揭纱裁剪（v1.3.11 / v1.4.0）：快照承载初始主题 1:1 真实帧缓冲，
// 底层真实 DOM 已翻到对端主题；snapSide 固定标记快照占据哪一侧：
// - snapSide === "cover"（快照为浅色、真 DOM 为深色）：快照始终占右下补集；
//   q=0 满屏浅色，q=1 零面积全露深色。
// - snapSide === "uncover"（快照为深色、真 DOM 为浅色）：快照始终占左上；
//   q=1 满屏深色，q=0 零面积全露浅色。
// 中途任意次打断反向都直接复用同一张快照、只调整 q 的运动方向与速度，0ms 响应、零重抓卡顿。
function veilSnapshotClip(q) {
  Veil.q = q;
  const layer = Veil.snapshot;
  if (!layer) return;
  const p = Math.max(0, Math.min(200, 200 * q));
  const side = Veil.snapSide || Veil.dir;
  if (side === "cover") {
    if (p <= 0) {
      layer.style.clipPath = "none";
    } else if (p <= 100) {
      layer.style.clipPath = `polygon(${p}% 0%, 100% 0%, 100% 100%, 0% 100%, 0% ${p}%)`;
    } else {
      const r = p - 100;
      layer.style.clipPath = `polygon(100% ${r}%, 100% 100%, ${r}% 100%)`;
    }
  } else {
    if (p >= 200) {
      layer.style.clipPath = "none";
    } else if (p <= 100) {
      layer.style.clipPath = `polygon(0% 0%, ${p}% 0%, 0% ${p}%)`;
    } else {
      const r = p - 100;
      layer.style.clipPath = `polygon(0% 0%, 100% 0%, 100% ${r}%, ${r}% 100%, 0% 100%)`;
    }
  }
}
function veilCleanupSnapshot() {
  if (Veil.finishRaf) { cancelAnimationFrame(Veil.finishRaf); Veil.finishRaf = null; }
  Veil.snapFinishing = false;
  if (Veil.snapshot) { Veil.snapshot.remove(); Veil.snapshot = null; }
  Veil.snapImg = null;
  Veil.snapSide = null;
  Veil.snapTheme = null;
  Veil.v = 0;
  if (Veil.snapUrl) { URL.revokeObjectURL(Veil.snapUrl); Veil.snapUrl = null; }
}
// 异步捕获整窗 PNG 并完成解码，确保挂载快照前位图已 100% 就绪（零闪烁）。
async function veilCaptureDecodedImg() {
  const raw = await invoke("capture_window_snapshot");
  let bytes = null;
  if (raw instanceof ArrayBuffer) bytes = new Uint8Array(raw);
  else if (ArrayBuffer.isView(raw)) bytes = new Uint8Array(raw.buffer, raw.byteOffset, raw.byteLength);
  else if (Array.isArray(raw)) bytes = Uint8Array.from(raw);
  if (!bytes || bytes.byteLength < 24) throw new Error("empty snapshot payload");
  const url = URL.createObjectURL(new Blob([bytes], { type: "image/png" }));
  const img = new Image();
  img.alt = "";
  img.src = url;
  try {
    await img.decode();
  } catch (e) {
    URL.revokeObjectURL(url);
    throw e;
  }
  if (!(img.naturalWidth > 0 && img.naturalHeight > 0)) {
    URL.revokeObjectURL(url);
    throw new Error("decoded snapshot has zero dimensions");
  }
  const dpr = window.devicePixelRatio || 1;
  img.style.width = (img.naturalWidth / dpr) + "px";
  img.style.height = (img.naturalHeight / dpr) + "px";
  return { img, url, bytes: bytes.byteLength, w: img.naturalWidth, h: img.naturalHeight };
}
function veilMountSnapshot(cap) {
  const layer = document.createElement("div");
  layer.id = "veil-snapshot";
  layer.appendChild(cap.img);
  document.body.appendChild(layer);
  Veil.snapshot = layer;
  Veil.snapImg = cap.img;
  Veil.snapUrl = cap.url;
  return layer;
}
function veilSyncThemeAttr(mode) {
  if (mode === "system") document.documentElement.removeAttribute("data-theme");
  else if (mode === "light" || mode === "dark") document.documentElement.setAttribute("data-theme", mode);
}
function veilAnimate() {
  if (Veil.raf) cancelAnimationFrame(Veil.raf);
  const from = Veil.q;
  const to = Veil.dir === "cover" ? 1 : 0;
  const dist = Math.abs(to - from);
  // 全程从静止出发仍保持 1.2s 原版标志曲线（m0=0 时三次 Hermite 严格退化为 veilCurve）；
  // 中途打断按剩余路程比例缩短时长并承接实时速度 Veil.v，实现 C¹ 连续平滑折返。
  const isFreshFull = dist >= 0.999 && Math.abs(Veil.v) < 1e-5;
  const dur = isFreshFull
    ? VEIL_DUR_MS
    : Math.max(320, Math.min(VEIL_DUR_MS, VEIL_DUR_MS * Math.pow(Math.max(dist, 0.02), 0.65)));
  const m0 = isFreshFull ? 0 : Math.max(-0.65, Math.min(0.65, Veil.v * dur));
  const t0 = performance.now();
  const step = (now) => {
    const u = Math.max(0, Math.min(1, (now - t0) / dur));
    const u2 = u * u, u3 = u2 * u;
    const qRaw = (2 * u3 - 3 * u2 + 1) * from + (u3 - 2 * u2 + u) * m0 + (-2 * u3 + 3 * u2) * to;
    const q = Math.max(0, Math.min(1, qRaw));
    if (u >= 1 || q !== qRaw) {
      Veil.v = 0;
    } else {
      const dqdu = 6 * u * (1 - u) * (to - from) + (3 * u2 - 4 * u + 1) * m0;
      Veil.v = dqdu / dur;
    }
    if (Veil.snapshot) {
      thCentroidSync(); // QA 364：真按钮图标质心补偿，斜边扫过露出时钉在原位
      veilSnapshotClip(q);
    } else {
      // 揭纱期间真界面滚动/操作了，克隆层逐帧跟上，否则收尾揭示时跳变；
      // 只抄活集（QA 327），没动过的节点不碰。
      if (Veil.overlay && Veil.live) veilSyncLive();
      syncVeilThemeRays(); // 克隆光线逐帧镜像真按钮（QA 338 同步版，中途反转纱边不错位）
      thCentroidSync(); // QA 364：图标质心逐帧补偿，钉在点击时的位置
      veilSetClip(q);
    }
    if (u < 1) { Veil.raf = requestAnimationFrame(step); return; }
    Veil.raf = null;
    Veil.v = 0;
    veilFinish();
  };
  Veil.raf = requestAnimationFrame(step);
}
function veilFinish() {
  if (Veil.snapshot) {
    const finalMode = Veil.target;
    const finalDir = Veil.dir;
    // ① 正常完成（目标与底层真 DOM 一致）：快照面积已归零，直接卸载（dy = 0）。
    // ② 中途反向退回原主题（目标 === 快照主题 ≠ 底层真 DOM）：此刻快照已重新铺满全屏
    //    （clipPath: none），先在快照遮盖下把底层真 DOM 翻回原主题，等下一帧真 DOM
    //    绘制完毕再卸载快照，全程零闪烁、dy = 0。
    if (finalMode && effTheme(finalMode) !== domTheme()) {
      setThemeMode(finalMode, true);
      Veil.snapFinishing = true;
      const gen = Veil.snapGen;
      if (Veil.finishRaf) cancelAnimationFrame(Veil.finishRaf);
      Veil.finishRaf = requestAnimationFrame(() => {
        Veil.finishRaf = null;
        if (gen !== Veil.snapGen || !Veil.snapFinishing) return;
        Veil.snapFinishing = false;
        if (Veil.target) veilSyncThemeAttr(Veil.target);
        veilCleanupSnapshot();
        if (Veil.target) localStorage.setItem("bl-theme", Veil.target);
        Veil.dir = null; Veil.target = null; Veil.pendingTarget = null;
      });
      return;
    }
    if (finalMode) veilSyncThemeAttr(finalMode);
    veilCleanupSnapshot();
    if (finalMode) localStorage.setItem("bl-theme", finalMode);
    Veil.dir = null; Veil.target = null; Veil.pendingTarget = null;
    return;
  }
  // 盖上：纱盖满后真界面再翻深色（盖住的瞬间翻，看不见跳变），翻色当帧
  // 压住过渡、两帧后恢复；揭开：真界面早已在动画开始时翻浅色。
  // 揭开收尾目标若是“跟随系统”，把 data-theme 摘掉跟系统走（翻色时挂的
  // 是 light，属性残留会让下次跟系统失效；此时系统必是浅色，摘了不变色、
  // 不触发过渡）；若是 light，把 data-theme 写回 light——中途 system 改
  // light 时揭开开始已摘了属性，收尾不写回会一直跟系统走（F8，Flash 重
  // 审发现）。写同色属性不变色、不触发过渡，不挂 theme-instant。收尾不
  // 再同步摘 theme-instant：翻色时已排了两帧后摘，同步摘会让类活不到
  // 绘制、翻色失去压制（F2）。
  if (Veil.dir === "cover") { setThemeMode(Veil.target); }
  else if (Veil.target === "system") document.documentElement.removeAttribute("data-theme");
  else if (Veil.target === "light") document.documentElement.setAttribute("data-theme", "light");
  if (Veil.overlay) { Veil.overlay.remove(); Veil.overlay = null; }
  Veil.pairMap = null; Veil.live = null; Veil.scrollCache = null; Veil.scrollDelta = null; Veil.btnPairs = null;
  if (Veil.target) localStorage.setItem("bl-theme", Veil.target);
  Veil.dir = null; Veil.target = null; Veil.pendingTarget = null; Veil.v = 0;
}
// 窗口尺寸在捕获解码期或快照扫掠期变化时立即安全落定，避免旧尺寸位图与新视口错位。
window.addEventListener("resize", () => {
  if (Veil.snapPending) {
    Veil.snapGen++;
    const finalMode = Veil.snapQueued || Veil.pendingTarget;
    Veil.snapPending = false;
    Veil.pendingTarget = null;
    Veil.snapQueued = null;
    if (finalMode) {
      thCentroidBegin();
      paintThemeSeg(finalMode);
      paintThemeBtn(finalMode);
      applyTheme(finalMode);
      localStorage.setItem("bl-theme", finalMode);
    }
    return;
  }
  if (!Veil.snapshot) return;
  if (Veil.raf) { cancelAnimationFrame(Veil.raf); Veil.raf = null; }
  Veil.snapGen++;
  const finalMode = Veil.target;
  if (finalMode) {
    if (effTheme(finalMode) !== domTheme()) setThemeMode(finalMode, true);
    else veilSyncThemeAttr(finalMode);
    localStorage.setItem("bl-theme", finalMode);
  }
  veilCleanupSnapshot();
  Veil.dir = null; Veil.target = null; Veil.pendingTarget = null;
});
// 像素快照主路径（Windows）：捕获旧主题真实像素 → decode → 盖快照并翻真 DOM → 1.2s 对角扫掠。
// 任何捕获/解码失败（或非 Windows）自动回落 requestThemeClone，永不阻断切换。
async function veilSnapshotStart(mode) {
  Veil.snapPending = true;
  Veil.pendingTarget = mode;
  const gen = ++Veil.snapGen;
  const tCap0 = performance.now();
  let cap;
  try {
    cap = await veilCaptureDecodedImg();
  } catch (e) {
    if (gen !== Veil.snapGen) return;
    Veil.snapPending = false;
    Veil.pendingTarget = null;
    const fallbackMode = Veil.snapQueued || mode;
    Veil.snapQueued = null;
    const msg = String((e && e.message) || e);
    if (msg.includes("only supported on Windows")) Veil.snapUnsupported = true;
    requestThemeClone(fallbackMode);
    return;
  }
  if (gen !== Veil.snapGen) { URL.revokeObjectURL(cap.url); return; }
  const capMs = performance.now() - tCap0;
  Veil.snapPending = false;
  Veil.pendingTarget = null;
  const effectiveMode = Veil.snapQueued || mode;
  Veil.snapQueued = null;
  const target = effTheme(effectiveMode);
  const startTheme = domTheme();
  const reduced = window.matchMedia("(prefers-reduced-motion: reduce)").matches;
  const dpr = window.devicePixelRatio || 1;
  const sizeMismatch = window.innerWidth > 0 && window.innerHeight > 0 && (
    Math.abs(cap.w / dpr - window.innerWidth) > 3 || Math.abs(cap.h / dpr - window.innerHeight) > 3
  );
  if (target === startTheme || reduced || sizeMismatch) {
    URL.revokeObjectURL(cap.url);
    thCentroidBegin();
    paintThemeSeg(effectiveMode);
    paintThemeBtn(effectiveMode);
    applyTheme(effectiveMode);
    localStorage.setItem("bl-theme", effectiveMode);
    return;
  }
  thCentroidBegin();
  const dir = target === "dark" ? "cover" : "uncover";
  paintThemeSeg(effectiveMode);
  paintThemeBtn(effectiveMode);
  Veil.target = effectiveMode;
  Veil.dir = dir;
  Veil.snapSide = dir;
  Veil.snapTheme = startTheme;
  Veil.v = 0;
  veilMountSnapshot(cap);
  veilSnapshotClip(dir === "cover" ? 0 : 1);
  setThemeMode(effectiveMode, true);
  veilAnimate();
}
// 快照扫掠进行中再点（v1.4.0 零重抓版）：
// 快照承载初始主题、底层真实 DOM 承载对端主题，任意时刻两套完整画面都已就位；
// 中途反向无需再调 CapturePreview，0ms 直接反转目标并由 C¹ Hermite 曲线承接实时速度平滑折返。
function veilSnapshotRetarget(mode) {
  const target = effTheme(mode);
  if (Veil.snapFinishing) {
    if (Veil.finishRaf) { cancelAnimationFrame(Veil.finishRaf); Veil.finishRaf = null; }
    Veil.snapFinishing = false;
    if (target === Veil.snapTheme) {
      veilSyncThemeAttr(mode);
      veilCleanupSnapshot();
      localStorage.setItem("bl-theme", mode);
      Veil.dir = null; Veil.target = null; Veil.pendingTarget = null;
      return;
    }
    thCentroidBegin();
    paintThemeSeg(mode);
    paintThemeBtn(mode);
    Veil.target = mode;
    Veil.dir = target === "dark" ? "cover" : "uncover";
    Veil.v = 0;
    setThemeMode(mode, true);
    veilSnapshotClip(Veil.dir === "cover" ? 0 : 1);
    veilAnimate();
    return;
  }
  if (Veil.target && target === effTheme(Veil.target)) {
    Veil.target = mode;
    paintThemeSeg(mode);
    paintThemeBtn(mode);
    return;
  }
  thCentroidBegin();
  paintThemeSeg(mode);
  paintThemeBtn(mode);
  Veil.target = mode;
  Veil.dir = target === "dark" ? "cover" : "uncover";
  veilAnimate();
}
function veilSnapshotGuard(promise, mode) {
  promise.catch((e) => {
    Veil.snapPending = false;
    Veil.pendingTarget = null;
    Veil.snapQueued = null;
    if (Veil.raf) { cancelAnimationFrame(Veil.raf); Veil.raf = null; }
    veilCleanupSnapshot();
    Veil.dir = null; Veil.target = null;
    requestThemeClone(mode);
  });
}
function requestTheme(mode) {
  if (Veil.snapPending) {
    Veil.snapQueued = mode;
    return;
  }
  if (Veil.snapshot) {
    veilSnapshotRetarget(mode);
    return;
  }
  if (Veil.overlay || Veil.raf || Veil.snapUnsupported) {
    requestThemeClone(mode);
    return;
  }
  const target = effTheme(mode);
  const reduced = window.matchMedia("(prefers-reduced-motion: reduce)").matches;
  if (target === domTheme() || reduced) {
    thCentroidBegin();
    paintThemeSeg(mode);
    paintThemeBtn(mode);
    applyTheme(mode);
    localStorage.setItem("bl-theme", mode);
    return;
  }
  veilSnapshotGuard(veilSnapshotStart(mode), mode);
}
function requestThemeClone(mode) {
  // QA 364：切换开始时钉住图标视觉质心；中途点回同一端（提前返回）不重钉。
  if (!(Veil.raf && Veil.target && effTheme(mode) === effTheme(Veil.target))) thCentroidBegin();
  const __qTarget = effTheme(mode);
  paintThemeSeg(mode);
  paintThemeBtn(mode); // 标题栏主题按钮图标同步（QA 334）
  const target = effTheme(mode);
  const reduced = window.matchMedia("(prefers-reduced-motion: reduce)").matches;
  // 进行中的揭纱：中途再点——动画还在跑就从当前位置倒放
  if (Veil.raf) {
    // 又点回同一端：继续播，但目标模式要更新（点“跟随系统”时有效主题
    // 不变、偏好与高亮却已变；收尾存的须是新模式）。
    if (target === effTheme(Veil.target)) { Veil.target = mode; return; }
    Veil.target = mode;
    Veil.dir = target === "dark" ? "cover" : "uncover";
    if (Veil.dir === "uncover") { setThemeMode(mode); } // 揭开：真界面先翻浅色（藏在纱下），翻色当帧压住、两帧后恢复
    veilAnimate();
    return;
  }
  if (target === domTheme() || reduced) {
    applyTheme(mode); // 无变化 / 减弱动效：瞬切并立即保存
    localStorage.setItem("bl-theme", mode);
    return;
  }
  // 新开一轮揭纱
  Veil.target = mode;
  Veil.dir = target === "dark" ? "cover" : "uncover";
  if (!Veil.overlay) Veil.overlay = veilBuildOverlay();
  // QA 338：克隆光线与真按钮在纱边处一致。盖上时克隆建好就是终态（月亮，
  // 光线已收），不用动；揭开时克隆建好是新态（太阳、光线可见），须拨回旧态
  // （月亮、光线收起），光线 0.6 秒内收到 0，与真按钮在纱边（约 580ms）
  // 处一致、无跳变。揭开后克隆在按钮处不再可见，之后光线态无关紧要，
  // 故拨回后不再翻回（double-rAF 2 帧内翻回会打断收光、光线卡在约 1）。
  // 形状由 JS 循环逐帧写 d 属性同步（thShapeSet），不走类。减弱动效不走揭纱，不受影响。
  const cloneThemeBtn = Veil.overlay.querySelector("#tb-theme");
  if (cloneThemeBtn && target !== "dark") cloneThemeBtn.classList.add("is-dark"); // 揭开：克隆拨回旧态
  if (Veil.dir === "uncover") { setThemeMode(mode, false); } // 揭开：真界面先翻浅色（藏在纱下），翻色不压过渡——过渡 0.3s 内落定、揭示在 1.2s 后，压制只会多一次 5076 元素重算（QA 329）
  // 揭开必须从满幅起：Veil.q 初值是 0，用它会零面积空转 1.2 秒（F1 回归）
  veilSetClip(Veil.dir === "cover" ? 0 : 1);
  veilAnimate();
}
document.querySelectorAll("#theme-seg button").forEach((b) =>
  b.addEventListener("click", () => requestTheme(b.dataset.themeSet)));

// ---------- 语言（QA 323）：选项由注册表动态生成，新增语言只需加资源
// 文件并在 index.html 注册一行 <script>；偏好存 localStorage["bl-locale"]，
// 切换后 setLocale 持久化并经 onLocaleChange 全界面重绘。
function paintLocaleSeg() {
  document.querySelectorAll("#locale-seg button").forEach((b) =>
    b.classList.toggle("active", b.dataset.localeSet === I18N.getLocale()));
}
function buildLocaleSeg() {
  const seg = $("locale-seg");
  if (!seg) return;
  seg.innerHTML = "";
  for (const { code, name } of I18N.supported()) {
    const b = document.createElement("button");
    b.type = "button";
    b.dataset.localeSet = code;
    b.textContent = name;
    b.addEventListener("click", () => I18N.setLocale(code));
    seg.appendChild(b);
  }
  paintLocaleSeg();
}

// 语言切换后全界面重绘（QA 323）：静态文案由 setLocale 已回填；
// 这里重绘所有 JS 渲染的动态文案（状态、列表、消息、设置值、弹窗标题）。
async function rerenderAll() {
  I18N.applyStatic(document);
  paintLocaleSeg();
  paintComposerKeyHints();
  applyAside();
  syncOfflineUI();
  refreshBtState();
  updateStepsCard(!!state.lastPeer);
  loadConversations();
  refreshRibbon();
  if (state.view === "chat") loadChatMessages();
  else if (state.view === "ai") { loadAiConversations(); loadAiMessages(); }
  else if (state.view === "tags") loadCategoryList();
  else if (state.view === "favorites") loadFavList();
  else if (state.view === "settings") loadSettings();
  refreshPinBar();
  renderSlicePref();
  renderClipAutoMax();
  renderClipManualMax();
  updateAiState();
  syncTransportSeg();
  loadGatewaySettings();
  loadClipboardSync();
  if (lastStorageStats) paintStorageStats(lastStorageStats);
  paintTitlePinBtn(winPinned);
  paintThemeBtn(themePref()); // 语言切换后主题按钮 title 跟语言走（QA 334）
  try { const w = tbWindow(); if (w) paintMaxBtn(await w.isMaximized()); } catch (_) { /* 忽略 */ }
  if (drawerOpen && drawerColor !== null) openCategoryDrawer(drawerColor);
  if (!$("clear-modal").classList.contains("hidden")) {
    const checked = $("clear-delete-files").checked;
    openClearModal(clearMode);
    $("clear-delete-files").checked = checked;
  }
  if (updPhase === "found" && updFound) presentUpdateFound(updFound.version, updFound.notes, updFound.viaRelay);
  else if (updPhase === "downloaded") updSetStatus(I18N.t("update.newVersionDownloadedWaitingToInstall"));
  else if (updPhase === "downloading") updSetStatus(I18N.t(relayCtx ? "update.updatingViaTheBluetoothRelay" : "update.downloadingTheNewVersion"));
}

// ---------- 软件更新（v2.5.2）：仅手动触发，平时绝不自动联网检查 ----------
// 流程：点「检查更新」→ 查 GitHub 已发布版 latest.json（草稿不会被推送）→
// 已是最新给明确提示；发现新版弹窗（版本号+说明全文渲染）→「立即更新」下载
// （进度条；下载中可取消——插件下载无法中途掐断，取消=放弃，下载完不安装）→
// 下载完成再确认 → 安装并自动重启。签名校验由 updater 插件按公钥执行。
let updHandle = null;   // check() 返回的 Update 对象
let updPhase = "idle";  // idle | found | downloading | downloaded | installing
let updFound = null;    // 最近一次发现的新版（版本+说明+是否中继，供语言切换后重绘更新框）
let updAbandoned = false;
// 中继更新上下文（经蓝牙对端代下安装包）：非空时更新框走中继流程，
// 与直连的 updHandle 互斥。reqId/transferId 用于对账传输事件，
// signature 是查版本时对端回传的签名、收包后验签用。
let relayCtx = null;
// QA 284 直连自取包上下文（安装目录不可写时替代插件下载/安装）：
// 非空时更新框走自取包流程，与 relayCtx、插件 updHandle 互斥。
// version 是插件 check 所示版本，取包后按同快照纪律再核对一次。
let directCtx = null;

/** 更新说明 Markdown 子集 → HTML（v1.0.2 换包修复）：发布说明原文是
 *  Markdown，旧实现用 textContent 原样贴出，# / ** 标记裸显，还被
 *  600 字截断砍掉大半。只支持发布说明实际用到的子集：一级标题（与
 *  更新框标题「发现新版本 vX.Y.Z」重复，整行丢弃）、## 小节标题、
 *  - / * 列表、段落、行内 **粗体** 与 `代码`。先逐行转义再套结构，
 *  原始 HTML 永远进不了 DOM；不支持的语法按纯文字呈现，不引库。 */
function renderReleaseNotes(md) {
  const inline = (t) => esc(t)
    .replace(/\*\*([^*]+)\*\*/g, "<strong>$1</strong>")
    .replace(/`([^`]+)`/g, "<code>$1</code>");
  const out = [];
  let inList = false;
  const closeList = () => { if (inList) { out.push("</ul>"); inList = false; } };
  for (const raw of String(md || "").split(/\r?\n/)) {
    const line = raw.trim();
    if (!line) { closeList(); continue; }
    if (/^#\s/.test(line)) { closeList(); continue; }
    const h = line.match(/^#{2,6}\s+(.*)$/);
    if (h) { closeList(); out.push(`<h4>${inline(h[1])}</h4>`); continue; }
    const li = line.match(/^[-*]\s+(.*)$/);
    if (li) {
      if (!inList) { out.push("<ul>"); inList = true; }
      out.push(`<li>${inline(li[1])}</li>`);
      continue;
    }
    closeList();
    out.push(`<p>${inline(line)}</p>`);
  }
  closeList();
  return out.join("");
}

function updSetStatus(text) { $("update-status").textContent = text; }
function friendlyUpdError(e) {
  const s = String((e && e.message) || e || "");
  // #15 按情况拆分（v2.6.5，用户拍板：不同情况给不同提示，不许再用
  // 一句「或」把两种原因糊在一起）。判定顺序：签名/校验 → 无更新
  // 文件 → 网络。原文由调用方记进运行日志备查。
  // ③ 签名/内容校验失败：更新文件下到了但验不过——单独说清。
  if (/signature|verify|invalid.*(sig|content)|checksum/i.test(s)) {
    return I18N.t("update.theUpdateFileFailedVerificationSoTheUpdateWasCancelledPleaseTry");
  }
  // ② 服务器通了但没有更新文件：当前正式版发布时还没有附带更新
  // 文件（latest.json），检查更新暂时用不了——不是你的网络问题。
  if (/valid release JSON|release JSON|404|not found/i.test(s)) {
    return I18N.t("update.theCurrentReleaseDoesNotIncludeAnUpdateFileYetSoInAppUpdateIs");
  }
  // ① 连不上服务器：只说网络。
  if (/network|error sending request|dns|connect|timed out|timeout|unreachable|offline/i.test(s)) {
    return I18N.t("update.couldNotReachTheUpdateServerCheckYourNetworkAndTryAgain");
  }
  return s.slice(0, 80) || I18N.t("common.unknownError");
}

/** 版本号比较：a 比 b 新返回 true（按点分数字段逐段比，缺段补 0）。 */
function isNewerVersion(a, b) {
  const pa = String(a || "").split(".").map((x) => parseInt(x, 10) || 0);
  const pb = String(b || "").split(".").map((x) => parseInt(x, 10) || 0);
  for (let i = 0; i < Math.max(pa.length, pb.length); i++) {
    const d = (pa[i] || 0) - (pb[i] || 0);
    if (d !== 0) return d > 0;
  }
  return false;
}

/** 直连检查的错误是否属于「连不上服务器」一类（与 friendlyUpdError
 * 的网络类判定同口径）：只有这类失败才有资格转蓝牙中继，其余失败
 * （无更新文件、签名问题等）转中继也没用、照旧提示。 */
function isNetworkUpdError(e) {
  const s = String((e && e.message) || e || "");
  return /network|error sending request|dns|connect|timed out|timeout|unreachable|offline/i.test(s);
}

/** 发现新版后的弹窗呈现（直连/中继共用）：版本号 + 说明全文渲染。
 * viaRelay 时状态行按用户定案只写「正在通过蓝牙通道中继更新」。 */
function presentUpdateFound(version, notes, viaRelay) {
  updPhase = "found";
  updFound = { version: version, notes: notes, viaRelay: viaRelay };
  updAbandoned = false;
  $("update-title").textContent = I18N.t("update.newVersionVFound", { version: version });
  const notesEl = $("update-notes");
  // 说明全文呈现（Markdown 子集渲染，见 renderReleaseNotes），不再截断
  const n = (notes || "").trim();
  if (n) notesEl.innerHTML = renderReleaseNotes(n);
  else notesEl.textContent = I18N.t("update.noReleaseNotesForThisVersion");
  notesEl.scrollTop = 0;
  $("update-progress-wrap").classList.add("hidden");
  $("update-action").textContent = I18N.t("update.updateNow");
  $("update-action").disabled = false;
  $("update-cancel").textContent = I18N.t("common.later");
  $("update-cancel").disabled = false;
  $("update-modal").classList.remove("hidden");
  updSetStatus(viaRelay ? I18N.t("update.updatingViaTheBluetoothRelay") : I18N.t("update.newVersionVFound", { version: version }));
}

/** 直连失败后的中继分流（用户定案）：连着对端且对端支持中继 →
 * 请对端代查；没连对端 → 直接提示；对端太旧 → 如实提示不支持。 */
async function relayCheckFallback() {
  let st = null;
  try { st = await invoke("relay_update_status"); } catch (_) { /* 状态拿不到按未连接处理 */ }
  if (!st || !st.connected) {
    updSetStatus(I18N.t("common.checkFailedPleaseTryAgainLater"));
    showToast(I18N.t("update.failedToCheckForUpdatesNoNetworkAndNoPeerConnectedSoTheUpdate"));
    return;
  }
  if (!st.peer_relay) {
    updSetStatus(I18N.t("common.checkFailedPleaseTryAgainLater"));
    showToast(I18N.t("update.thePeerSVersionIsTooOldAndDoesNotSupportRelayUpdates"));
    return;
  }
  updSetStatus(I18N.t("update.updatingViaTheBluetoothRelay"));
  let info;
  try {
    info = await invoke("relay_update_check");
  } catch (e) {
    updSetStatus(I18N.t("common.checkFailedPleaseTryAgainLater"));
    invoke("log_frontend", { msg: "中继检查更新失败：" + String((e && e.message) || e || "") }).catch(() => {});
    showToast(I18N.t("update.failedToCheckForUpdatesViaRelay") + String((e && e.message) || e || "").slice(0, 80));
    return;
  }
  let cur = "";
  try { cur = await window.__TAURI__.app.getVersion(); } catch (_) { /* 拿不到版本按有新版呈现，不误判已最新 */ }
  if (cur && !isNewerVersion(info.version, cur)) {
    updSetStatus(I18N.t("update.alreadyOnTheLatestVersion"));
    showToast(I18N.t("update.alreadyOnTheLatestVersion"));
    return;
  }
  relayCtx = {
    version: info.version,
    signature: info.signature,
    reqId: null,
    transferId: null,
    path: null,
    abandoned: false,
    pendingEv: null,
  };
  presentUpdateFound(info.version, info.notes, true);
}

/** 中继流程的「立即更新 / 安装并重启」按钮动作（与直连共用一个按钮，
 * 靠 relayCtx 分流）：found → 请对端下载回传（受理后进度与到达由
 * 传输事件推进）；downloaded → 拉起安装包并退出本进程。 */
async function relayUpdateAction() {
  const ctx = relayCtx;
  if (!ctx) return;
  if (updPhase === "found") {
    updPhase = "downloading";
    ctx.abandoned = false;
    $("update-action").disabled = true;
    $("update-cancel").textContent = I18N.t("common.cancel");
    $("update-cancel").disabled = false;
    $("update-progress-wrap").classList.remove("hidden");
    $("update-progress-bar").style.transform = "scaleX(0)";
    $("update-progress-text").textContent = I18N.t("update.updatingViaTheBluetoothRelay2");
    updSetStatus(I18N.t("update.updatingViaTheBluetoothRelay"));
    try {
      // 此调用等对端下完包并开始回传才返回（对端下载慢时这里久等，
      // 界面文案已写明走蓝牙中继，不会让用户误以为卡死）
      const res = await invoke("relay_update_fetch");
      if (relayCtx !== ctx) return;
      ctx.reqId = res.req_id;
      // 对端本次取包实际所据的版本与所示不一致：整个更新取消
      // （包随后到达也会被当无主包清掉，不会装错版本）
      if (res.version && res.version !== ctx.version) {
        relayCtx = null;
        updPhase = "idle";
        $("update-modal").classList.add("hidden");
        updSetStatus(I18N.t("common.checkFailedPleaseTryAgainLater"));
        showToast(I18N.t("update.theVersionFetchedFromThePeerDoesNotMatchTheOneShownTheUpdateWas"));
        return;
      }
      // 验签改用与包同一次快照的签名（防两次请求间发布变化错位）
      if (res.signature) ctx.signature = res.signature;
      // reqId 未知期间积压的最后一个传输事件现在补喂（防串台又不丢尾）
      const pe = ctx.pendingEv;
      ctx.pendingEv = null;
      if (pe && pe.kind === "progress") relayOnProgress(pe.transferId, "update:" + ctx.reqId, pe.received, pe.total);
      if (pe && pe.kind === "state") relayOnState(pe.transferId, "update:" + ctx.reqId, pe.tstate);
    } catch (e) {
      if (relayCtx !== ctx) return;
      updPhase = "found";
      $("update-action").disabled = false;
      $("update-progress-wrap").classList.add("hidden");
      showToast(I18N.t("update.relayDownloadFailed") + String((e && e.message) || e || "").slice(0, 80));
    }
  } else if (updPhase === "downloaded") {
    updPhase = "installing";
    $("update-action").disabled = true;
    $("update-cancel").disabled = true;
    $("update-action").textContent = I18N.t("common.installing");
    try {
      await invoke("install_update_package", { path: ctx.path, signature: ctx.signature, expectedVersion: ctx.version });
      // 成功时本进程随即退出，不会走到这里之后
    } catch (e) {
      updPhase = "downloaded";
      $("update-action").disabled = false;
      $("update-cancel").disabled = false;
      $("update-action").textContent = I18N.t("update.installAndRestart");
      showToast(I18N.t("common.installationFailed") + String((e && e.message) || e || "").slice(0, 80));
    }
  }
}

/** 中继传输进度（传输事件按 update:{reqId} 对账后转发到这里）：
 * 只更新更新框的进度条，不进聊天传输账。reqId 未知（取包调用还没
 * 返回）时只留最后一个事件待补喂——本轮的包不可能在这个窗口里
 * 先到，先到的只会是上一轮残留事件，绝不能喂进本轮更新框。 */
function relayOnProgress(transferId, msgId, received, total) {
  if (!relayCtx || relayCtx.abandoned) return;
  if (!relayCtx.reqId) {
    relayCtx.pendingEv = { kind: "progress", transferId, received, total };
    return;
  }
  if (msgId !== "update:" + relayCtx.reqId) return;
  relayCtx.transferId = transferId;
  if (updPhase !== "downloading") return;
  if (total > 0) {
    const pct = Math.min(100, Math.round((received / total) * 100));
    $("update-progress-bar").style.transform = `scaleX(${pct / 100})`;
    $("update-progress-text").textContent = I18N.t("update.updatingViaTheBluetoothRelay3", { pct: pct });
  }
}

/** 中继传输状态：校验中给文案；失败/被取消回到 found 态可重试。 */
function relayOnState(transferId, msgId, tstate) {
  if (!relayCtx || relayCtx.abandoned) return;
  if (!relayCtx.reqId) {
    relayCtx.pendingEv = { kind: "state", transferId, tstate };
    return;
  }
  if (msgId !== "update:" + relayCtx.reqId) return;
  relayCtx.transferId = transferId;
  if (updPhase !== "downloading") return;
  if (tstate === "verifying") {
    $("update-progress-text").textContent = I18N.t("update.verifyingTheUpdatePackage");
  } else if (tstate === "verify_failed" || tstate === "save_failed" || tstate === "cancelled") {
    updPhase = "found";
    $("update-action").disabled = false;
    $("update-progress-wrap").classList.add("hidden");
    showToast(tstate === "cancelled" ? I18N.t("file.relayTransferCancelled") : tstate === "save_failed" ? I18N.t("update.failedToSaveTheUpdatePackageThePartAlreadyReceivedIsKeptAnd") : I18N.t("file.relayTransferVerificationFailedPleaseRetry"));
  }
}

/** 中继更新包到达（已过传输层哈希校验）：先验签，验过才呈现
 * 「下载完成」；验不过直接取消更新——绝不给安装入口。 */
async function relayOnPackageReady(p) {
  const ctx = relayCtx;
  if (!ctx || ctx.abandoned) {
    // 无主包（用户已取消/流程已易主）：清掉暂存文件，不留垃圾
    if (p && p.path) invoke("discard_update_package", { path: p.path }).catch(() => {});
    return;
  }
  if (updPhase !== "downloading") return;
  ctx.path = p.path;
  $("update-progress-text").textContent = I18N.t("update.verifyingTheUpdatePackageSignature");
  try {
    await invoke("verify_update_package", { path: p.path, signature: ctx.signature, expectedVersion: ctx.version });
  } catch (err) {
    if (relayCtx !== ctx) return;
    relayCtx = null;
    updPhase = "idle";
    $("update-modal").classList.add("hidden");
    updSetStatus(I18N.t("update.theUpdatePackageSignatureFailedVerificationTheUpdateWasCancelled"));
    invoke("log_frontend", { msg: "中继更新包验签失败：" + String((err && err.message) || err || "") }).catch(() => {});
    showToast(I18N.t("update.theUpdatePackageSignatureFailedVerificationTheUpdateWasCancelled"));
    return;
  }
  if (relayCtx !== ctx || ctx.abandoned) return;
  updPhase = "downloaded";
  $("update-title").textContent = I18N.t("update.downloadComplete");
  $("update-notes").textContent = I18N.t("update.theNewVersionWasReceivedViaTheBluetoothRelayAndVerifiedClick");
  $("update-progress-wrap").classList.add("hidden");
  $("update-action").textContent = I18N.t("update.installAndRestart");
  $("update-action").disabled = false;
  $("update-cancel").textContent = I18N.t("common.later");
  $("update-cancel").disabled = false;
  updSetStatus(I18N.t("update.newVersionDownloadedWaitingToInstall"));
}

/** QA 284：插件流程发现安装目录不可写时切换到自取包流程（所示
 * 版本沿用插件 check 的结果，取包后按同快照纪律再核对一次）。 */
async function startDirectUpdate() {
  directCtx = {
    version: updHandle ? updHandle.version : "",
    signature: null,
    path: null,
    abandoned: false,
  };
  await directUpdateAction();
}

/** QA 284 自取包流程的按钮动作（与中继共用一个按钮，靠 directCtx
 * 分流）：found → 后端自取包到暂存目录（进度走 direct_update_progress
 * 事件）→ 验签 → downloaded 呈现；downloaded → install_update_package
 *（后端按安装目录可写性决定是否提权启动安装器）。 */
async function directUpdateAction() {
  const ctx = directCtx;
  if (!ctx) return;
  if (updPhase === "found") {
    updPhase = "downloading";
    ctx.abandoned = false;
    $("update-action").disabled = true;
    $("update-cancel").textContent = I18N.t("common.cancel");
    $("update-cancel").disabled = false;
    $("update-progress-wrap").classList.remove("hidden");
    $("update-progress-bar").style.transform = "scaleX(0)";
    $("update-progress-text").textContent = I18N.t("update.downloading");
    updSetStatus(I18N.t("update.downloadingTheNewVersion"));
    let res;
    try {
      res = await invoke("direct_update_fetch");
    } catch (e) {
      if (directCtx !== ctx) return;
      updPhase = "found";
      $("update-action").disabled = false;
      $("update-progress-wrap").classList.add("hidden");
      showToast(I18N.t("update.downloadFailed") + String((e && e.message) || e || "").slice(0, 80));
      return;
    }
    if (directCtx !== ctx || ctx.abandoned) {
      // 已取消/易主：取回的是无主包，清掉暂存文件，不留垃圾
      if (res && res.path) invoke("discard_update_package", { path: res.path }).catch(() => {});
      return;
    }
    // 取包所据版本与所示版本不一致：取消更新，不装错版本（与中继同纪律）
    if (res.version && res.version !== ctx.version) {
      invoke("discard_update_package", { path: res.path }).catch(() => {});
      directCtx = null;
      updPhase = "idle";
      $("update-modal").classList.add("hidden");
      updSetStatus(I18N.t("common.checkFailedPleaseTryAgainLater"));
      showToast(I18N.t("update.theFetchedUpdateVersionDoesNotMatchTheOneShownTheUpdateWas"));
      return;
    }
    ctx.path = res.path;
    ctx.signature = res.signature;
    $("update-progress-text").textContent = I18N.t("update.verifyingTheUpdatePackageSignature");
    try {
      await invoke("verify_update_package", { path: ctx.path, signature: ctx.signature, expectedVersion: ctx.version });
    } catch (err) {
      if (directCtx !== ctx) return;
      directCtx = null;
      updPhase = "idle";
      $("update-modal").classList.add("hidden");
      updSetStatus(I18N.t("update.theUpdatePackageSignatureFailedVerificationTheUpdateWasCancelled"));
      invoke("log_frontend", { msg: "直连自取包验签失败：" + String((err && err.message) || err || "") }).catch(() => {});
      showToast(I18N.t("update.theUpdatePackageSignatureFailedVerificationTheUpdateWasCancelled"));
      return;
    }
    if (directCtx !== ctx || ctx.abandoned) return;
    updPhase = "downloaded";
    $("update-title").textContent = I18N.t("update.downloadComplete");
    $("update-notes").textContent = I18N.t("update.theNewVersionWasDownloadedAndVerifiedClickInstallAndRestartTo");
    $("update-progress-wrap").classList.add("hidden");
    $("update-action").textContent = I18N.t("update.installAndRestart");
    $("update-action").disabled = false;
    $("update-cancel").textContent = I18N.t("common.later");
    $("update-cancel").disabled = false;
    updSetStatus(I18N.t("update.newVersionDownloadedWaitingToInstall"));
  } else if (updPhase === "downloaded") {
    updPhase = "installing";
    $("update-action").disabled = true;
    $("update-cancel").disabled = true;
    $("update-action").textContent = I18N.t("common.installing");
    try {
      await invoke("install_update_package", { path: ctx.path, signature: ctx.signature, expectedVersion: ctx.version });
      // 成功时本进程随即退出，不会走到这里之后
    } catch (e) {
      updPhase = "downloaded";
      $("update-action").disabled = false;
      $("update-cancel").disabled = false;
      $("update-action").textContent = I18N.t("update.installAndRestart");
      showToast(I18N.t("common.installationFailed") + String((e && e.message) || e || "").slice(0, 80));
    }
  }
}

// QA 284 自取包下载进度（后端 direct_update_fetch 边下边发）：
// 只喂更新框进度条，与中继的传输事件互不串台（靠 directCtx 在场判定）
if (window.__TAURI__ && window.__TAURI__.event && window.__TAURI__.event.listen) {
  window.__TAURI__.event.listen("direct_update_progress", (e) => {
    if (!directCtx || directCtx.abandoned || updPhase !== "downloading") return;
    const p = e.payload || {};
    const total = p.total || 0;
    const got = p.received || 0;
    if (total > 0) {
      const pct = Math.min(100, Math.round((got / total) * 100));
      $("update-progress-bar").style.transform = `scaleX(${pct / 100})`;
      $("update-progress-text").textContent = I18N.t("update.downloading2", { pct: pct });
    } else {
      $("update-progress-text").textContent = I18N.t("update.downloadingKb", { v: Math.round(got / 1024) });
    }
  }).catch(() => {});
}

$("btn-check-update").addEventListener("click", async () => {
  const btn = $("btn-check-update");
  if (btn.disabled) return;
  btn.disabled = true;
  updSetStatus(I18N.t("update.checkingForUpdates"));
  try {
    const updater = window.__TAURI__.updater;
    if (!updater || !updater.check) throw new Error(I18N.t("update.theUpdateComponentIsUnavailable"));
    const update = await updater.check();
    if (!update) {
      updSetStatus(I18N.t("update.alreadyOnTheLatestVersion"));
      showToast(I18N.t("update.alreadyOnTheLatestVersion"));
      return;
    }
    updHandle = update;
    relayCtx = null;
    directCtx = null;
    presentUpdateFound(update.version, update.body, false);
  } catch (e) {
    // ① 原始错误（含插件英文原文）记进运行日志，界面只给人话版
    invoke("log_frontend", { msg: "检查更新失败，原始错误：" + String((e && e.message) || e || "") }).catch(() => {});
    // 直连失败且属网络类：转蓝牙中继分流（用户定案：有网走网络、
    // 无网有对端走中继、无网无对端直接提示）；其余失败照旧提示。
    if (isNetworkUpdError(e)) {
      await relayCheckFallback();
    } else {
      updSetStatus(I18N.t("common.checkFailedPleaseTryAgainLater"));
      showToast(I18N.t("update.failedToCheckForUpdates") + friendlyUpdError(e));
    }
  } finally {
    btn.disabled = false;
  }
});

// 关于·作者邮箱：双击复制到剪贴板（与消息复制同一条 navigator.clipboard
// 路径，成败都走统一 toast，不静默）
$("author-email").addEventListener("dblclick", async (e) => {
  const text = e.currentTarget.textContent.trim();
  try { await navigator.clipboard.writeText(text); showToast(I18N.t("common.emailAddressCopied")); }
  catch (_) { showToast(I18N.t("settings.copyFailedTheSystemClipboardIsUnavailable")); }
});

// ② 设置页「项目」地址：点开走系统浏览器（后端 open_url 只放行 http/https）
$("project-link").addEventListener("click", async (e) => {
  e.preventDefault();
  try { await invoke("open_external_url", { url: "https://github.com/123zpc/BlueLink-Refactor" }); }
  catch (err) { showToast(I18N.t("common.failedToOpen") + humanizeWsaError(err)); }
});

$("update-cancel").addEventListener("click", () => {
  if (directCtx) {
    // 自取包取消：下载是单次调用掐不断，只置放弃标记——调用返回后
    // directUpdateAction 会发现上下文已弃、清掉无主包不安装
    directCtx.abandoned = true;
    if (updPhase === "downloading") updSetStatus(I18N.t("update.updateCancelled"));
    if (updPhase === "found") updSetStatus(I18N.t("common.manualCheckOnlyItWillNotGoOnlineAutomatically"));
    directCtx = null;
    $("update-modal").classList.add("hidden");
    return;
  }
  if (relayCtx) {
    // 中继取消：传输已开始就真取消（走现成的传输取消命令），还在
    // 等对端下载就只置放弃标记——取包调用返回后 relayUpdateAction
    // 会发现上下文已易主、静默收尾；未落定的上下文直接清掉。
    relayCtx.abandoned = true;
    if (updPhase === "downloading" && relayCtx.transferId) {
      invoke("cancel_transfer", { transferId: relayCtx.transferId, msgId: relayCtx.msgId || "" }).catch(() => {});
    }
    if (updPhase === "downloading") updSetStatus(I18N.t("update.updateCancelled"));
    if (updPhase === "found") updSetStatus(I18N.t("common.manualCheckOnlyItWillNotGoOnlineAutomatically"));
    relayCtx = null;
    $("update-modal").classList.add("hidden");
    return;
  }
  if (updPhase === "downloading") { updAbandoned = true; updSetStatus(I18N.t("update.updateCancelled")); }
  if (updPhase === "found") updSetStatus(I18N.t("common.manualCheckOnlyItWillNotGoOnlineAutomatically"));
  $("update-modal").classList.add("hidden");
});

$("update-action").addEventListener("click", async () => {
  if (relayCtx) { await relayUpdateAction(); return; }
  if (directCtx) { await directUpdateAction(); return; }
  if (!updHandle) return;
  if (updPhase === "found") {
    // QA 284：安装目录不可写（装在 Program Files 等受保护目录）时
    // 插件启动安装器不提权、必然失败——先分流到自取包+提权安装
    let needElev = false;
    try { needElev = await invoke("update_needs_elevation"); } catch (_) { /* 查不到按原插件流程走 */ }
    if (needElev) { await startDirectUpdate(); return; }
    updPhase = "downloading";
    updAbandoned = false;
    $("update-action").disabled = true;
    $("update-cancel").textContent = I18N.t("common.cancel");
    $("update-progress-wrap").classList.remove("hidden");
    const bar = $("update-progress-bar");
    const text = $("update-progress-text");
    bar.style.transform = "scaleX(0)";
    text.textContent = I18N.t("update.downloading");
    let total = 0;
    let got = 0;
    try {
      await updHandle.download((ev) => {
        if (ev.event === "Started") { total = ev.data.contentLength || 0; }
        else if (ev.event === "Progress") {
          got += ev.data.chunkLength || 0;
          if (total > 0) {
            const pct = Math.min(100, Math.round((got / total) * 100));
            bar.style.transform = `scaleX(${pct / 100})`;
            text.textContent = I18N.t("update.downloading2", { pct: pct });
          } else {
            text.textContent = I18N.t("update.downloadingKb", { v: Math.round(got / 1024) });
          }
        }
      });
    } catch (e) {
      updPhase = "found";
      $("update-action").disabled = false;
      $("update-progress-wrap").classList.add("hidden");
      showToast(I18N.t("update.downloadFailed") + friendlyUpdError(e));
      return;
    }
    if (updAbandoned) { updPhase = "idle"; updHandle = null; return; }
    updPhase = "downloaded";
    $("update-title").textContent = I18N.t("update.downloadComplete");
    $("update-notes").textContent = I18N.t("update.theNewVersionHasFinishedDownloadingClickInstallAndRestartTo");
    $("update-progress-wrap").classList.add("hidden");
    $("update-action").textContent = I18N.t("update.installAndRestart");
    $("update-action").disabled = false;
    $("update-cancel").textContent = I18N.t("common.later");
    updSetStatus(I18N.t("update.newVersionDownloadedWaitingToInstall"));
  } else if (updPhase === "downloaded") {
    updPhase = "installing";
    $("update-action").disabled = true;
    $("update-cancel").disabled = true;
    $("update-action").textContent = I18N.t("common.installing");
    try {
      // v1.4.3：先销毁可能打开的查看器子窗，加速 Windows 安装器覆盖 bluelink-app.exe 时的句柄释放
      await invoke("prepare_for_update_exit").catch(() => {});
      await updHandle.install();
      await invoke("restart_app");
    } catch (e) {
      updPhase = "downloaded";
      $("update-action").disabled = false;
      $("update-cancel").disabled = false;
      $("update-action").textContent = I18N.t("update.installAndRestart");
      showToast(I18N.t("common.installationFailed") + friendlyUpdError(e));
    }
  }
});

/* ---------- 自定义标题栏（QA 313）：窗口置顶/最小化/最大化/关闭 ----------
 * 原生标题栏塞不进图钉按钮，改无边框窗口自绘。置顶态存 localStorage，
 * 与主题/思考开关同口径，重启后恢复；启动时在 ui_ready 亮窗前应用。
 * 关闭走窗口 close()，后端 CloseRequested 拦截逻辑不变（托盘隐藏/退出）。
 * jsdom 桩里 getCurrentWindow 不返回真窗口对象，tbWindow() 会筛掉。 */
let winPinned = false;
function tbWindow() {
  try {
    const w = window.__TAURI__ && window.__TAURI__.window;
    if (!w || typeof w.getCurrentWindow !== "function") return null;
    const win = w.getCurrentWindow();
    return win && typeof win.setAlwaysOnTop === "function" ? win : null;
  } catch (_) { return null; }
}
// QA 313 注：名字特意不叫 paintPinBtn——消息置顶钮已有同名函数
// paintPinBtn(b, on)，同名后声明会互相覆盖（曾实锤：消息渲染时
// 把标题栏图钉误点亮、消息置顶钮反而不变）。
function paintTitlePinBtn(on) {
  const b = $("tb-pin");
  if (!b) return;
  b.classList.toggle("on", !!on);
  b.title = on ? I18N.t("tag.unpinWindow") : I18N.t("tag.pinWindow");
}
function paintMaxBtn(maxed) {
  const b = $("tb-max");
  if (!b) return;
  b.querySelector("use").setAttribute("href", maxed ? "#i-win-restore" : "#i-win-max");
  b.title = maxed ? I18N.t("window.restore") : I18N.t("window.maximize");
}
// QA 317：窗口接口失败要报出来，不许静默吞掉——v1.2.8 的图钉/最小化/
// 最大化/关闭全灭就是 catch (_) {} 把 ACL 拒绝吞了，用户只看到按钮
// 变蓝、窗口纹丝不动。tbWindow() 为 null（jsdom 等非窗口环境）时
// ?. 短路不抛错，成功路径不变。
function winErrText(e) { return (e && e.message ? String(e.message) : String(e)).slice(0, 120); }
async function setWinPinned(on) {
  const prev = winPinned;
  winPinned = !!on;
  localStorage.setItem("bl-always-on-top", winPinned ? "1" : "0");
  paintTitlePinBtn(winPinned);
  const win = tbWindow();
  if (win) {
    try { await win.setAlwaysOnTop(winPinned); }
    catch (e) {
      winPinned = prev;
      localStorage.setItem("bl-always-on-top", winPinned ? "1" : "0");
      paintTitlePinBtn(winPinned);
      showToast(I18N.t("tag.failedToPinTheWindow") + winErrText(e));
      return;
    }
  }
  showToast(winPinned ? I18N.t("tag.windowPinned") : I18N.t("tag.windowUnpinned"));
}
async function initTitlebar() {
  winPinned = localStorage.getItem("bl-always-on-top") === "1";
  paintTitlePinBtn(winPinned);
  paintThemeBtn(themePref()); // 启动时按钮图标按偏好绘一次（QA 334）
  const win = tbWindow();
  if (win) {
    try { await win.setAlwaysOnTop(winPinned); }
    catch (e) {
      console.error("恢复窗口置顶失败", e);
      if (winPinned) {
        // 恢复失败也要回滚绘制与存储，不许图钉亮着、实际没置顶（QA 317）。
        winPinned = false;
        localStorage.setItem("bl-always-on-top", "0");
        paintTitlePinBtn(false);
        showToast(I18N.t("tag.failedToRestoreTheWindowPin") + winErrText(e));
      }
    }
    try { paintMaxBtn(await win.isMaximized()); } catch (_) { /* 忽略 */ }
    try {
      await win.onResized(async () => {
        try { paintMaxBtn(await win.isMaximized()); } catch (_) { /* 忽略 */ }
      });
    } catch (_) { /* 忽略 */ }
  }
  $("tb-pin").addEventListener("click", () => setWinPinned(!winPinned));
  // 主题快速切换（QA 334）：切到与当前生效主题相反的显式模式——system 态
  // 下点按即离开“跟随系统”（system+浅色→显式深色，system+深色→显式浅色），
  // 想回跟随系统走设置页三段开关。只调现有 requestTheme，无新增 plugin:* 调用。
  // QA 342：动画进行中按进行中的目标取反——盖纱时 DOM 仍是旧主题，按
  // domTheme() 算会算回同一端、被 requestTheme 的提前返回吞掉（盖纱中途
  // 点按断不了）；揭纱时 DOM 已先翻，两边不对称。进行中取 Veil.target
  // 的有效主题为准，停稳后仍按 domTheme()。
  $("tb-theme").addEventListener("click", () => {
    const activeTarget = Veil.snapQueued || Veil.pendingTarget || ((Veil.raf || Veil.snapshot) ? Veil.target : null);
    const cur = activeTarget ? effTheme(activeTarget) : domTheme();
    requestTheme(cur === "dark" ? "light" : "dark");
  });
  $("tb-min").addEventListener("mousedown", (e) => {
    // v1.4.8：鼠标点最小化不抢走输入框 DOM 焦点，避免最小化前蓝框先灭导致 DWM 快照存成灰框、恢复时灰→蓝闪烁
    e.preventDefault();
  });
  $("tb-min").addEventListener("click", async () => {
    const btn = $("tb-min");
    if (btn) btn.blur();
    try { await tbWindow()?.minimize(); } catch (e) { showToast(I18N.t("window.failedToMinimize") + winErrText(e)); }
  });
  const toggleMax = async () => {
    const w = tbWindow(); if (!w) return;
    try { await w.toggleMaximize(); paintMaxBtn(await w.isMaximized()); } catch (e) { showToast(I18N.t("window.failedToMaximize") + winErrText(e)); }
  };
  $("tb-max").addEventListener("click", toggleMax);
  $("tb-close").addEventListener("mousedown", (e) => {
    // v1.4.8：同 #tb-min，避免点 X 隐藏到托盘前抢走输入框焦点导致托盘恢复时灰→蓝闪烁
    e.preventDefault();
  });
  $("tb-close").addEventListener("click", async () => {
    // QA 367 / v1.4.4：点 X 时鼠标正悬在按钮上、:hover 红底已提交；后端 hide() 同步
    // 执行，WebView2 保留隐藏前最后一帧（红底帧），托盘重开首帧仍是红底。
    // 先在 #titlebar 挂 no-hover + 失焦按钮，等 2 个 rAF 让干净帧提交后再 close()。
    const btn = $("tb-close");
    setTitlebarNoHover(true);
    if (btn) btn.blur();
    try {
      await new Promise((r) => requestAnimationFrame(() => requestAnimationFrame(r)));
      const w = tbWindow();
      if (!w) { setTitlebarNoHover(false); return; }
      await w.close();
    } catch (e) {
      // 关闭失败回滚：摘掉 no-hover，hover 恢复正常。
      setTitlebarNoHover(false);
      showToast(I18N.t("window.failedToCloseTheWindow") + winErrText(e));
    }
  });
  $("titlebar-drag").addEventListener("dblclick", toggleMax);
}

// ---------- 启动 ----------
// QA 354 / v1.4.2：独立查看器窗口的启动——复用同一套查看器逻辑（TV 模型/查找/
// 格式化/复制全文/改名），不走主界面的连接、会话与拖放；隐藏主界面 DOM 防止
// 布局/焦点/toast 干扰，同步原生标题栏主题并实时跟随主窗口的主题与语言切换。
async function initViewerWindow() {
  const req = window.__VIEWER_REQ__;
  document.body.classList.add("viewer-standalone");
  // 原生装饰窗口自带系统标题栏（含拖动/贴边/双击最大化），摘掉顶栏空白处的
  // 无边框拖拽属性避免与工具栏交互打架。
  const spacer = document.querySelector(".viewer-top .flex-spacer");
  if (spacer) spacer.removeAttribute("data-tauri-drag-region");
  I18N.initLocale();
  I18N.applyStatic(document);
  const syncViewerTheme = (mode) => {
    const m = mode || "system";
    if (m !== "system") document.documentElement.setAttribute("data-theme", m);
    else document.documentElement.removeAttribute("data-theme");
    applyTheme(m);
    invoke("set_window_theme", { theme: m }).catch(() => {});
  };
  syncViewerTheme(localStorage.getItem("bl-theme") || "system");
  // 启动外壳 z-9999 会盖住查看器，查看器模式下直接摘掉。
  const splash = $("splash");
  if (splash) splash.remove();
  $("viewer-popout").classList.add("hidden");
  document.title = req.name || "BlueLink";
  // 跨窗口同步：主窗口切换主题或语言时，独立查看器窗口实时跟随。
  window.addEventListener("storage", (e) => {
    if (e.key === "bl-theme") {
      syncViewerTheme(e.newValue || "system");
    } else if (e.key === "bl-locale") {
      I18N.initLocale();
      I18N.applyStatic(document);
      if (TV.lines.length) tvStatus();
      if (TV.findQ) tvFindRun();
    }
  });
  // 跨窗口改名同步：任一窗口改名后同步标题、路径与高亮语言。
  listen("file_renamed", (e) => {
    const p = e.payload || {};
    if (!p.message_id || p.message_id !== TV.msgId || !p.name) return;
    const prevLang = TV.lang;
    TV.name = p.name;
    if (p.path) TV.path = p.path;
    TV.ext = fileExt(p.name);
    TV.lang = langOfExt(TV.ext);
    TV.origLang = TV.lang;
    $("viewer-title").textContent = p.name;
    document.title = p.name;
    window.__TAURI__?.window?.getCurrentWindow?.().setTitle?.(p.name).catch?.(() => {});
    if (prevLang !== TV.lang && !TV.transformed && TV.lines.length) tvSetText(TV.text);
  }).catch(() => {});
  // 右键默认菜单在查看器里无用（浏览器式 Back/Reload/Inspect），与主界面
  // 同口径屏蔽，输入框内保留（查找框粘贴）。
  document.addEventListener("contextmenu", (e) => {
    const t = e.target;
    if (t && (t.tagName === "INPUT" || t.tagName === "TEXTAREA" || t.isContentEditable)) return;
    e.preventDefault();
  });
  const ok = await openTextViewer({ name: req.name, path: req.path }, req.msgId || null);
  if (!ok) return;
  if (req.findQ) {
    $("viewer-findbar").classList.remove("hidden");
    $("viewer-find-input").value = req.findQ;
    tvFindRun();
  }
  if (typeof req.scrollTop === "number" && req.scrollTop > 0) {
    requestAnimationFrame(() => {
      const sc = $("viewer-scroll");
      if (!sc) return;
      sc.scrollTop = req.scrollTop;
      tvRender();
      tvEnsureHlVisible();
    });
  }
}

(async function init() {
  // QA 354：查看器模式（独立弹出窗口）——只初始化查看器，不走主界面。
  // 注意：init 在脚本求值中途同步跑到这里，后面的顶层 let（如 viewerMode、
  // TV）还没初始化，直接调 openTextViewer 会撞 TDZ；用微任务推迟到求值完成后再跑。
  if (window.__VIEWER_REQ__) {
    queueMicrotask(() => {
      initViewerWindow().catch((e) => {
        console.error(e);
        invoke("log_frontend", { msg: "独立查看器初始化异常：" + String((e && e.stack) || e) }).catch(() => {});
        const v = $("viewer");
        if (v) v.classList.remove("hidden");
        const vt = $("viewer-text");
        if (vt) vt.classList.remove("hidden");
        if (typeof tvShowError === "function") tvShowError(String((e && e.message) || e || "初始化失败"));
      });
    });
    return;
  }
  // QA 323：语言偏好先行（无保存值默认中文），静态文案按偏好回填；
  // 切换语言时经 onLocaleChange 走 rerenderAll 全界面重绘。
  I18N.initLocale();
  buildLocaleSeg();
  I18N.applyStatic(document);
  I18N.onLocaleChange(rerenderAll);
  // 启动预置（#10 评审补强）：显式主题先同步写下属性再走 applyTheme
  // 的窗口同步流程，避免深色偏好下首屏先亮一下浅色（窗口标题栏的
  // 同步在 applyTheme 里紧随其后、启动有闪屏页遮挡，不可感知）
  const bootTheme = localStorage.getItem("bl-theme") || "system";
  if (bootTheme !== "system") document.documentElement.setAttribute("data-theme", bootTheme);
  applyTheme(bootTheme);
  // 版本号以应用包内版本为准（tauri.conf.json），不在页面里写死，避免与安装包版本脱节
  if (window.__TAURI__.app && window.__TAURI__.app.getVersion) {
    window.__TAURI__.app.getVersion().then((v) => { $("set-version").textContent = v; }).catch(() => {});
  }
  // 屏蔽 WebView 默认右键菜单（浏览器式的 Back/Reload/Inspect 与本应用无关）；
  // 输入框内保留默认菜单，方便粘贴等编辑操作。
  document.addEventListener("contextmenu", (e) => {
    const t = e.target;
    if (t && (t.tagName === "INPUT" || t.tagName === "TEXTAREA" || t.isContentEditable)) return;
    e.preventDefault();
  });
  // v1.4.1：并行化无前后依赖的冷启动 IPC（分类、身份、事件订阅、拖放监听、会话列表、标题栏），
  // 缩短首屏亮窗等待；loadLastPeer 依赖 get_dev_mode 写回的 state.devMode，放在并行完成后执行。
  const [, identity] = await Promise.all([
    loadCategories(),
    invoke("get_identity"),
    invoke("get_dev_mode").then(applyDevMode).catch(() => {}),
    invoke("get_bt_transport").then((t) => { btTransport = t; syncTransportSeg(); }).catch(() => {}),
    // 事件订阅失败不能拖垮其余启动流程（v2.0.0 曾因缺权限配置导致实时事件全灭）。
    wireEvents().catch((e) => { console.error("事件订阅失败", e); }),
    // 拖拽文件到窗口：入待发队列（与附件按钮/粘贴同一条队列，点发送键
    // 统一逐个发；旧版是拖放即直发，2026-11-20 批量队列定版后统一口径）。
    // 拖放提示层只做视觉提示，不拦截事件。
    (async () => {
      try {
        await window.__TAURI__.webview.getCurrentWebview().onDragDropEvent(async (e) => {
          const p = e.payload || {};
          if (p.type === "enter" || p.type === "over") {
            $("drop-overlay").classList.remove("hidden");
          } else if (p.type === "drop") {
            $("drop-overlay").classList.add("hidden");
            if (state.view === "ai") {
              // v1.0.1：在 AI 页放下 → 进 AI 文本附件队列（只收文本文件）
              const added = await stageAiFilePaths(p.paths || []);
              if (added) showToast(I18N.t("ai.addedTextAttachmentsPressTheSendKeyToSendThemWithTheQuestionToAi", { added: added }));
            } else if (!isViewingConnectedPeer()) {
              // v1.5.3：未连接，或已连设备 A 但正在看设备 B 历史时禁止拖放入队
              showToast(I18N.t(state.connected ? "conn.cannotSendToInactivePeer" : "conn.noDeviceConnectedTheFileWasNotSent"));
            } else {
              const added = await stageFilePaths(p.paths || []);
              if (added) showToast(I18N.t("file.addedFilesPressTheSendKeyToSendThem", { added: added }));
            }
          } else {
            $("drop-overlay").classList.add("hidden");
          }
        });
      } catch (e) { console.error("拖拽监听注册失败", e); }
    })(),
    loadConversations(),
    // QA 313：标题栏先就绪（恢复置顶态）、再亮窗，避免首屏闪一下非置顶态。
    initTitlebar(),
  ]);
  state.identity = identity;
  $("my-code").textContent = state.identity.code_display;
  $("my-name").textContent = state.identity.name;
  $("guide-my-name").textContent = state.identity.name;
  refreshBtState();
  loadLastPeer();
  if (state.identity.connected) {
    state.connected = true;
    state.linkState = "on";
    state.connectedConvId = state.identity.connected_conv_id || state.connectedConvId || null;
    if (state.identity.peer_name) state.peerName = state.identity.peer_name;
  }
  // #2 入口定版（v2.6.2，用户确认）：冷启动默认停在连接页，不恢复
  // 上次页面；历史经会话列表进入聊天页时才加载（switchView 兜底）。
  switchView("connect");
  // ㉘ 主界面已就绪：立刻撤外壳并通知后端显示窗口（外壳不设最短停留，
  // 就绪多快就多快切）。ui_ready 只在进程启动这一次调用。
  $("splash").classList.add("done");
  setTimeout(() => $("splash").remove(), 300);
  invoke("ui_ready").catch(() => {});
})();


/* ================= 内置查看器 + 图片组（v2.6.0） =================
 * 查看器形态：页内全屏覆盖层（不用独立窗口）——没有第二个 WebView
 * 的冷启动与二次脚本加载，点击即出画面（秒开红线）；状态全在内存
 * 里，关闭即释放。文本解码走 WebView 自带 TextDecoder（UTF-8 严格
 * 校验失败回退 GBK），图片/媒体走 asset 协议直读本地文件，后端零
 * 新增依赖。 */

// ---------- 文件类型口径（查看器分流/图片组共用） ----------
const IMAGE_EXTS = ["png", "jpg", "jpeg", "gif", "webp", "bmp", "svg", "avif", "ico"];
const TEXT_EXTS = new Set(["txt", "md", "log", "json", "xml", "csv", "tsv", "ini", "cfg", "conf", "yaml", "yml", "toml", "properties", "env", "java", "js", "mjs", "ts", "jsx", "tsx", "rs", "py", "go", "c", "h", "cpp", "hpp", "cc", "cs", "php", "rb", "sh", "bash", "zsh", "bat", "cmd", "ps1", "psm1", "vbs", "sql", "html", "htm", "css", "scss", "vue", "kt", "swift", "pl", "r", "lua", "diff", "patch", "dockerfile", "gitignore", "gradle", "cmake", "ms"]);
const VIDEO_EXTS = ["mp4", "webm", "mkv", "mov", "m4v", "avi"];
const AUDIO_EXTS = ["mp3", "wav", "ogg", "flac", "m4a", "aac", "opus"];
const OFFICE_EXTS = ["doc", "docx", "xls", "xlsx", "ppt", "pptx", "odt", "ods", "odp", "rtf"];
function fileExt(name) {
  const s = String(name || "");
  const i = s.lastIndexOf(".");
  return i >= 0 ? s.slice(i + 1).toLowerCase() : "";
}

/** 文件类型图标（QA 238，用户提议）：常用类型给彩色标牌（扩展名
 * 缩写），其余回退通用文件图标。表项为 [配色类, 标牌文字]。 */
const FILE_TYPE_ICONS = {
  pdf: ["pdf", "PDF"],
  xls: ["xls", "XLS"], xlsx: ["xls", "XLSX"], csv: ["xls", "CSV"],
  doc: ["doc", "DOC"], docx: ["doc", "DOCX"],
  ppt: ["ppt", "PPT"], pptx: ["ppt", "PPTX"],
  zip: ["zip", "ZIP"], rar: ["zip", "RAR"], "7z": ["zip", "7Z"], tar: ["zip", "TAR"], gz: ["zip", "GZ"],
  png: ["img", "PNG"], jpg: ["img", "JPG"], jpeg: ["img", "JPG"], gif: ["img", "GIF"], webp: ["img", "WEBP"], bmp: ["img", "BMP"], svg: ["img", "SVG"],
  mp3: ["aud", "MP3"], wav: ["aud", "WAV"], flac: ["aud", "FLAC"], m4a: ["aud", "M4A"], ogg: ["aud", "OGG"],
  mp4: ["vid", "MP4"], mov: ["vid", "MOV"], mkv: ["vid", "MKV"], avi: ["vid", "AVI"], webm: ["vid", "WEBM"],
  exe: ["bin", "EXE"], msi: ["bin", "MSI"], dmg: ["bin", "DMG"], deb: ["bin", "DEB"], rpm: ["bin", "RPM"],
  txt: ["txt", "TXT"], md: ["txt", "MD"], log: ["txt", "LOG"],
};
/** 代码类后缀（QA 246，用户点名 java/py/js 等）：统一归「代码」
 * 类（近黑标牌），标牌文字直接用后缀大写——语言种类繁多，逐个
 * 配色维护不起，后缀本身就是最准的标识，新语言自动覆盖。 */
const CODE_EXTS = new Set(["java", "py", "js", "mjs", "ts", "tsx", "jsx", "html", "htm", "css", "scss", "json", "xml", "yml", "yaml", "toml", "c", "h", "cpp", "hpp", "rs", "go", "rb", "php", "swift", "kt", "sh", "bash", "sql", "vue", "lua", "pl", "r", "scala", "hs", "ini", "conf"]);
function fileTypeIcon(name) {
  const ext = fileExt(name);
  const t = FILE_TYPE_ICONS[ext];
  if (t) return { cls: t[0], label: t[1] };
  if (CODE_EXTS.has(ext)) return { cls: "code", label: ext.toUpperCase() };
  return null;
}

/** 文件名分段（QA 238，用户定版）：茎部过长时省略、后缀永远完整
 * 显示，卡片宽高都不许被长名撑开；两段 textContent 拼起来仍是
 * 全名（状态机按全名取后缀不受影响），悬浮 title 看全名。 */
function fileNameHtml(name) {
  const s = String(name || "");
  const i = s.lastIndexOf(".");
  // 后缀（含点）不超过 11 字符才分段保全；再长的后缀（极罕见）
  // 整名走茎部省略，悬停 title 仍可看全名
  if (i > 0 && s.length - i <= 11) {
    return `<span class="fn-stem">${esc(s.slice(0, i))}</span><span class="fn-ext">${esc(s.slice(i))}</span>`;
  }
  return `<span class="fn-stem">${esc(s)}</span>`;
}
function isImageExt(e) { return IMAGE_EXTS.includes(e); }

// ---------- asset 协议直读（图片/媒体） ----------
const assetUrlCache = new Map();
async function assetUrl(path) {
  if (!assetUrlCache.has(path)) {
    const p = invoke("allow_asset_file", { path }).then(
      () => window.__TAURI__.core.convertFileSrc(path),
      (err) => {
        if (assetUrlCache.get(path) === p) assetUrlCache.delete(path);
        throw err;
      },
    );
    assetUrlCache.set(path, p);
  }
  return assetUrlCache.get(path);
}

// ---------- 图片组 ----------
state.groupMemberOf = {};  // 成员 msg_id → 组消息 id
state.groupFiles = {};     // 组消息 id → group_files 结果缓存
state.groupProgress = {};  // 组消息 id → { members: Map, states: Map }

function parseManifest(body) {
  try {
    const j = JSON.parse(body);
    return Array.isArray(j.items) ? j.items : [];
  } catch (_) { return []; }
}
function registerGroupMembers(m) {
  if (!m || m.kind !== "imagegroup") return;
  for (const it of parseManifest(m.body)) state.groupMemberOf[it.msg_id] = m.id;
}
async function groupFilesOf(gid) {
  if (!state.groupFiles[gid]) {
    try { state.groupFiles[gid] = await invoke("group_files", { messageId: gid }); }
    catch (_) { state.groupFiles[gid] = []; }
  }
  return state.groupFiles[gid];
}

/** 组气泡：堆叠卡片（仿 iOS 短信图片组）——主图 + 露边的底层卡 +
 * 「共 N 张」角标 + 气泡上左右翻卡；点主图进查看器大图翻看。 */
function buildGroupBubble(bubble, m, row) {
  // v2.6.6 #18③：图组行间距与普通消息拉齐（.img-row 的 6px 是给
  // 连续单图收紧用的，图组是独立消息、不跟着收）
  if (row) row.classList.add("group-row");
  let items = parseManifest(m.body);
  registerGroupMembers(m);
  bubble._gitems = items;
  bubble._gcount = items.length;
  // v1.0.7：按清单预置每成员字节记账（0/该张大小）——总进度分母
  // 从第一张起就是全组总字节，不再随成员逐个到达而跳变（后端
  // 首成员要约已带全组清单，清单本身就是全的）。
  const seedMembers = () => {
    const gpSeed = groupProg(m.id);
    for (const it of items) {
      if (!gpSeed.members.has(it.msg_id)) {
        gpSeed.members.set(it.msg_id, { received: 0, total: it.size || 0 });
      }
    }
  };
  seedMembers();
  bubble.innerHTML = `
    <div class="gstack">
      <img class="gstack-card c2" alt="" draggable="false">
      <img class="gstack-card c1" alt="" draggable="false">
      <div class="gstack-main">
        <img class="gstack-img hidden" alt="" draggable="false">
        <div class="gstack-ph">${iconUse("i-file", "ico ico-28")}<span class="gstack-ph-name"></span></div>
      </div>
      <span class="gstack-count" title="${I18N.t("common.imagesTotal", { length: items.length })}">${I18N.t("common.images", { length: items.length })}</span>
      <button class="gstack-nav prev" title="${I18N.t("common.previous")}"><svg class="ico ico-16"><use href="#i-chevron-left"/></svg></button>
      <button class="gstack-nav next" title="${I18N.t("common.next")}"><svg class="ico ico-16"><use href="#i-chevron-right"/></svg></button>
    </div>
    `;
  bubble._gidx = 0;
  if (items.length < 2) {
    bubble.querySelectorAll(".gstack-nav").forEach((b) => b.classList.add("hidden"));
  }
  // #6 封面定尺寸（v2.6.5 重做）：监听在建气泡时就绑好（先于任何 src
  // 赋值），且每次 showCard 后若图已在缓存里（complete）立即按自然
  // 尺寸定高——旧版把监听绑在首次 showCard 设完 src 之后、且只靠
  // load 事件，缓存图/竞态下尺寸永远停在默认 240×180，容器高度与
  // 封面实际渲染对不上、气泡下方留死空白（v2.6.4 #6 实锤）。
  // v2.6.6 #18② 定框：框按组内**最大成员**一次定死——各成员按同一
  // 320 上限缩放后取宽/高最大值；成员尺寸靠预加载逐个收集（全员到齐
  // 前框只增不减、到齐即定死），切换只换图、绝不改框。
  const coverImg = bubble.querySelector(".gstack-img");
  const memberSize = new Map();
  const applyStackSize = () => {
    const stack = bubble.querySelector(".gstack");
    if (!stack || !memberSize.size) return;
    let w = 96, h = 72;
    for (const [nw, nh] of memberSize.values()) {
      const scale = Math.min(320 / nw, 320 / nh, 1);
      w = Math.max(w, Math.round(nw * scale));
      h = Math.max(h, Math.round(nh * scale));
    }
    stack.style.width = w + "px";
    stack.style.height = h + "px";
  };
  const noteMemberSize = (idx, nw, nh) => {
    if (!nw || !nh) return;
    const prev = memberSize.get(idx);
    if (prev && prev[0] === nw && prev[1] === nh) return;
    memberSize.set(idx, [nw, nh]);
    applyStackSize();
  };
  coverImg.addEventListener("load", () =>
    noteMemberSize(bubble._gidx, coverImg.naturalWidth, coverImg.naturalHeight));
  const showCard = async () => {
    const files = await groupFilesOf(m.id);
    bubble._gfiles = files; // QA 235：翻页门控按这份清单判「收到没」
    if (!items.length) return;
    // #1 身后两层用其他照片的真实缩略图（卡牌叠放感）：c1 是第 2 张、
    // c2 是第 3 张（没有就隐藏该层）；只在文件清单变化时重设一次。
    const stack = bubble.querySelector(".gstack");
    const sig = files.map((f) => (f && f.exists ? f.path : "")).join("|");
    if (stack && bubble._gsig !== sig) {
      bubble._gsig = sig;
      const layers = [[1, ".gstack-card.c1"], [2, ".gstack-card.c2"]];
      for (const [idx, sel] of layers) {
        const el = bubble.querySelector(sel);
        const f = files[idx];
        if (el && f && f.exists && f.path) {
          try { el.src = await assetUrl(f.path); el.classList.remove("hidden"); }
          catch (_) { el.classList.add("hidden"); }
        } else if (el) {
          el.classList.add("hidden");
        }
      }
    }
    // #18② 预加载全员尺寸定框（只按文件清单签名跑一次）
    if (bubble._gsizeSig !== sig) {
      bubble._gsizeSig = sig;
      files.forEach((f, idx) => {
        if (!f || !f.exists || !f.path) return;
        const probe = new Image();
        probe.addEventListener("load", () =>
          noteMemberSize(idx, probe.naturalWidth, probe.naturalHeight));
        assetUrl(f.path).then((u) => { probe.src = u; }).catch(() => {});
      });
    }
    const i = Math.max(0, Math.min(bubble._gidx, items.length - 1));
    bubble._gidx = i;
    // #7 计数胶囊跟随当前位置（第几张/共几张，title 写全「共 N 张」）
    const countEl = bubble.querySelector(".gstack-count");
    if (countEl) countEl.textContent = `${i + 1}/${items.length}`;
    const img = bubble.querySelector(".gstack-img");
    const ph = bubble.querySelector(".gstack-ph");
    const f = files[i];
    if (f && f.exists && f.path) {
      try {
        img.src = await assetUrl(f.path);
        img.classList.remove("hidden");
        ph.classList.add("hidden");
        // 缓存图可能不再触发 load：已 complete 就立即登记尺寸定框
        if (img.complete && img.naturalWidth) noteMemberSize(i, img.naturalWidth, img.naturalHeight);
        return;
      } catch (_) { /* 落到占位 */ }
    }
    img.classList.add("hidden");
    ph.classList.remove("hidden");
    ph.querySelector(".gstack-ph-name").textContent = items[i] ? items[i].name : "";
  };
  bubble._showGroupCard = showCard;
  // QA 234：接收端清单逐张长大时原地刷新——旧版整行重建（新 DOM、
  // 新 img 重新解码、定框尺寸从头收集）每到一张就全组闪一下；这里
  // 只换清单、补记账、刷卡面，元素与已收集的成员尺寸都留着。
  bubble._grefresh = (m2) => {
    items = parseManifest(m2.body);
    bubble._gitems = items;
    bubble._gcount = items.length;
    seedMembers();
    bubble.querySelectorAll(".gstack-nav").forEach((el) =>
      el.classList.toggle("hidden", items.length < 2));
    const countEl = bubble.querySelector(".gstack-count");
    if (countEl) countEl.title = I18N.t("common.imagesTotal", { length: items.length });
    showCard();
  };
  showCard();
  const step = (d) => {
    if (items.length < 2) return;
    const target = (bubble._gidx + d + items.length) % items.length;
    // QA 235：还没接收完的张不让翻过去（接收端文件尚未落盘，翻过去
    // 只有占位卡）——停在当前张并给提示；发送端本地文件都在、已全
    // 部接收完的组不受影响，照常翻页与回绕。
    const files = bubble._gfiles;
    const f = files && files[target];
    if (files && !(f && f.exists)) {
      const got = files.filter((x) => x && x.exists).length;
      showToast(I18N.t("file.receivingImagesYouCanViewThemOnceReceivingFinishes", { got: got, length: items.length }));
      return;
    }
    bubble._gidx = target;
    showCard();
  };
  bubble.querySelector(".gstack-nav.prev").addEventListener("click", (e) => { e.stopPropagation(); step(-1); });
  bubble.querySelector(".gstack-nav.next").addEventListener("click", (e) => { e.stopPropagation(); step(1); });
  bubble.addEventListener("click", async (e) => {
    if (e.target.closest("button")) return;
    const files = await groupFilesOf(m.id);
    const view = items.map((it, i) => ({
      name: it.name,
      path: files[i] && files[i].exists ? files[i].path : null,
    }));
    openImageViewer(view, bubble._gidx);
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
  // #8 圆环点击：传输/校验中 = 整组取消；失败 = 重发整组
  // v1.0.7：失败态重发先确认（同环同手势防误触，见单文件环注释）；
  // 取消改走后端整组取消——旧版只取消第一个未终态成员、组循环
  // 照常续发下一张，用户眼里就是「点了取消没反应」。
  if (bubble._txRing) bubble._txRing.addEventListener("click", async () => {
    const mode = bubble._txRing.dataset.mode;
    if (mode === "failed") {
      // QA 240：接收侧点失败环给明确提示，不许装死（QA 239 补）
      if (m.sender !== "me") { showToast(I18N.t("conn.thisImageGroupWasSentByTheOtherSideAndCannotBeResentAskThemTo")); return; }
      if (!isViewingConnectedPeer() || (m.conversation_id && m.conversation_id !== state.connectedConvId)) {
        showToast(I18N.t("conn.cannotResendForInactivePeer"));
        return;
      }
      if (await showConfirm(I18N.t("file.resendTheWholeGroupOfImages", { length: items.length }), I18N.t("file.resendGroup"))) await doResend();
      return;
    }
    if (mode !== "progress" && mode !== "verify" && mode !== "queue") return;
    // #2：全员已终态时点取消 = 就地落定，不再对结束的传输发取消
    const gp = state.groupProgress[m.id];
    if (items.length && items.every((it) => {
      const s = gp && gp.states.get(it.msg_id);
      return s && TRANSFER_TERMINAL.includes(s);
    })) {
      const last = items[items.length - 1];
      updateGroupTransferState(m.id, last.msg_id, gp.states.get(last.msg_id), bubble);
      return;
    }
    await invoke("cancel_group", { groupId: m.id });
  });
  // #2 回放：组气泡迟建时按 groupProgress 记账补画聚合进度与终态
  // ⑥ v1.0.2：图组同病同修——全员已终态时不画聚合进度，终态用 replay
  // 口径同步落定（不闪「已完成」、不等 400ms）；仍有成员在飞时照旧
  // 画聚合进度（终态成员的已传字节已在账里，合计口径不变）。
  const gp0 = state.groupProgress[m.id];
  if (gp0) {
    // 气泡尚在构建（未进文档），逐个补画不可见；最终形态由状态回放
    // （replay 口径）落定：已完成的环直接收起、失败/取消静态呈现
    for (const [mid2, v] of gp0.members) {
      updateGroupProgress(m.id, mid2, v.received, v.total, bubble);
    }
    for (const [mid2, st] of gp0.states) updateGroupTransferState(m.id, mid2, st, bubble, true);
  }
}

function groupProg(gid) {
  if (!state.groupProgress[gid]) state.groupProgress[gid] = { members: new Map(), states: new Map() };
  return state.groupProgress[gid];
}
function groupBubbleOf(gid) {
  const row = document.querySelector(`[data-mid="${gid}"]`);
  return row ? row.querySelector(".bubble") : null;
}
/** 组进度聚合：成员各自的已传字节汇总成一条组进度。
 * bEl 可选：气泡尚在构建（未进文档）时由回放路径直接传入。 */
function updateGroupProgress(gid, memberMsgId, received, total, bEl) {
  const gp = groupProg(gid);
  gp.members.set(memberMsgId, { received, total });
  const b = bEl || groupBubbleOf(gid);
  if (!b) return;
  paintGroupRing(b, gid, false);
}
function updateGroupTransferState(gid, memberMsgId, tstate, bEl, replay) {
  const gp = groupProg(gid);
  gp.states.set(memberMsgId, tstate);
  const b = bEl || groupBubbleOf(gid);
  if (!b) return;
  if (tstate === "done") {
    // 任一成员完成即刷新组气泡（封面/已收图可能要换）
    if (b._showGroupCard) b._showGroupCard();
  }
  paintGroupRing(b, gid, replay);
}
/** 组圆环聚合绘制（#8）：进度按全组总字节；全员落定后按结果落环——
 * 全成=完成动效、有败=红环+小字说明、部分取消=环收起+小字计数+重试；
 * 有人校验且无人还在传=校验环；其余=总进度环（附已完成张数小字）。 */
function paintGroupRing(b, gid, replay) {
  const gp = groupProg(gid);
  let r = 0, t = 0;
  for (const v of gp.members.values()) { r += v.received; t += v.total; }
  // 总数以组内成员数为准（_gcount 为构建时定值；回退取 states 数，
  // 两者取大防个别成员只有进度没状态时被当不存在、提前误判落定）
  const total = Math.max(b._gcount || 0, gp.states.size);
  let done = 0, failed = 0, vfailed = 0, cancelled = 0, peerCancelled = 0, verifying = 0;
  for (const s of gp.states.values()) {
    if (s === "done") done++;
    else if (s === "verify_failed") { failed++; vfailed++; }
    else if (s === "failed" || s === "save_failed") failed++;
    else if (s === "cancelled") cancelled++;
    else if (s === "peer_cancelled") { cancelled++; peerCancelled++; }
    else if (s === "verifying") verifying++;
  }
  const settled = done + failed + cancelled;
  if (total > 0 && settled >= total) {
    if (failed > 0) {
      paintTxRing(b, "failed");
      paintTxNote(b, vfailed > 0 ? I18N.t("file.someImagesFailedVerificationTheFilesAreIncomplete") : (txMine(b) ? I18N.t("file.someImagesFailedToTransfer") : I18N.t("file.someImagesFailedToReceive")), true);
    } else if (done === total) {
      completeTxRing(b, replay);
      paintTxNote(b, "", false);
    } else {
      hideTxRing(b);
      // QA 240：整组取消文案按起因与侧给精确说法
      let ctext;
      if (peerCancelled > 0) {
        ctext = txMine(b)
          ? (done > 0 ? I18N.t("conn.theOtherSideCancelledReceivingImagesSent", { done: done, total: total }) : I18N.t("conn.theOtherSideCancelledReceiving"))
          : (done > 0 ? I18N.t("conn.theOtherSideCancelledSendingImagesReceived", { done: done, total: total }) : I18N.t("conn.theOtherSideCancelledSending"));
      } else if (!txMine(b)) {
        ctext = done > 0 ? I18N.t("file.receivingCancelledImagesReceived", { done: done, total: total }) : I18N.t("file.receivingCancelled");
      } else {
        ctext = done > 0 ? I18N.t("common.completedImagesTheRestWereCancelled", { done: done, total: total }) : I18N.t("common.cancelled");
      }
      paintTxNote(b, ctext, true);
    }
    return;
  }
  // 还在传 = 字节未满且状态没进校验/终态（queued 是已记账状态，
  // 别被它骗成「没在传」——有人排队时不许亮校验环，第三方评审采纳）
  const anyTransferring = [...gp.members.entries()].some(([mid, v]) => {
    if (v.received >= v.total) return false;
    const s = gp.states.get(mid);
    return s === undefined || s === "queued";
  });
  if (verifying > 0 && !anyTransferring) {
    paintTxRing(b, "verify");
  } else {
    paintTxRing(b, "progress", t ? Math.floor((r / t) * 100) : 0);
  }
  paintTxNote(b, done > 0 ? I18N.t("common.completedImages", { done: done, total: total }) : "", false);
}

/** 图片组右键菜单：查看、保存全部（按序 1、2、3…落到所选文件夹）、
 * 收藏/置顶/删除记录。容器与文件菜单共用 #file-menu。 */
function openGroupMenu(m, x, y) {
  const menu = $("file-menu");
  const items = parseManifest(m.body);
  menu.innerHTML = "";
  const entries = [
    [I18N.t("file.viewImages"), async () => {
      const files = await groupFilesOf(m.id);
      openImageViewer(items.map((it, i) => ({
        name: it.name,
        path: files[i] && files[i].exists ? files[i].path : null,
      })), 0);
    }],
    [I18N.t("file.saveAllImages"), async () => {
      const dir = await window.__TAURI__.dialog.open({ directory: true, multiple: false });
      if (!dir) return;
      const [ok, total] = await invoke("save_group_images", { messageId: m.id, dir });
      showToast(I18N.t("file.savedImagesToTheSelectedFolder", { ok: ok, total: total }));
    }],
    [state.favIds.has(m.id) ? I18N.t("tag.removeFromFavorites") : I18N.t("tag.favorite"), () => toggleMark(m.id, "favorite")],
    [state.pinIds.has(m.id) ? I18N.t("tag.unpin") : I18N.t("tag.pin"), () => toggleMark(m.id, "pin")],
    [I18N.t("common.deleteRecord"), async () => {
      await invoke("delete_message", { messageId: m.id });
      const row = document.querySelector(`[data-mid="${m.id}"]`);
      if (row) {
        row.remove();
        state.renderedChat.delete(m.id);
        state.renderedAi.delete(m.id);
      }
      showToast(I18N.t("file.recordDeletedTheFileItselfIsKept"));
    }],
  ];
  for (const [label, fn] of entries) {
    const b = document.createElement("button");
    b.textContent = label;
    if (label === I18N.t("common.deleteRecord")) b.className = "fm-danger";
    b.addEventListener("click", async () => {
      menu.classList.add("hidden");
      try { await fn(); } catch (e) { showToast(I18N.t("common.operationFailed") + e); }
    });
    menu.appendChild(b);
  }
  placeMenuAt(menu, x, y);
}

/** 文件气泡点击分流（v2.6.0）：文本/代码→内置文本查看器，图片→
 * 图片查看器，音视频→内置播放，PDF/Office→系统程序打开（本轮不做
 * 内置），其余与文件不存在时维持原文件菜单。 */
/** #1/#14 单张图片气泡（v2.6.2 定稿）：气泡即图片本体——透明底、
 * 零内边距、圆角 18、按原宽高比定尺寸（最大 320）；状态（发送中/
 * 校验中）与文件气泡统一走气泡外圆环（QA 237 用户定版，旧贴下沿
 * 4px 细条 + 图角小胶囊已废除）；校验失败时照片不展示，只给紧凑
 * 失败卡（文件名+失败+重试）。
 * 未落盘（接收中/未验）不出预览，保持文件卡原样等传输事件补挂。 */
async function attachImagePhoto(bubble, messageId) {
  if (bubble.dataset.photoDone) return;
  let info = null;
  try { info = await invoke("file_info", { messageId }); } catch (_) { return; }
  if (!info || !info.exists || !info.path) return;
  if (!isImageExt(fileExt(info.name || ""))) return;
  if (!bubble.isConnected || bubble.dataset.photoDone) return;
  bubble.dataset.photoDone = "1";
  bubble.classList.add("img-bubble");
  const row = bubble.closest(".msg-row");
  if (row) row.classList.add("img-row");
  const inner = bubble.querySelector(".file-card-inner");
  if (inner) inner.classList.add("hidden");
  // QA 237：气泡变图片本体后圆环不退场——单张图片进度与文件统一
  // 走气泡外圆环；重试按钮留在气泡外小字行，失败时由
  // paintTransferState 亮出
  const wrap = document.createElement("div");
  wrap.className = "img-wrap";
  wrap.innerHTML = `<img class="img-photo" alt="" draggable="false">
    <div class="img-fail hidden"><span class="img-fail-name"></span><span class="img-fail-text">${I18N.t("file.verificationFailedTheFileIsIncomplete")}</span></div>`;
  bubble.insertBefore(wrap, bubble.firstChild);
  bubble._imgWrap = wrap;
  wrap.querySelector(".img-fail-name").textContent = info.name || "";
  const img = wrap.querySelector(".img-photo");
  const applyImgSize = () => {
    const nw = img.naturalWidth || 4, nh = img.naturalHeight || 3;
    const scale = Math.min(320 / nw, 320 / nh, 1);
    wrap.style.width = Math.max(72, Math.round(nw * scale)) + "px";
    wrap.style.height = Math.max(54, Math.round(nh * scale)) + "px";
  };
  img.addEventListener("load", applyImgSize);
  img.addEventListener("error", () => { wrap.classList.add("img-broken"); });
  try {
    img.src = await assetUrl(info.path);
    // #6：缓存图已 complete 时 load 可能不再来，立即定尺寸防高度错位
    if (img.complete && img.naturalWidth) applyImgSize();
  } catch (_) { /* 保持占位 */ }
}

/** 旧名兼容：传输完成事件仍以 attachImagePreview 名义补挂图片。 */
async function attachImagePreview(bubble, messageId) {
  return attachImagePhoto(bubble, messageId);
}

async function openFileSmart(m, x, y) {
  let info = null;
  try { info = await invoke("file_info", { messageId: m.id }); } catch (_) { /* 忽略 */ }
  if (!info || !info.exists || !info.path) { openFileMenu(m.id, x, y); return; }
  const ext = fileExt(info.name || m.body);
  if (TEXT_EXTS.has(ext)) { openTextViewer(info, m.id); return; }
  if (isImageExt(ext)) { openImageViewer([{ name: info.name, path: info.path }], 0); return; }
  if (VIDEO_EXTS.includes(ext) || AUDIO_EXTS.includes(ext)) { openMediaViewer(info, ext); return; }
  if (ext === "pdf" || OFFICE_EXTS.includes(ext)) {
    try { await invoke("open_file", { path: info.path }); }
    catch (e) { showToast(I18N.t("common.failedToOpen") + humanizeWsaError(e)); }
    return;
  }
  openFileMenu(m.id, x, y);
}

// ---------- 查看器外壳 ----------
let viewerMode = null; // "text" | "image" | "media"
function showViewer(mode, title, sub) {
  viewerMode = mode;
  $("viewer").classList.remove("hidden");
  $("viewer-title").textContent = title || "";
  $("viewer-sub").textContent = sub || "";
  $("viewer-text").classList.toggle("hidden", mode !== "text");
  $("viewer-image").classList.toggle("hidden", mode !== "image");
  $("viewer-media").classList.toggle("hidden", mode !== "media");
  $("viewer-tools").classList.toggle("hidden", mode !== "text");
  viewerRenameHide();
  closeViewerFmtMenu();
}
function closeViewer() {
  viewerRenameHide();
  closeViewerFmtMenu();
  // QA 354 / v1.4.2：查看器模式（独立窗口）下关闭即关窗；若命令失败则回落窗口 API 兜底。
  if (window.__VIEWER_REQ__) {
    invoke("close_viewer_window").catch(() => {
      window.__TAURI__?.window?.getCurrentWindow?.().close?.().catch?.(() => {});
    });
    return;
  }
  $("viewer").classList.add("hidden");
  // 关闭即释放：停播并摘掉媒体/图片源，文本模型整体丢弃
  for (const id of ["viewer-video", "viewer-audio"]) {
    const el = $(id);
    try { el.pause(); el.removeAttribute("src"); el.load(); } catch (_) { /* 忽略 */ }
  }
  $("viewer-img").removeAttribute("src");
  tvReset();
  IV.items = [];
  viewerMode = null;
}
$("viewer-close").addEventListener("click", closeViewer);
// QA 354 / v1.4.2：顶栏“弹出”按钮——把当前文本弹到独立系统窗口（可拖到副屏边看边聊），
// 防连点重复建窗，同时携带主题、来源消息、滚动位置与查找词无缝交接；建窗失败保持遮罩打开。
let viewerPopoutInFlight = false;
$("viewer-popout").addEventListener("click", async () => {
  if (viewerPopoutInFlight || viewerMode !== "text" || !TV.path) return;
  const btn = $("viewer-popout");
  viewerPopoutInFlight = true;
  if (btn) btn.disabled = true;
  try {
    const sc = $("viewer-scroll");
    const findOpen = !$("viewer-findbar").classList.contains("hidden");
    await invoke("open_viewer_window", {
      path: TV.path,
      name: TV.name,
      theme: themePref(),
      msgId: TV.msgId || null,
      scrollTop: (!TV.transformed && sc) ? sc.scrollTop : 0,
      findQ: (findOpen && TV.findQ) ? TV.findQ : null,
    });
    closeViewer();
  } catch (e) {
    showToast(I18N.t("viewer.popOutFailed", { v: String(e) }));
  } finally {
    viewerPopoutInFlight = false;
    if (btn) btn.disabled = false;
  }
});
document.addEventListener("keydown", (e) => {
  if ($("viewer").classList.contains("hidden")) return;
  if (e.key === "Escape") {
    if (viewerMode === "text" && !$("viewer-fmt-menu").classList.contains("hidden")) {
      closeViewerFmtMenu();
      return;
    }
    if (viewerMode === "text" && !$("viewer-rename-wrap").classList.contains("hidden")) {
      viewerRenameHide();
      return;
    }
    if (viewerMode === "text" && !$("viewer-findbar").classList.contains("hidden")) {
      closeFindBar();
      return;
    }
    closeViewer();
    return;
  }
  if (viewerMode === "image") {
    if (e.key === "ArrowLeft") ivStep(-1);
    else if (e.key === "ArrowRight") ivStep(1);
  } else if (viewerMode === "text") {
    tvKeys(e);
  }
});

// ---------- 图片查看器 ----------
const IV = { items: [], idx: 0, scale: 1, rot: 0, tx: 0, ty: 0, fitScale: 1, natural: { w: 0, h: 0 } };
async function openImageViewer(items, idx) {
  IV.items = items || [];
  IV.idx = Math.max(0, Math.min(idx || 0, IV.items.length - 1));
  showViewer(
    "image",
    IV.items.length > 1 ? I18N.t("file.imageGroupImages", { length: IV.items.length }) : (IV.items[0] ? IV.items[0].name : I18N.t("file.image")),
    ""
  );
  await ivShow();
}
async function ivShow() {
  const it = IV.items[IV.idx];
  const img = $("viewer-img");
  $("vi-count").textContent = IV.items.length > 1 ? `${IV.idx + 1} / ${IV.items.length}` : "";
  $("viewer-img-prev").classList.toggle("hidden", IV.items.length <= 1);
  $("viewer-img-next").classList.toggle("hidden", IV.items.length <= 1);
  $("viewer-sub").textContent = it ? it.name : "";
  $("viewer-title").textContent = IV.items.length > 1 ? I18N.t("file.imageGroupImages", { length: IV.items.length }) : (it ? it.name : I18N.t("file.image"));
  IV.rot = 0; IV.tx = 0; IV.ty = 0; IV.scale = 1;
  img.removeAttribute("src");
  if (!it || !it.path) { $("vi-zoom").textContent = I18N.t("viewer.fileNotReadyReceivingMayNotHaveFinishedOrItWasMoved"); return; }
  $("vi-zoom").textContent = "";
  try { img.src = await assetUrl(it.path); }
  catch (_) { $("vi-zoom").textContent = I18N.t("viewer.failedToLoadTheImage"); }
}
function ivFit() {
  const stage = $("viewer-img-stage");
  const { w, h } = IV.natural;
  if (!w || !h || !stage.clientWidth) return;
  const swap = IV.rot % 180 !== 0;
  const ew = swap ? h : w, eh = swap ? w : h;
  const sw = Math.max(50, stage.clientWidth - 24), sh = Math.max(50, stage.clientHeight - 24);
  IV.fitScale = ew <= sw && eh <= sh ? 1 : Math.min(sw / ew, sh / eh);
  IV.scale = IV.fitScale;
  IV.tx = 0; IV.ty = 0;
  ivApply();
}
function ivApply() {
  $("viewer-img").style.transform =
    `translate(${IV.tx}px, ${IV.ty}px) rotate(${IV.rot}deg) scale(${IV.scale})`;
  $("vi-zoom").textContent = `${Math.round(IV.scale * 100)}%`;
}
function ivStep(d) {
  if (IV.items.length < 2) return;
  IV.idx = (IV.idx + d + IV.items.length) % IV.items.length;
  ivShow();
}
$("viewer-img").addEventListener("load", () => {
  IV.natural = { w: $("viewer-img").naturalWidth, h: $("viewer-img").naturalHeight };
  ivFit();
});
$("vi-fit").addEventListener("click", () => ivFit());
$("vi-actual").addEventListener("click", () => { IV.scale = 1; IV.tx = 0; IV.ty = 0; ivApply(); });
$("vi-rotl").addEventListener("click", () => { IV.rot = (IV.rot + 270) % 360; ivFit(); });
$("vi-rotr").addEventListener("click", () => { IV.rot = (IV.rot + 90) % 360; ivFit(); });
$("viewer-img-prev").addEventListener("click", () => ivStep(-1));
$("viewer-img-next").addEventListener("click", () => ivStep(1));
// ⑱ 复制图片：复制当前显示的这一张（组内翻页跟随 IV.idx），走后端
// 原生通道（按路径读图→解码→arboard 写图），不依赖浏览器剪贴板 API
$("vi-copy").addEventListener("click", async () => {
  const it = IV.items[IV.idx];
  if (!it || !it.path) { showToast(I18N.t("viewer.theImageFileIsNotReadyAndCannotBeCopied")); return; }
  try {
    const size = await invoke("copy_image_clipboard", { path: it.path });
    showToast(I18N.t("viewer.imageCopiedToClipboard", { size: size }));
  } catch (e) { showToast(humanizeWsaError(e)); }
});
{
  const stage = $("viewer-img-stage");
  stage.addEventListener("wheel", (e) => {
    if (viewerMode !== "image") return;
    e.preventDefault();
    IV.scale = Math.max(0.05, Math.min(20, IV.scale * (e.deltaY < 0 ? 1.12 : 0.89)));
    ivApply();
  }, { passive: false });
  stage.addEventListener("dblclick", () => {
    if (Math.abs(IV.scale - IV.fitScale) < 0.01) {
      IV.scale = 1; IV.tx = 0; IV.ty = 0; ivApply();
    } else ivFit();
  });
  let drag = null;
  stage.addEventListener("pointerdown", (e) => {
    if (e.target.closest("button")) return;
    drag = { x: e.clientX, y: e.clientY, tx: IV.tx, ty: IV.ty };
    stage.setPointerCapture(e.pointerId);
  });
  stage.addEventListener("pointermove", (e) => {
    if (!drag) return;
    IV.tx = drag.tx + (e.clientX - drag.x);
    IV.ty = drag.ty + (e.clientY - drag.y);
    ivApply();
  });
  stage.addEventListener("pointerup", () => { drag = null; });
  stage.addEventListener("pointercancel", () => { drag = null; });
}

// ---------- 音视频（WebView 自带播放，播不了给系统打开兜底） ----------
let mediaPath = null;
async function openMediaViewer(info, ext) {
  mediaPath = info.path;
  showViewer("media", info.name, fmtSize(info.size));
  const isVideo = VIDEO_EXTS.includes(ext);
  const vel = $("viewer-video"), ael = $("viewer-audio");
  vel.classList.toggle("hidden", !isVideo);
  ael.classList.toggle("hidden", isVideo);
  $("viewer-media-err").classList.add("hidden");
  try {
    const el = isVideo ? vel : ael;
    el.src = await assetUrl(info.path);
    el.play().catch(() => { /* 自动播放被拦时用户可手动点播放 */ });
  } catch (_) {
    $("viewer-media-err").classList.remove("hidden");
  }
}
for (const id of ["viewer-video", "viewer-audio"]) {
  $(id).addEventListener("error", () => {
    if (viewerMode === "media") $("viewer-media-err").classList.remove("hidden");
  });
}
$("viewer-media-open").addEventListener("click", async () => {
  if (mediaPath) {
    try { await invoke("open_file", { path: mediaPath }); }
    catch (e) { showToast(I18N.t("common.failedToOpen") + humanizeWsaError(e)); }
  }
});

// ---------- 文本/代码查看器 ----------
// 红线落实：①秒开——先把原文第一屏以纯文本渲染出来，高亮随后补；
// ②大文件不卡——虚拟滚动只渲染可视行（±10 行缓冲）；③选择/复制
// 走数据层——内存持全文与行偏移表，选区是 {行,列} 模型，与渲染了
// 多少行无关，Ctrl+A 全选、Ctrl+C 复制选区都按模型算；④高亮——
// 小文件（≤4000 行）打开即全量算完，大文件只算可视区及滚动预取，
// 结果只缓存视区附近（上限约 6000 行），不全量缓存。
const TV = {
  name: "", path: "", msgId: null, origText: "", text: "", lines: [], starts: [],
  encoding: "", lang: "text", origLang: "text", ext: "",
  sel: null, hl: new Map(), stateAt: null, chW: 8,
  findQ: "", findHits: [], findPos: -1, transformed: null,
};
const TV_LINE_H = 20;
const TV_FULL_HL = 4000;
const TV_FONT = '13px ui-monospace, "Cascadia Mono", Consolas, Menlo, monospace';

function tvReset() {
  TV.degraded = false;
  TV.text = ""; TV.origText = ""; TV.lines = []; TV.starts = [];
  TV.sel = null; TV.hl.clear(); TV.stateAt = null;
  TV.findQ = ""; TV.findHits = []; TV.findPos = -1; TV.transformed = null;
  $("viewer-lines").innerHTML = "";
  $("viewer-gutter").innerHTML = "";
  $("viewer-spacer").style.height = "";
  $("viewer-gutter").style.height = "";
  $("viewer-lines").style.paddingTop = "";
  $("viewer-gutter").style.paddingTop = "";
  $("viewer-banner").classList.add("hidden");
  $("viewer-findbar").classList.add("hidden");
  $("viewer-find-input").value = "";
  $("viewer-find-count").textContent = "";
}

function base64ToBytes(b64) {
  const bin = atob(b64);
  const bytes = new Uint8Array(bin.length);
  for (let i = 0; i < bin.length; i++) bytes[i] = bin.charCodeAt(i);
  return bytes;
}
/** 编码识别：BOM 优先；UTF-8 严格解码成功即 UTF-8，否则 GBK。 */
function decodeTextBytes(bytes) {
  if (bytes.length >= 3 && bytes[0] === 0xef && bytes[1] === 0xbb && bytes[2] === 0xbf) {
    return { text: new TextDecoder("utf-8").decode(bytes.subarray(3)), enc: "UTF-8" };
  }
  if (bytes.length >= 2 && bytes[0] === 0xff && bytes[1] === 0xfe) {
    return { text: new TextDecoder("utf-16le").decode(bytes), enc: "UTF-16" };
  }
  if (bytes.length >= 2 && bytes[0] === 0xfe && bytes[1] === 0xff) {
    return { text: new TextDecoder("utf-16be").decode(bytes), enc: "UTF-16" };
  }
  // 严格链（v2.6.1）：整文件严格 UTF-8 → 严格 GBK → 有损兜底。
  // v2.6.0 是「严格 UTF-8 失败就直接 GBK 有损」：UTF-8 文件只要混进
  // 个别坏字节，整篇正常中文会被 GBK 误读成乱码（⑧「例」变 �� 一类）。
  // 兜底时两种有损解码都试，按替换符数量取少者（并列取 UTF-8）：
  // 坏字节只坏它自己那一两个字，不再连累全文。
  try {
    return { text: new TextDecoder("utf-8", { fatal: true }).decode(bytes), enc: "UTF-8" };
  } catch (_) { /* 不是纯 UTF-8，继续严格 GBK */ }
  try {
    return { text: new TextDecoder("gbk", { fatal: true }).decode(bytes), enc: "GBK" };
  } catch (_) { /* 也不是纯 GBK，进有损兜底 */ }
  // 有损兜底的判据不能只比替换符个数：UTF-8 文件坏一两个字节时，
  // GBK 有损解码反而可能替换符更少、却把全篇读成错字（实测翻车）。
  // 先估 UTF-8 损坏字节数：损坏很小（≤3 字节，约一个字的量级）说明
  // 本体就是 UTF-8、只坏了个别字 → UTF-8 有损；损坏大说明本体不是
  // UTF-8 → 再比两种有损解码的替换符个数，少者胜（并列取 UTF-8）。
  if (utf8DamageCount(bytes) <= 3) {
    return { text: new TextDecoder("utf-8").decode(bytes), enc: "UTF-8" };
  }
  const lossyUtf8 = new TextDecoder("utf-8").decode(bytes);
  const lossyGbk = new TextDecoder("gbk").decode(bytes);
  const badCount = (s) => (s.match(/�/g) || []).length;
  if (badCount(lossyGbk) < badCount(lossyUtf8)) {
    return { text: lossyGbk, enc: "GBK" };
  }
  return { text: lossyUtf8, enc: "UTF-8" };
}

// 估算字节流按 UTF-8 解读时的损坏字节数（不合规序列按字节计）。
// 只做损坏量级估计，不做严格校验（过长编码等细节不究）。
function utf8DamageCount(bytes) {
  let i = 0, dmg = 0;
  while (i < bytes.length) {
    const b = bytes[i];
    if (b < 0x80) { i++; continue; }
    let need = 0;
    if (b >= 0xc2 && b <= 0xdf) need = 1;
    else if (b >= 0xe0 && b <= 0xef) need = 2;
    else if (b >= 0xf0 && b <= 0xf4) need = 3;
    else { dmg++; i++; continue; }
    let ok = true;
    for (let k = 1; k <= need; k++) {
      const c = bytes[i + k];
      if (c === undefined || c < 0x80 || c > 0xbf) { ok = false; break; }
    }
    if (ok) i += need + 1; else { dmg++; i++; }
  }
  return dmg;
}

function tvShowError(text) {
  $("viewer-sub").textContent = "";
  $("viewer-lines").innerHTML = `<div class="tv-error">${esc(text)}</div>`;
  $("viewer-gutter").innerHTML = "";
  $("viewer-status").textContent = text;
}

async function openTextViewer(info, msgId) {
  showViewer("text", info.name, I18N.t("viewer.loading"));
  tvReset();
  TV.name = info.name;
  // QA 354：记住文件路径——顶栏“弹出”按钮要把它传给新窗口。
  TV.path = info.path;
  // #8：记住来源消息 id——查看器改名要落到这条消息的文件身份上；
  // 没有来源消息（如 AI 附件）时不给改名入口
  TV.msgId = msgId || null;
  $("viewer-rename-btn").classList.toggle("hidden", !TV.msgId);
  viewerRenameHide();
  let data;
  try {
    data = await invoke("read_text_file", { path: info.path });
  } catch (e) {
    const msg = String(e);
    const errText = msg.startsWith("TOO_LARGE")
      ? I18N.t("viewer.theFileIsTooLargeOver100MbItHasBeenLocatedInTheFolderPleaseUseA")
      : (I18N.t("common.failedToOpen") + humanizeWsaError(msg));
    if (msg.startsWith("TOO_LARGE")) {
      // #9：超 100MB 的文本也不许回退系统打开（脚本类会变执行）——
      // 只在文件夹中定位，明示原因。
      try { await invoke("reveal_file", { path: info.path }); } catch (_) { /* 忽略 */ }
    }
    if (window.__VIEWER_REQ__) {
      // v1.4.2：独立查看器窗口读档失败时不立即自毁窗口（否则用户根本看不到错误），
      // 直接在查看器内展示错误原因，用户可正常关窗。
      tvShowError(errText);
      showToast(errText);
    } else {
      closeViewer();
      showToast(errText);
    }
    return false;
  }
  TV.degraded = !!data.degraded;
  if (TV.degraded) showToast(I18N.t("viewer.theFileIsLargeItWasOpenedInPlainTextModeSyntaxHighlightingOff"));
  const dec = decodeTextBytes(base64ToBytes(data.base64));
  TV.origText = dec.text.replace(/\r\n/g, "\n").replace(/\r/g, "\n");
  TV.encoding = dec.enc;
  TV.ext = fileExt(info.name);
  TV.lang = langOfExt(TV.ext);
  // ⑨ 围栏文件（v2.6.1）：内容首行恰为 ```<lang> 时，这是从 AI 回答/
  // 文档里整段存下来的代码块——围栏是包装不是正文：去掉首尾围栏行、
  // 用围栏语言高亮。否则顶部会多出一行光秃秃的「python」，正文首行
  // （如 shebang）反而被挤下去（2026-11-21 用户实报）。
  const fence = TV.origText.match(/^```([A-Za-z0-9+#-]*)\s*\n/);
  if (fence) {
    TV.origText = TV.origText.slice(fence[0].length).replace(/\n?```[ \t]*\n?$/, "");
    TV.lang = langOfFence(fence[1]) || TV.lang;
  }
  TV.origLang = TV.lang;
  $("viewer-sub").textContent = `${fmtSize(data.size)} · ${dec.enc}`;
  tvSetText(TV.origText);
  return true;
}

// 围栏语言名 → 查看器内部高亮语言键（langOfExt 的表）；认不出返回 null，
// 调用方保留按扩展名定的语言。
function langOfFence(name) {
  const n = (name || "").toLowerCase();
  const map = {
    python: "py", py: "py",
    rust: "rust", rs: "rust",
    javascript: "js", js: "js", typescript: "js", ts: "js",
    c: "c", cpp: "c", "c++": "c", java: "c", cs: "c", php: "c", kt: "c",
    go: "go", golang: "go",
    json: "json",
    sql: "sql", magicapi: "ms", magic: "ms", magicscript: "ms", ms: "ms",
    html: "markup", xml: "markup", svg: "markup", vue: "markup",
    css: "css", scss: "css",
    sh: "shell", bash: "shell", shell: "shell", zsh: "shell",
  };
  return map[n] || null;
}

function tvSetText(text) {
  TV.text = text;
  TV.lines = text.split("\n");
  TV.starts = new Array(TV.lines.length);
  let off = 0;
  for (let i = 0; i < TV.lines.length; i++) {
    TV.starts[i] = off;
    off += TV.lines[i].length + 1;
  }
  TV.sel = null;
  TV.hl.clear();
  TV.stateAt = TV.lines.length <= TV_FULL_HL ? new Array(TV.lines.length + 1) : null;
  TV.findHits = []; TV.findPos = -1;
  const sc = $("viewer-scroll");
  sc.scrollTop = 0;
  sc.scrollLeft = 0;
  tvMeasureCh();
  tvRender(); // 第一屏先出原文（无高亮），不等排版
  if (TV.lines.length <= TV_FULL_HL) {
    tvHighlightRange(0, TV.lines.length);
    tvRender();
  } else {
    tvEnsureHlVisible();
  }
  // v1.4.2：新弹出窗口首帧可能尚未完成布局（clientHeight === 0），下一帧补渲一次避免白屏。
  if (!sc.clientHeight) {
    requestAnimationFrame(() => {
      if (viewerMode === "text" && TV.lines.length) {
        tvRender();
        tvEnsureHlVisible();
      }
    });
  }
  // 查找栏若正开着（如格式化/切回原文/改名后），按新正文重算命中与计数，不留过期高亮。
  if (!$("viewer-findbar").classList.contains("hidden") && $("viewer-find-input").value) {
    tvFindRun();
  }
  tvStatus();
}

let tvCanvas = null;
let tvCtx = null;
function tvMeasureCh() {
  if (!tvCanvas) {
    tvCanvas = document.createElement("canvas");
    tvCtx = tvCanvas.getContext("2d");
  }
  tvCtx.font = TV_FONT;
  TV.chW = tvCtx.measureText("0").width || 7.8;
  tvCharWCache.clear();
}
/** 任意子串的真实像素宽（QA 257）：等宽字体里中文占双宽，
 * 「字数 × 单字宽」会把选区衬底算短一截（日志行实锤：选区
 * 尾巴没颜色、计数却算进去了）——衬底几何一律按原文实测。 */
function tvStrW(s) {
  if (!s) return 0;
  if (!tvCtx) tvMeasureCh();
  return tvCtx.measureText(s).width;
}
const tvCharWCache = new Map();
function tvCharW(ch) {
  let w = tvCharWCache.get(ch);
  if (w === undefined) {
    if (!tvCtx) tvMeasureCh();
    w = tvCtx.measureText(ch).width;
    if (tvCharWCache.size < 8192) tvCharWCache.set(ch, w);
  }
  return w;
}

function tvRender() {
  const sc = $("viewer-scroll");
  if (!TV.lines.length || !sc.clientHeight) return;
  const total = TV.lines.length;
  $("viewer-spacer").style.height = total * TV_LINE_H + "px";
  $("viewer-gutter").style.height = total * TV_LINE_H + "px";
  const first = Math.max(0, Math.floor(sc.scrollTop / TV_LINE_H) - 10);
  const visCount = Math.ceil(sc.clientHeight / TV_LINE_H) + 20;
  const last = Math.min(total, first + visCount);
  const linesEl = $("viewer-lines"), gutEl = $("viewer-gutter");
  linesEl.style.paddingTop = first * TV_LINE_H + "px";
  gutEl.style.paddingTop = first * TV_LINE_H + "px";
  let lh = "", gh = "";
  for (let i = first; i < last; i++) {
    gh += `<div class="tv-num">${i + 1}</div>`;
    lh += `<div class="tv-line">${tvLineHtml(i)}</div>`;
  }
  linesEl.innerHTML = lh;
  gutEl.innerHTML = gh;
  // QA 368：高亮矩形位置改走 CSSOM——内联 style="left/width" 会被 P0-2 的 CSP
  //（style-src 含 <style> 哈希后 'unsafe-inline' 失效）拦截，矩形归零宽不可见；
  // data-l/data-w 只传数值，位置由 CSSOM 落到 style，不受 CSP 影响。
  for (const r of linesEl.querySelectorAll(".tv-rect")) {
    r.style.left = r.dataset.l + "px";
    r.style.width = r.dataset.w + "px";
  }
}

/** 一行的 HTML：语法色（缓存或纯文本）+ 选区/查找命中的矩形衬底
 * （等宽字体按列定位，只加衬底不改布局，高亮不跳动）。 */
function tvLineHtml(i) {
  const rects = [];
  const line = TV.lines[i];
  const sel = normSel();
  if (sel && i >= sel.a.l && i <= sel.f.l) {
    const from = i === sel.a.l ? sel.a.c : 0;
    const to = i === sel.f.l ? sel.f.c : line.length;
    if (to > from) {
      rects.push(`<span class="tv-rect sel" data-l="${tvStrW(line.slice(0, from))}" data-w="${tvStrW(line.slice(from, to))}"></span>`);
    }
  }
  if (TV.findQ) {
    // 命中衬底的 left 逐段累加实测（每段只量一次），避免每个
    // 命中都从行首量一遍、在超长行上叠成平方级（评审意见）；
    // 重叠命中（at 回退）才回退整段实测。
    const hitW = tvStrW(TV.findQ);
    const curHit = (TV.findPos >= 0 && TV.findPos < TV.findHits.length) ? TV.findHits[TV.findPos] : null;
    let at = line.indexOf(TV.findQ);
    let measuredTo = 0, accW = 0;
    while (at >= 0) {
      let left;
      if (at >= measuredTo) {
        accW += tvStrW(line.slice(measuredTo, at));
        left = accW;
        accW += hitW;
        measuredTo = at + TV.findQ.length;
      } else {
        left = tvStrW(line.slice(0, at));
      }
      const isCur = curHit && curHit.l === i && curHit.c === at;
      rects.push(`<span class="tv-rect hit${isCur ? " hit-cur" : ""}" data-l="${left}" data-w="${hitW}"></span>`);
      at = line.indexOf(TV.findQ, at + 1);
    }
  }
  const body = TV.degraded ? esc(TV.lines[i]) : (TV.hl.get(i) ?? esc(TV.lines[i]));
  return rects.join("") + `<span class="tv-code">${body}</span>`;
}

let tvScrollRaf = 0;
function tvScheduleViewportRender() {
  if (tvScrollRaf) return;
  tvScrollRaf = requestAnimationFrame(() => {
    tvScrollRaf = 0;
    if (viewerMode !== "text" || !TV.lines.length) return;
    tvRender();
    tvEnsureHlVisible();
  });
}
$("viewer-scroll").addEventListener("scroll", () => {
  closeViewerFmtMenu();
  tvScheduleViewportRender();
});
// v1.4.2：窗口缩放/最大化/首帧排版落定后立即补渲可视区，消除下半窗空白或弹出首帧白屏。
if (typeof ResizeObserver !== "undefined") {
  const _tvScrollEl = $("viewer-scroll");
  if (_tvScrollEl) new ResizeObserver(() => {
    if (!isWindowMinimizedOrHidden()) tvScheduleViewportRender();
  }).observe(_tvScrollEl);
}
window.addEventListener("resize", () => {
  if (!isWindowMinimizedOrHidden() && viewerMode === "text" && TV.lines.length) tvScheduleViewportRender();
});
/** 大文件：只给可视区（上下各扩一屏）补高亮，其余滚动到了再算。 */
function tvEnsureHlVisible() {
  if (TV.lines.length <= TV_FULL_HL) return;
  const sc = $("viewer-scroll");
  const first = Math.max(0, Math.floor(sc.scrollTop / TV_LINE_H) - 40);
  const last = Math.min(
    TV.lines.length,
    first + Math.ceil(sc.clientHeight / TV_LINE_H) + 80
  );
  let need = false;
  for (let i = first; i < last; i++) {
    if (!TV.hl.has(i)) { need = true; break; }
  }
  if (need) {
    tvHighlightRange(first, last);
    tvRender();
  }
}

/** 把 [from, to) 行逐行着色进缓存。小文件全量时经 stateAt 精确接续
 * 跨行状态（块注释/模板串）；大文件分片时每片从默认状态起算，片头
 * 个别行可能短暂色差——轻量取舍，不影响内容与布局。 */
function tvHighlightRange(from, to) {
  let st = { block: false, tpl: false };
  if (from > 0 && TV.stateAt && TV.stateAt[from]) st = TV.stateAt[from];
  for (let i = from; i < to; i++) {
    if (TV.stateAt) TV.stateAt[i] = st;
    const r = tvTokenizeLine(TV.lines[i], TV.lang, st);
    TV.hl.set(i, r.html);
    st = r.st;
  }
  if (TV.stateAt) TV.stateAt[to] = st;
  if (TV.hl.size > 6000) {
    const mid = Math.floor((from + to) / 2);
    for (const k of [...TV.hl.keys()]) {
      if (Math.abs(k - mid) > 3000) TV.hl.delete(k);
    }
  }
}

// ---------- 轻量语法高亮（手写逐行状态机，零依赖、几 KB） ----------
const TV_KW = {
  js: "break case catch class const continue debugger default delete do else export extends finally for function if import in instanceof let new return super switch this throw try typeof var void while with yield async await static get set of null undefined true false",
  rust: "as async await break const continue crate dyn else enum extern false fn for if impl in let loop match mod move mut pub ref return self Self static struct super trait true type unsafe use where while",
  py: "and as assert async await break class continue def del elif else except finally for from global if import in is lambda nonlocal not or pass raise return try while with yield True False None print",
  c: "auto break case char const continue default do double else enum extern float for goto if inline int long register restrict return short signed sizeof static struct switch typedef union unsigned void volatile while bool true false null nullptr namespace public private protected class template typename virtual friend this new delete try catch throw final extends implements interface package void",
  go: "break case chan const continue default defer else fallthrough for func go goto if import interface map package range return select struct switch type var true false nil",
  sql: "select from where group by order having limit offset join left right inner outer full on union all insert into update delete create table alter drop values set and or not null as in is like between exists case when then else end distinct primary key foreign references index view trigger",
  ms: "import var let const return if else for while do break continue function true false null undefined exit try catch throw new in of this async await",
};
function langOfExt(ext) {
  if (["js", "mjs", "jsx", "ts", "tsx"].includes(ext)) return "js";
  if (ext === "rs") return "rust";
  if (ext === "py") return "py";
  if (ext === "sql") return "sql";
  if (ext === "ms") return "ms";
  if (["java", "c", "h", "cpp", "hpp", "cc", "cs", "kt", "swift", "scala", "php"].includes(ext)) return "c";
  if (ext === "go") return "go";
  if (ext === "json") return "json";
  if (["html", "htm", "xml", "svg", "vue"].includes(ext)) return "markup";
  if (ext === "css" || ext === "scss") return "css";
  if (["sh", "bash", "zsh"].includes(ext)) return "shell";
  return "text";
}

function tvTokenizeLine(line, lang, st) {
  if (lang === "text") return { html: esc(line), st };
  if (lang === "json") return { html: tvTokenizeJson(line), st };
  if (lang === "markup") return { html: tvTokenizeMarkup(line), st };
  const lineComment = lang === "py" || lang === "shell" ? "#" : lang === "sql" ? "--" : "//";
  const kw = TV_KW[lang] ? new Set(TV_KW[lang].split(" ")) : null;
  let out = "", i = 0;
  const n = line.length;
  let plain = "";
  const flush = () => { if (plain) { out += esc(plain); plain = ""; } };
  const push = (txt, cls) => { flush(); out += `<span class="${cls}">${esc(txt)}</span>`; };
  if (st.block) {
    const end = line.indexOf("*/");
    if (end < 0) { out += `<span class="tk-com">${esc(line)}</span>`; return { html: out, st }; }
    out += `<span class="tk-com">${esc(line.slice(0, end + 2))}</span>`;
    i = end + 2;
    st = { block: false, tpl: st.tpl };
  }
  if (st.tpl) {
    let j = i;
    while (j < n) {
      if (line[j] === "\\") { j += 2; continue; }
      if (line[j] === "`") break;
      j++;
    }
    if (j >= n) { out += `<span class="tk-str">${esc(line.slice(i))}</span>`; return { html: out, st }; }
    out += `<span class="tk-str">${esc(line.slice(i, j + 1))}</span>`;
    i = j + 1;
    st = { block: st.block, tpl: false };
  }
  while (i < n) {
    const ch = line[i];
    if (lang !== "css" && line.startsWith(lineComment, i)) {
      push(line.slice(i), "tk-com");
      i = n;
      break;
    }
    if (line.startsWith("/*", i)) {
      const end = line.indexOf("*/", i + 2);
      if (end < 0) {
        push(line.slice(i), "tk-com");
        st = { block: true, tpl: st.tpl };
        i = n;
        break;
      }
      push(line.slice(i, end + 2), "tk-com");
      i = end + 2;
      continue;
    }
    if (ch === '"' || ch === "'" || (ch === "`" && lang === "js")) {
      const q = ch;
      let j = i + 1;
      while (j < n) {
        if (line[j] === "\\") { j += 2; continue; }
        if (line[j] === q) break;
        j++;
      }
      if (j >= n) {
        push(line.slice(i), "tk-str");
        if (q === "`") st = { block: st.block, tpl: true };
        i = n;
        break;
      }
      push(line.slice(i, j + 1), "tk-str");
      i = j + 1;
      continue;
    }
    if (ch >= "0" && ch <= "9" && !/[\w$]/.test(plain.slice(-1))) {
      let j = i;
      while (j < n && /[\w.]/.test(line[j])) j++;
      push(line.slice(i, j), "tk-num");
      i = j;
      continue;
    }
    if (/[A-Za-z_$]/.test(ch) || ch.charCodeAt(0) > 127) {
      // 词扫描必须认 Unicode 字母/数字：v2.6.0 及更早内层只认 ASCII \w，
      // 中文标识符/裸中文行进来后 j 一步不进、i 原地死循环把界面冻死
      // （2026-11-21 真机「所有代码文件打开都卡死」根因）。再加兜底：
      // 本分支结束时游标未前进则强制吃掉一个字符，任何输入都不许
      // 原地踏步。
      let j = i;
      while (j < n && /[\p{L}\p{N}_$]/u.test(line[j])) j++;
      if (j === i) j = i + 1;
      const word = line.slice(i, j);
      // SQL 关键字大小写不敏感（表里存小写）；其余语言按原样比
      if (kw && kw.has(lang === "sql" ? word.toLowerCase() : word)) push(word, "tk-kw");
      else plain += word;
      i = j;
      continue;
    }
    plain += ch;
    i++;
  }
  flush();
  return { html: out, st };
}

function tvTokenizeJson(line) {
  let out = "", i = 0;
  const n = line.length;
  while (i < n) {
    const ch = line[i];
    if (ch === '"') {
      let j = i + 1;
      while (j < n) {
        if (line[j] === "\\") { j += 2; continue; }
        if (line[j] === '"') break;
        j++;
      }
      const s = line.slice(i, Math.min(j + 1, n));
      let k = j + 1;
      while (k < n && line[k] === " ") k++;
      out += `<span class="${line[k] === ":" ? "tk-key" : "tk-str"}">${esc(s)}</span>`;
      i = j + 1;
      continue;
    }
    if (/[-\d]/.test(ch)) {
      let j = i;
      while (j < n && /[\d.eE+-]/.test(line[j])) j++;
      out += `<span class="tk-num">${esc(line.slice(i, j))}</span>`;
      i = j;
      continue;
    }
    const word = /^(true|false|null)\b/.exec(line.slice(i));
    if (word) {
      out += `<span class="tk-kw">${word[1]}</span>`;
      i += word[1].length;
      continue;
    }
    out += esc(ch);
    i++;
  }
  return out;
}

function tvTokenizeMarkup(line) {
  let out = "", i = 0;
  const n = line.length;
  while (i < n) {
    if (line.startsWith("<!--", i)) {
      const end = line.indexOf("-->", i + 4);
      const stop = end < 0 ? n : end + 3;
      out += `<span class="tk-com">${esc(line.slice(i, stop))}</span>`;
      i = stop;
      continue;
    }
    if (line[i] === "<") {
      const end = line.indexOf(">", i);
      const stop = end < 0 ? n : end + 1;
      const tag = line.slice(i, stop);
      out += tag
        .split(/("[^"]*"|'[^']*')/g)
        .map((p, k) => (k % 2 === 1
          ? `<span class="tk-str">${esc(p)}</span>`
          : `<span class="tk-tag">${esc(p)}</span>`))
        .join("");
      i = stop;
      continue;
    }
    out += esc(line[i]);
    i++;
  }
  return out;
}

// ---------- 选择/复制（数据层选区模型） ----------
function normSel() {
  if (!TV.sel) return null;
  const { a, f } = TV.sel;
  if (a.l < f.l || (a.l === f.l && a.c <= f.c)) return { a, f };
  return { a: f, f: a };
}
function tvSelText() {
  const s = normSel();
  if (!s) return "";
  return TV.text.slice(TV.starts[s.a.l] + s.a.c, TV.starts[s.f.l] + s.f.c);
}
function tvPosFromEvent(e) {
  const spacer = $("viewer-spacer");
  const linesEl = $("viewer-lines");
  const y = e.clientY - spacer.getBoundingClientRect().top;
  const l = Math.max(0, Math.min(TV.lines.length - 1, Math.floor(y / TV_LINE_H)));
  // QA 257：列按实测字宽逐字累加定位、取离 x 最近的字边界——
  // 旧版 x/单字宽对中文行系统性算过头（点行尾常被钳到整行、
  // 点中间落点偏右），与衬底实测口径统一。
  const x = e.clientX - linesEl.getBoundingClientRect().left;
  const line = TV.lines[l];
  let c = 0, acc = 0;
  while (c < line.length) {
    // 代理对（emoji 等）按整字一步：边界只落在字前/字后、
    // 不劈开一对；宽度整字实测，与衬底口径一致（评审意见）。
    const cc = line.charCodeAt(c);
    const pair = cc >= 0xd800 && cc <= 0xdbff && c + 1 < line.length;
    const w = tvCharW(pair ? line.slice(c, c + 2) : line[c]);
    if (acc + w / 2 >= x) break;
    acc += w;
    c += pair ? 2 : 1;
  }
  return { l, c };
}
let tvSelecting = false;
$("viewer-lines").addEventListener("mousedown", (e) => {
  if (e.button !== 0 || viewerMode !== "text" || !TV.lines.length) return;
  closeViewerFmtMenu();
  const pos = tvPosFromEvent(e);
  if (e.detail === 3) {
    // 三击选中整行
    TV.sel = { a: { l: pos.l, c: 0 }, f: { l: pos.l, c: TV.lines[pos.l].length } };
    tvSelecting = false;
  } else if (e.shiftKey && TV.sel) {
    TV.sel.f = pos;
    tvSelecting = true;
  } else {
    TV.sel = { a: pos, f: { ...pos } };
    tvSelecting = true;
  }
  tvRender();
  tvStatus();
  e.preventDefault();
});
document.addEventListener("mousemove", (e) => {
  if (!tvSelecting) return;
  const sc = $("viewer-scroll");
  const r = sc.getBoundingClientRect();
  if (e.clientY < r.top + 28) sc.scrollTop -= 24;
  else if (e.clientY > r.bottom - 28) sc.scrollTop += 24;
  if (e.clientX < r.left + 68) sc.scrollLeft = Math.max(0, sc.scrollLeft - 24);
  else if (e.clientX > r.right - 24) sc.scrollLeft += 24;
  TV.sel.f = tvPosFromEvent(e);
  tvRender();
  tvStatus();
});
document.addEventListener("mouseup", () => { tvSelecting = false; });
window.addEventListener("blur", () => { tvSelecting = false; closeViewerFmtMenu(); });
$("viewer-lines").addEventListener("dblclick", (e) => {
  if (viewerMode !== "text" || !TV.lines.length) return;
  const pos = tvPosFromEvent(e);
  const line = TV.lines[pos.l];
  let a = pos.c, f = pos.c;
  while (a > 0 && /[\w$-]/.test(line[a - 1])) a--;
  while (f < line.length && /[\w$-]/.test(line[f])) f++;
  if (f > a) {
    TV.sel = { a: { l: pos.l, c: a }, f: { l: pos.l, c: f } };
    tvRender();
    tvStatus();
  }
});

function tvKeys(e) {
  const inInput = e.target && (e.target.tagName === "INPUT" || e.target.tagName === "TEXTAREA" || e.target.tagName === "SELECT");
  if (e.key === "F3") {
    e.preventDefault();
    if ($("viewer-findbar").classList.contains("hidden")) openFindBar();
    else tvFindJump(e.shiftKey ? -1 : 1);
    return;
  }
  const mod = e.ctrlKey || e.metaKey;
  if (!mod) return;
  const k = e.key.toLowerCase();
  if (k === "f") {
    e.preventDefault();
    openFindBar();
    return;
  }
  if (inInput) return;
  if (k === "a") {
    e.preventDefault();
    if (!TV.lines.length) return;
    TV.sel = {
      a: { l: 0, c: 0 },
      f: { l: TV.lines.length - 1, c: TV.lines[TV.lines.length - 1].length },
    };
    tvRender();
    tvStatus();
  } else if (k === "c") {
    const s = normSel();
    if (s && (s.a.l !== s.f.l || s.a.c !== s.f.c)) {
      e.preventDefault();
      copyText(tvSelText());
    }
  }
}

function tvStatus() {
  const parts = [I18N.t("common.linesTotal", { length: TV.lines.length }), I18N.t("viewer.encoding", { encoding: TV.encoding })];
  const s = normSel();
  if (s && (s.a.l !== s.f.l || s.a.c !== s.f.c)) {
    parts.push(I18N.t("viewer.charactersSelected", { v: TV.starts[s.f.l] + s.f.c - (TV.starts[s.a.l] + s.a.c) }));
  }
  $("viewer-status").textContent = parts.join(" · ");
}

// ---------- 文件内查找 ----------
function openFindBar() {
  closeViewerFmtMenu();
  $("viewer-findbar").classList.remove("hidden");
  const inp = $("viewer-find-input");
  const sel = tvSelText();
  if (sel && !sel.includes("\n") && sel.length <= 120 && inp.value !== sel) {
    inp.value = sel;
    tvFindRun();
  }
  inp.focus();
  inp.select();
}
function closeFindBar() {
  $("viewer-findbar").classList.add("hidden");
  TV.findQ = "";
  TV.findHits = [];
  TV.findPos = -1;
  $("viewer-find-count").textContent = "";
  tvRender();
}
function tvFindRun() {
  const q = $("viewer-find-input").value;
  TV.findQ = q;
  TV.findHits = [];
  TV.findPos = -1;
  if (q) {
    const maxHits = 5000;
    for (let i = 0; i < TV.lines.length && TV.findHits.length < maxHits; i++) {
      const line = TV.lines[i];
      let at = line.indexOf(q);
      while (at >= 0 && TV.findHits.length < maxHits) {
        TV.findHits.push({ l: i, c: at });
        at = line.indexOf(q, at + 1);
      }
    }
  }
  $("viewer-find-count").textContent = q
    ? (TV.findHits.length ? I18N.t("common.matches2", { length: TV.findHits.length }) : I18N.t("viewer.noResults"))
    : "";
  tvRender();
}
function tvFindJump(dir) {
  if (!TV.findHits.length) {
    tvFindRun();
    if (!TV.findHits.length) return;
  }
  TV.findPos = (TV.findPos + dir + TV.findHits.length) % TV.findHits.length;
  const hit = TV.findHits[TV.findPos];
  const l = hit.l, c = hit.c;
  TV.sel = { a: { l, c }, f: { l, c: c + TV.findQ.length } };
  const sc = $("viewer-scroll");
  sc.scrollTop = Math.max(0, l * TV_LINE_H - sc.clientHeight / 2);
  // 长行横向自动滚到命中列可视范围内
  const hitLeft = tvStrW(TV.lines[l].slice(0, c));
  const hitW = tvStrW(TV.findQ);
  const viewW = Math.max(0, sc.clientWidth - 68);
  if (viewW > 0) {
    if (hitLeft < sc.scrollLeft || hitLeft + hitW > sc.scrollLeft + viewW) {
      sc.scrollLeft = Math.max(0, hitLeft - viewW / 3);
    }
  }
  $("viewer-find-count").textContent = I18N.t("common.matches", { v: TV.findPos + 1, length: TV.findHits.length });
  tvEnsureHlVisible();
  tvRender();
  tvStatus();
}
$("viewer-find-btn").addEventListener("click", openFindBar);
$("viewer-find-close").addEventListener("click", closeFindBar);
$("viewer-find-input").addEventListener("input", tvFindRun);
$("viewer-find-input").addEventListener("keydown", (e) => {
  if (e.key === "Enter") { e.preventDefault(); tvFindJump(e.shiftKey ? -1 : 1); }
});
$("viewer-find-prev").addEventListener("click", () => tvFindJump(-1));
$("viewer-find-next").addEventListener("click", () => tvFindJump(1));

// ---------- 格式化快捷处理（显示层，原文不动） ----------
function tvFmtLabel(kind) {
  return { jsonPretty: I18N.t("viewer.beautifyJson"), jsonMin: I18N.t("viewer.minifyJson"), xmlPretty: I18N.t("viewer.beautifyXml"), reindent: I18N.t("common.reindentCode"), b64enc: I18N.t("viewer.base64Encode"), b64dec: I18N.t("viewer.base64Decode"), urlEnc: I18N.t("viewer.urlEncode"), urlDec: I18N.t("common.urlDecode"), tsConv: I18N.t("viewer.convertTimestamp") }[kind] || kind;
}
// ---------- 格式化菜单（v1.0.1 合并）：按语言格式化 + 全部快捷处理 ----------
// 原三件（「格式化」钮 /「格式化处理…」下拉 /「执行」钮）合一为自绘下拉：
// 「执行」钮的唯一职责就是把下拉选中项交给 tvApplyTransform、没有独立
// 用途（核实结论），随合并撤掉；菜单点项即执行。各处理仍是显示层、
// 原文不动，行为逻辑未变，只换入口与组织。
function closeViewerFmtMenu() { $("viewer-fmt-menu").classList.add("hidden"); }
function openViewerFmtMenu() {
  const menu = $("viewer-fmt-menu");
  menu.innerHTML = "";
  const addItem = (label, fn) => {
    const b = document.createElement("button");
    b.textContent = label;
    b.addEventListener("click", () => { closeViewerFmtMenu(); fn(); });
    menu.appendChild(b);
  };
  addItem(I18N.t("viewer.formatByLanguage", { v: tvLangLabel(TV.lang) }), () => {
    if (!TV.origText && !TV.text) return;
    tvFormatByLang();
  });
  const sep = document.createElement("div");
  sep.className = "fmt-sep";
  menu.appendChild(sep);
  for (const kind of ["jsonPretty", "jsonMin", "xmlPretty", "reindent", "b64enc", "b64dec", "urlEnc", "urlDec", "tsConv"]) {
    const label = tvFmtLabel(kind);
    addItem(label, () => tvApplyTransform(kind));
  }
  menu.classList.remove("hidden");
}
$("viewer-fmt-btn").addEventListener("click", (e) => {
  e.stopPropagation();
  if ($("viewer-fmt-menu").classList.contains("hidden")) openViewerFmtMenu();
  else closeViewerFmtMenu();
});
$("viewer-copy-all").addEventListener("click", () => {
  if (TV.text) copyText(TV.text);
});
$("viewer-banner-origin").addEventListener("click", () => {
  TV.transformed = null;
  TV.lang = TV.origLang || langOfExt(TV.ext);
  $("viewer-banner").classList.add("hidden");
  tvSetText(TV.origText);
});
$("viewer-banner-close").addEventListener("click", () => {
  $("viewer-banner").classList.add("hidden");
});

// ---------- #8 查看器内改名（v2.6.6）：改名即最终身份 ----------
// 改名编辑态进出：输入组显隐与顶栏 .editing 让位类必须成对切换（样式见 style.css）
function viewerRenameShow() {
  closeViewerFmtMenu();
  $("viewer-rename-wrap").classList.remove("hidden");
  document.querySelector(".viewer-top").classList.add("editing");
}
function viewerRenameHide() {
  $("viewer-rename-wrap").classList.add("hidden");
  document.querySelector(".viewer-top").classList.remove("editing");
}
$("viewer-rename-btn").addEventListener("click", () => {
  if (!TV.msgId) return;
  const input = $("viewer-rename-input");
  viewerRenameShow();
  input.value = TV.name || "";
  input.focus();
  // 默认选中主名部分（后缀留给用户顺手改，改后缀正是本功能的一半）
  const dot = input.value.lastIndexOf(".");
  input.setSelectionRange(0, dot > 0 ? dot : input.value.length);
});
$("viewer-rename-cancel").addEventListener("click", () => {
  viewerRenameHide();
});
$("viewer-rename-input").addEventListener("keydown", (e) => {
  if (e.key === "Enter") { e.preventDefault(); $("viewer-rename-ok").click(); }
  if (e.key === "Escape") { e.stopPropagation(); viewerRenameHide(); }
});
$("viewer-rename-ok").addEventListener("click", async () => {
  const newName = $("viewer-rename-input").value.trim();
  if (!newName || !TV.msgId) return;
  if (newName === TV.name) { viewerRenameHide(); return; }
  try {
    const finalName = await invoke("rename_message_file", { messageId: TV.msgId, newName });
    TV.name = finalName;
    TV.ext = fileExt(finalName);
    TV.lang = langOfExt(TV.ext);
    TV.origLang = TV.lang;
    // v1.4.2：同步刷新磁盘新路径，避免改名后点击“弹出到新窗口”仍拿旧路径报文件不存在。
    const info = await invoke("file_info", { messageId: TV.msgId }).catch(() => null);
    if (info && info.path) TV.path = info.path;
    $("viewer-title").textContent = finalName;
    if (window.__VIEWER_REQ__) {
      document.title = finalName;
      window.__TAURI__?.window?.getCurrentWindow?.().setTitle?.(finalName).catch?.(() => {});
    }
    viewerRenameHide();
    // 若正看着显示层变换结果，先回原文再按新语言重排高亮
    if (TV.transformed) {
      TV.transformed = null;
      $("viewer-banner").classList.add("hidden");
      tvSetText(TV.origText);
    } else {
      tvSetText(TV.text);
    }
    // 聊天气泡上的文件名同步（同一条消息可能同时在列表里）
    const fn = document.querySelector(`[data-mid="${TV.msgId}"] .file-name`);
    if (fn) fn.textContent = finalName;
    showToast(I18N.t("common.renamedTo", { finalName: finalName }));
  } catch (e) {
    showToast(I18N.t("common.failedToRename") + e);
  }
});

// ---------- #7 按语言格式化（v2.6.6，全轻量自研、只改显示） ----------
// 入口已并入格式化菜单（见上方 openViewerFmtMenu 第一项），此处只留实现。
function tvLangLabel(lang) {
  return { py: "Python", js: "JavaScript", c: I18N.t("common.javaCFamily"), rust: "Rust", go: "Go", sql: "SQL", ms: "MagicAPI", json: "JSON", markup: "HTML / XML", css: "CSS", shell: "Shell" }[lang] || I18N.t("common.generalCleanup");
}
function tvFormatByLang() {
  const src = TV.origText;
  const lang = TV.lang;
  try {
    let out;
    if (lang === "json") {
      try { out = JSON.stringify(JSON.parse(src), null, 2); }
      catch (_) { out = reindentCode(src, lang); } // 坏 JSON 回退括号重排
    } else if (lang === "sql") {
      out = sqlFormat(src);
    } else if (lang === "py") {
      // Python 红线：缩进即语法，只清行尾空白与空行，绝不动行首
      out = tidyText(src, false);
    } else if (lang === "js" || lang === "c" || lang === "ms" || lang === "rust" || lang === "go") {
      out = reindentCode(tidyText(src, true), lang);
    } else {
      out = tidyText(src, true);
    }
    TV.transformed = "format";
    tvSetText(out);
    $("viewer-banner-text").textContent =
      I18N.t("viewer.appliedFormatDisplayOnlyTheOriginalTextWasNotChanged", { v: tvLangLabel(lang) });
    $("viewer-banner-origin").classList.remove("hidden");
    $("viewer-banner").classList.remove("hidden");
    $("viewer-banner-copy").onclick = () => copyText(TV.text);
  } catch (e) {
    showToast(I18N.t("viewer.formattingFailed", { v: String((e && e.message) || e).slice(0, 80) }));
  }
}
/** 轻量整理：去行尾空白、连续空行压到至多 1 行、去首尾空行。
 * keepIndent=false（Python）时行首原样保留；true 时顺手把行首
 * 制表符统一成 2 空格（仅限花括号语言的显示整理）。 */
function tidyText(src, keepIndent) {
  const lines = src.split("\n").map((l) => {
    let s = l.replace(/[ \t]+$/g, "");
    if (keepIndent) s = s.replace(/^\t+/, (m) => "  ".repeat(m.length));
    return s;
  });
  const out = [];
  let blank = 0;
  for (const l of lines) {
    if (l.trim() === "") { blank++; if (blank > 1) continue; out.push(""); }
    else { blank = 0; out.push(l); }
  }
  while (out.length && out[0] === "") out.shift();
  while (out.length && out[out.length - 1] === "") out.pop();
  return out.join("\n");
}
/** SQL 轻量格式化：子句关键字断行 + 主要关键字大写；引号内不动。 */
function sqlFormat(src) {
  // 先按引号切段，只在引号外做变换
  const segs = [];
  let cur = "", q = null;
  for (let i = 0; i < src.length; i++) {
    const ch = src[i];
    if (q) {
      cur += ch;
      if (ch === q) {
        // SQL 用双写引号转义（'it''s'）：下一个还是同引号则仍在串内
        if (src[i + 1] === q) { cur += q; i++; continue; }
        segs.push({ q: true, s: cur }); cur = ""; q = null;
      }
      continue;
    }
    if (ch === "'" || ch === '"' || ch === "`") {
      if (cur) { segs.push({ q: false, s: cur }); cur = ""; }
      q = ch; cur = ch;
      continue;
    }
    cur += ch;
  }
  if (cur) segs.push({ q: !!q, s: cur });
  const CLAUSES = ["FROM", "WHERE", "GROUP BY", "ORDER BY", "HAVING", "LIMIT", "OFFSET",
    "LEFT JOIN", "RIGHT JOIN", "INNER JOIN", "OUTER JOIN", "FULL JOIN", "JOIN",
    "UNION ALL", "UNION", "VALUES", "SET", "ON"];
  const KEYWORDS = ["SELECT", "INSERT INTO", "UPDATE", "DELETE FROM", "CREATE TABLE",
    "ALTER TABLE", "DROP TABLE", "AND", "OR", "NOT", "NULL", "AS", "IN", "IS", "LIKE",
    "BETWEEN", "EXISTS", "CASE", "WHEN", "THEN", "ELSE", "END", "DISTINCT", "INTO"];
  let out = "";
  for (const seg of segs) {
    if (seg.q) { out += seg.s; continue; }
    let s = seg.s.replace(/\s+/g, " ");
    for (const c of CLAUSES) {
      // 复合 JOIN（LEFT JOIN 等）先替换成占位符，免得随后的裸
      // JOIN 正则把已断好的 LEFT JOIN 再断一次（评审补强）
      const isCompoundJoin = c.includes(" ") && c.endsWith("JOIN");
      s = s.replace(new RegExp("\\s*\\b" + c.replace(/ /g, "\\s+") + "\\b", "gi"),
        isCompoundJoin ? "\n\u0001" + c + "\u0001" : "\n" + c);
    }
    s = s.replace(/\u0001/g, "");
    for (const k of KEYWORDS) {
      s = s.replace(new RegExp("\\b" + k.replace(/ /g, "\\s+") + "\\b", "gi"), k);
    }
    out += s;
  }
  return tidyText(out, true);
}
function fmtDateTime(d) {
  const p = (n) => String(n).padStart(2, "0");
  return `${d.getFullYear()}-${p(d.getMonth() + 1)}-${p(d.getDate())} ${p(d.getHours())}:${p(d.getMinutes())}:${p(d.getSeconds())}`;
}
function tvApplyTransform(kind) {
  const src = TV.origText;
  try {
    if (kind === "tsConv") {
      // 优先看选区里的数字，没有就找全文第一个 10/13 位时间戳
      const selTxt = tvSelText();
      const m = (selTxt && /\d{10,13}/.exec(selTxt)) || /\d{10,13}/.exec(src);
      if (!m) { showToast(I18N.t("viewer.noTimestampFoundA10Or13DigitNumber")); return; }
      let v = Number(m[0]);
      if (m[0].length === 10) v *= 1000;
      const d = new Date(v);
      if (isNaN(d.getTime())) { showToast(I18N.t("viewer.theTimestampIsOutOfRange")); return; }
      const out = I18N.t("common.localTime", { v: m[0], v1: fmtDateTime(d) });
      $("viewer-banner-text").textContent = I18N.t("viewer.timestampConvertedOriginalTextNotChanged", { out: out });
      // 时间戳转换未改正文显示，仅提示转换结果，无需显示「查看原文」按钮
      $("viewer-banner-origin").classList.add("hidden");
      $("viewer-banner").classList.remove("hidden");
      $("viewer-banner-copy").onclick = () => copyText(out);
      return;
    }
    let out;
    if (kind === "jsonPretty") out = JSON.stringify(JSON.parse(src), null, 2);
    else if (kind === "jsonMin") out = JSON.stringify(JSON.parse(src));
    else if (kind === "xmlPretty") out = xmlPretty(src);
    else if (kind === "reindent") out = reindentCode(src, TV.lang);
    else if (kind === "b64enc") out = b64EncodeText(src);
    else if (kind === "b64dec") out = b64DecodeText(src);
    else if (kind === "urlEnc") out = encodeURIComponent(src);
    else if (kind === "urlDec") out = decodeURIComponent(src);
    else return;
    TV.transformed = kind;
    if (kind === "jsonPretty" || kind === "jsonMin") TV.lang = "json";
    else if (kind === "xmlPretty") TV.lang = "markup";
    tvSetText(out);
    $("viewer-banner-text").textContent =
      I18N.t("common.appliedDisplayOnlyTheOriginalTextWasNotChanged", { v: tvFmtLabel(kind) });
    $("viewer-banner-origin").classList.remove("hidden");
    $("viewer-banner").classList.remove("hidden");
    $("viewer-banner-copy").onclick = () => copyText(TV.text);
  } catch (e) {
    showToast(I18N.t("common.processingFailed", { v: String((e && e.message) || e).slice(0, 80) }));
  }
}
function xmlPretty(src) {
  const s = src.replace(/>\s+</g, "><").trim();
  const parts = s.split(/(<[^>]+>)/g).filter((p) => p.length);
  let depth = 0;
  const out = [];
  for (const p of parts) {
    if (/^<\//.test(p)) depth = Math.max(0, depth - 1);
    out.push("  ".repeat(depth) + p);
    if (/^<[^!?/][^>]*[^/]>$/.test(p) && !/^<(br|hr|img|input|meta|link)[\s>]/.test(p)) depth++;
  }
  return out.join("\n");
}
/** 通用大括号缩进整理（v2.6.6 升级：计括号时跳过字符串与注释内
 * 的括号——旧版把字符串里的 } 也计数，缩进会越理越歪。仍是显示
 * 层近似处理，原文不动，看不顺眼点「查看原文」即可）。 */
function reindentCode(src, lang) {
  let depth = 0;
  let blockComment = false;
  const out = [];
  for (const raw of src.split("\n")) {
    const line = raw.trim();
    if (!line) { out.push(""); continue; }
    const lead = /^[})\]]/.test(line) ? 1 : 0;
    out.push("  ".repeat(Math.max(0, depth - lead)) + line);
    // 净括号增量：逐字扫，字符串/行注释/块注释内的括号不算
    let delta = 0, q = null;
    for (let i = 0; i < line.length; i++) {
      const ch = line[i], nx = line[i + 1] || "";
      if (blockComment) {
        if (ch === "*" && nx === "/") { blockComment = false; i++; }
        continue;
      }
      if (q) {
        if (ch === "\\") { i++; continue; }
        if (ch === q) q = null;
        continue;
      }
      if (ch === "/" && nx === "/") break;
      if (ch === "#" && (lang === "py" || lang === "ms")) break; // # 只在 Python/MagicScript 是行注释；JS/C 等语言里 # 是私有字段/颜色值，误断会让后续括号不计数（评审补强）
      if (ch === "/" && nx === "*") { blockComment = true; i++; continue; }
      if (ch === '"' || ch === "'" || ch === "`") { q = ch; continue; }
      if (ch === "{" || ch === "[" || ch === "(") delta++;
      else if (ch === "}" || ch === "]" || ch === ")") delta--;
    }
    depth = Math.max(0, depth + delta);
  }
  return out.join("\n");
}
function b64EncodeText(s) {
  const bytes = new TextEncoder().encode(s);
  let bin = "";
  for (let i = 0; i < bytes.length; i += 0x8000) {
    bin += String.fromCharCode.apply(null, bytes.subarray(i, i + 0x8000));
  }
  return btoa(bin);
}
function b64DecodeText(s) {
  const bin = atob(s.replace(/\s/g, ""));
  const bytes = new Uint8Array(bin.length);
  for (let i = 0; i < bin.length; i++) bytes[i] = bin.charCodeAt(i);
  return new TextDecoder("utf-8", { fatal: true }).decode(bytes);
}
