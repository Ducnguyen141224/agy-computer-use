const NATIVE_HOST_NAME = 'com.antigravity.computer_use';
const ALARM_NAME = 'agy-bridge-keepalive';
const TAB_GROUP_TITLE = 'Antigravity';
const TAB_GROUP_COLOR = 'blue';

let socket = null;
let connecting = null;
let reconnectTimer = null;
let lastEndpoint = null; // { wsUrl, token }
let creatingWorkTabCount = 0;
let lastMutationAt = 0;
let lastMutationWindowId = null;
let lastMutationTabId = null;

// tabId -> { targetInfo, kind: 'work' | 'claimed' | 'popup' }
const attachedTabs = new Map();
// windowId -> groupId
const windowGroupIds = new Map();

function updateBadge() {
  const count = attachedTabs.size;
  const connected = socket && socket.readyState === WebSocket.OPEN;
  if (!connected) {
    chrome.action.setBadgeText({ text: '' }).catch(() => {});
    chrome.action.setTitle({ title: 'AGY Computer Use · Standby' }).catch(() => {});
    return;
  }
  if (count > 0) {
    chrome.action.setBadgeBackgroundColor({ color: '#31A8FF' }).catch(() => {});
    chrome.action.setBadgeText({ text: String(count) }).catch(() => {});
    chrome.action.setTitle({ title: `AGY Computer Use · ${count} active tab(s) in "${TAB_GROUP_TITLE}"` }).catch(() => {});
  } else {
    chrome.action.setBadgeText({ text: '' }).catch(() => {});
    chrome.action.setTitle({ title: 'AGY Computer Use · Connected & Ready' }).catch(() => {});
  }
}

function sendSocket(payload) {
  if (socket && socket.readyState === WebSocket.OPEN) {
    try {
      socket.send(JSON.stringify(payload));
      return true;
    } catch {}
  }
  return false;
}

async function getSessionInstanceId() {
  try {
    const s = await chrome.storage.session.get('agyInstanceId');
    if (typeof s?.agyInstanceId === 'string' && s.agyInstanceId) return s.agyInstanceId;
    const fresh = crypto.randomUUID();
    await chrome.storage.session.set({ agyInstanceId: fresh });
    return fresh;
  } catch {
    return crypto.randomUUID();
  }
}

async function readProfileIdentity() {
  try {
    if (!chrome.identity?.getProfileUserInfo) return { email: '', id: '' };
    const info = await new Promise(resolve => {
      chrome.identity.getProfileUserInfo({ accountStatus: 'ANY' }, res => resolve(res || { email: '', id: '' }));
    });
    return { email: String(info.email || '').trim(), id: String(info.id || '').trim() };
  } catch {
    return { email: '', id: '' };
  }
}

async function discoverViaNativeHost() {
  try {
    const reply = await new Promise((resolve, reject) => {
      chrome.runtime.sendNativeMessage(NATIVE_HOST_NAME, { op: 'discover' }, response => {
        const err = chrome.runtime.lastError;
        if (err) reject(new Error(err.message));
        else resolve(response);
      });
    });
    if (reply?.ok && typeof reply.wsUrl === 'string' && typeof reply.token === 'string') {
      lastEndpoint = { wsUrl: reply.wsUrl, token: reply.token };
      await chrome.storage.session.set({ agyEndpoint: lastEndpoint }).catch(() => {});
      return lastEndpoint;
    }
  } catch {}
  if (lastEndpoint) return lastEndpoint;
  try {
    const stored = await chrome.storage.session.get('agyEndpoint');
    if (stored?.agyEndpoint?.wsUrl && stored?.agyEndpoint?.token) {
      lastEndpoint = stored.agyEndpoint;
      return lastEndpoint;
    }
  } catch {}
  return null;
}

function scheduleReconnect(delayMs = 2500) {
  if (reconnectTimer) return;
  reconnectTimer = setTimeout(() => {
    reconnectTimer = null;
    void ensureConnected();
  }, delayMs);
}

async function ensureConnected(explicitEndpoint = null) {
  if (explicitEndpoint?.wsUrl && explicitEndpoint?.token) {
    lastEndpoint = { wsUrl: explicitEndpoint.wsUrl, token: explicitEndpoint.token };
    await chrome.storage.session.set({ agyEndpoint: lastEndpoint }).catch(() => {});
  }
  if (socket && socket.readyState === WebSocket.OPEN) return true;
  if (connecting) {
    const ok = await connecting;
    if (ok && socket && socket.readyState === WebSocket.OPEN) return true;
    if (!explicitEndpoint?.wsUrl) return ok;
  }

  connecting = (async () => {
    const endpoint = explicitEndpoint?.wsUrl ? explicitEndpoint : await discoverViaNativeHost();
    if (!endpoint?.wsUrl || !endpoint?.token) {
      updateBadge();
      scheduleReconnect(4000);
      return false;
    }
    const [identity, instanceId] = await Promise.all([readProfileIdentity(), getSessionInstanceId()]);
    return await new Promise(resolve => {
      let settled = false;
      const finish = ok => {
        if (!settled) {
          settled = true;
          resolve(ok);
        }
      };
      let ws;
      try {
        ws = new WebSocket(endpoint.wsUrl);
      } catch {
        scheduleReconnect(3000);
        finish(false);
        return;
      }
      const openTimer = setTimeout(() => {
        try { ws.close(); } catch {}
        finish(false);
      }, 4500);

      ws.onopen = () => {
        clearTimeout(openTimer);
        socket = ws;
        ws.send(JSON.stringify({
          type: 'hello',
          token: endpoint.token,
          instanceId,
          extensionId: chrome.runtime.id,
          version: chrome.runtime.getManifest().version,
          userAgent: navigator.userAgent,
          profileEmail: identity.email,
          profileGaiaId: identity.id
        }));
        updateBadge();
        finish(true);
      };

      ws.onmessage = ev => {
        void handleHubMessage(ws, String(ev.data || ''));
      };

      ws.onerror = () => {
        clearTimeout(openTimer);
      };

      ws.onclose = () => {
        clearTimeout(openTimer);
        if (socket === ws) {
          socket = null;
          // Detach any leftover debugger sessions cleanly if hub exited
          void detachAllTabs();
        }
        updateBadge();
        scheduleReconnect(2000);
        finish(false);
      };
    });
  })().finally(() => {
    connecting = null;
  });

  return connecting;
}

async function detachAllTabs() {
  const ids = [...attachedTabs.keys()];
  attachedTabs.clear();
  updateBadge();
  await Promise.allSettled(ids.map(tabId => chrome.debugger.detach({ tabId })));
}

async function groupTabIntoAntigravity(tab) {
  if (!tab || typeof tab.id !== 'number' || typeof tab.windowId !== 'number') return null;
  if (!chrome.tabs?.group || !chrome.tabGroups) return null;
  try {
    let groupId = windowGroupIds.get(tab.windowId) ?? null;
    if (groupId !== null) {
      try {
        const existing = await chrome.tabGroups.get(groupId);
        if (!existing || existing.windowId !== tab.windowId) groupId = null;
      } catch {
        groupId = null;
      }
    }
    if (groupId === null) {
      const matches = await chrome.tabGroups.query({ windowId: tab.windowId, title: TAB_GROUP_TITLE });
      if (Array.isArray(matches) && matches.length > 0) {
        groupId = matches[0].id;
      }
    }
    if (groupId !== null) {
      const assigned = await chrome.tabs.group({ groupId, tabIds: [tab.id] });
      windowGroupIds.set(tab.windowId, assigned);
      await chrome.tabGroups.update(assigned, {
        title: TAB_GROUP_TITLE,
        color: TAB_GROUP_COLOR,
        collapsed: false
      }).catch(() => {});
      return assigned;
    }
    const createdGroupId = await chrome.tabs.group({
      createProperties: { windowId: tab.windowId },
      tabIds: [tab.id]
    });
    windowGroupIds.set(tab.windowId, createdGroupId);
    await chrome.tabGroups.update(createdGroupId, {
      title: TAB_GROUP_TITLE,
      color: TAB_GROUP_COLOR,
      collapsed: false
    }).catch(() => {});
    return createdGroupId;
  } catch {
    return null;
  }
}

async function attachTabDebugger(tabId, kind = 'work', extra = {}) {
  const existing = attachedTabs.get(tabId);
  if (existing) return existing;
  await chrome.debugger.attach({ tabId }, '1.3');
  await chrome.tabs.update(tabId, { autoDiscardable: false }).catch(() => {});
  await chrome.debugger.sendCommand({ tabId }, 'Page.setWebLifecycleState', { state: 'active' }).catch(() => {});
  let targetInfo = null;
  try {
    const infoRes = await chrome.debugger.sendCommand({ tabId }, 'Target.getTargetInfo');
    targetInfo = infoRes?.targetInfo ?? null;
  } catch (err) {
    await chrome.debugger.detach({ tabId }).catch(() => {});
    throw err;
  }
  const normalized = {
    ...(targetInfo || {}),
    targetId: targetInfo?.targetId || `ext-tab-${tabId}`,
    type: 'page',
    attached: true,
    browserContextId: targetInfo?.browserContextId || 'agy-default-context',
    ...(extra.openerId && !targetInfo?.openerId ? { openerId: extra.openerId } : {})
  };
  const record = { tabId, kind, targetInfo: normalized, groupId: extra.groupId ?? null };
  attachedTabs.set(tabId, record);
  updateBadge();
  return record;
}

async function pickTargetWindowId() {
  try {
    const focused = await chrome.windows.getLastFocused({ windowTypes: ['normal'] });
    if (focused && typeof focused.id === 'number') return focused.id;
  } catch {}
  try {
    const all = await chrome.windows.getAll({ windowTypes: ['normal'] });
    if (Array.isArray(all) && all.length > 0) return all[0].id;
  } catch {}
  return null;
}

async function createWorkTab({ url = 'about:blank', active = true } = {}) {
  const safeUrl = url || 'about:blank';
  let tab = null;
  const winId = await pickTargetWindowId();
  creatingWorkTabCount++;
  try {
    if (winId !== null) {
      tab = await chrome.tabs.create({ windowId: winId, url: safeUrl, active: active !== false });
    } else {
      const createdWin = await chrome.windows.create({ url: safeUrl, focused: false, type: 'normal' });
      tab = createdWin?.tabs?.[0] ?? null;
      if (!tab && createdWin?.id !== undefined) {
        const winTabs = await chrome.tabs.query({ windowId: createdWin.id });
        tab = winTabs[0] ?? null;
      }
    }
    if (!tab || typeof tab.id !== 'number') throw new Error('Chrome did not create the requested work tab.');
    const groupId = await groupTabIntoAntigravity(tab);
    const attached = await attachTabDebugger(tab.id, 'work', { groupId });
    return {
      tabId: tab.id,
      windowId: tab.windowId,
      groupId,
      groupTitle: groupId !== null ? TAB_GROUP_TITLE : null,
      targetInfo: attached.targetInfo
    };
  } finally {
    creatingWorkTabCount = Math.max(0, creatingWorkTabCount - 1);
  }
}

async function closeWorkTab({ tabId }) {
  const record = attachedTabs.get(tabId);
  attachedTabs.delete(tabId);
  updateBadge();
  if (record?.kind === 'claimed') {
    await chrome.debugger.detach({ tabId }).catch(() => {});
    return { closed: false, detached: true };
  }
  await chrome.tabs.remove(tabId).catch(() => {});
  return { closed: true };
}

async function detachTabOnly({ tabId }) {
  attachedTabs.delete(tabId);
  updateBadge();
  await chrome.debugger.detach({ tabId }).catch(() => {});
  return { detached: true };
}

async function listUserTabs() {
  const tabs = await chrome.tabs.query({});
  const groupCache = new Map();
  const out = [];
  for (const t of tabs) {
    if (!t || typeof t.id !== 'number' || attachedTabs.has(t.id)) continue;
    const url = String(t.url || '');
    if (!/^https?:\/\//i.test(url)) continue;
    let groupTitle = null, groupColor = null;
    if (typeof t.groupId === 'number' && t.groupId >= 0 && chrome.tabGroups?.get) {
      if (!groupCache.has(t.groupId)) {
        groupCache.set(t.groupId, await chrome.tabGroups.get(t.groupId).catch(() => null));
      }
      const grp = groupCache.get(t.groupId);
      groupTitle = grp?.title ?? null;
      groupColor = grp?.color ?? null;
    }
    out.push({
      tabId: t.id,
      windowId: t.windowId,
      active: !!t.active,
      url,
      title: String(t.title || ''),
      groupId: typeof t.groupId === 'number' && t.groupId >= 0 ? t.groupId : null,
      groupTitle,
      groupColor
    });
  }
  return { tabs: out };
}

async function claimUserTab({ tabId, expectedUrl, expectedTitle }) {
  if (attachedTabs.has(tabId)) throw new Error('TAB_ALREADY_CLAIMED');
  let liveTab;
  try {
    liveTab = await chrome.tabs.get(tabId);
  } catch {
    const err = new Error('Candidate user tab is missing or closed.');
    err.code = 'CLAIM_MISMATCH';
    throw err;
  }
  const liveUrl = String(liveTab?.url || '');
  const liveTitle = String(liveTab?.title || '');
  let normalizedLiveUrl = liveUrl;
  try { normalizedLiveUrl = new URL(liveUrl).href; } catch {}
  if (normalizedLiveUrl !== expectedUrl || liveTitle !== expectedTitle) {
    const err = new Error('User tab URL or title changed before claim.');
    err.code = 'CLAIM_MISMATCH';
    err.details = { live_url: normalizedLiveUrl, live_title: liveTitle };
    throw err;
  }
  // Deliberately keep user's personal tab in its original position/group without moving it to Antigravity group
  const attached = await attachTabDebugger(tabId, 'claimed');
  return {
    tabId,
    windowId: liveTab.windowId,
    targetInfo: attached.targetInfo
  };
}

async function getTabGroupInfo({ tabId }) {
  const tab = await chrome.tabs.get(tabId);
  const groupId = typeof tab.groupId === 'number' && tab.groupId >= 0 ? tab.groupId : null;
  let group = null;
  if (groupId !== null && chrome.tabGroups?.get) {
    group = await chrome.tabGroups.get(groupId).catch(() => null);
  }
  return {
    tabId: tab.id,
    windowId: tab.windowId,
    groupId,
    groupTitle: group?.title ?? null,
    groupColor: group?.color ?? null,
    collapsed: group?.collapsed ?? null
  };
}

async function handleRpc(method, params = {}) {
  switch (method) {
    case 'agy.ping':
      return { pong: true, attachedCount: attachedTabs.size, identity: await readProfileIdentity() };
    case 'agy.createWorkTab':
      return await createWorkTab(params);
    case 'agy.closeTab':
      return await closeWorkTab(params);
    case 'agy.detachTab':
      return await detachTabOnly(params);
    case 'agy.detachAll':
      await detachAllTabs();
      return { detachedAll: true };
    case 'agy.listUserTabs':
      return await listUserTabs();
    case 'agy.claimUserTab':
      return await claimUserTab(params);
    case 'agy.getTabGroupInfo':
      return await getTabGroupInfo(params);
    case 'agy.activateTab': {
      const { tabId } = params;
      if (!attachedTabs.has(tabId)) throw new Error(`Tab ${tabId} is not attached to AGY debugger.`);
      await chrome.tabs.update(tabId, { active: true, autoDiscardable: false }).catch(() => {});
      await chrome.debugger.sendCommand({ tabId }, 'Page.setWebLifecycleState', { state: 'active' }).catch(() => {});
      return { activated: true };
    }
    case 'agy.reloadExtension': {
      if (attachedTabs.size === 0) {
        setTimeout(() => { try { chrome.runtime.reload(); } catch {} }, 60);
        return { reloading: true };
      }
      return { reloading: false, busyCount: attachedTabs.size };
    }
    case 'agy.cdpSend': {
      const { tabId, cdpSessionId, cdpMethod, cdpParams } = params;
      if (!attachedTabs.has(tabId)) throw new Error(`Tab ${tabId} is not attached to AGY debugger.`);
      if (/^Input\.dispatch(Mouse|Key|Touch)Event$/.test(String(cdpMethod || ''))) {
        lastMutationAt = Date.now();
        lastMutationTabId = tabId;
        const tabMeta = await chrome.tabs.get(tabId).catch(() => null);
        if (tabMeta) lastMutationWindowId = tabMeta.windowId;
      }
      const debuggee = cdpSessionId ? { tabId, sessionId: cdpSessionId } : { tabId };
      return (await chrome.debugger.sendCommand(debuggee, cdpMethod, cdpParams || {})) ?? {};
    }
    default:
      throw new Error(`Unsupported extension RPC method: ${method}`);
  }
}

async function handleHubMessage(ws, raw) {
  let msg;
  try {
    msg = JSON.parse(raw);
  } catch {
    return;
  }
  if (!msg || typeof msg !== 'object') return;
  if (msg.type === 'ping') {
    if (ws.readyState === WebSocket.OPEN) {
      ws.send(JSON.stringify({ type: 'pong', ts: msg.ts ?? Date.now() }));
    }
    return;
  }
  if (msg.type === 'welcome') {
    updateBadge();
    return;
  }
  if (typeof msg.id === 'number' && typeof msg.method === 'string') {
    try {
      const result = await handleRpc(msg.method, msg.params || {});
      if (ws.readyState === WebSocket.OPEN) {
        ws.send(JSON.stringify({ id: msg.id, result }));
      }
    } catch (err) {
      if (ws.readyState === WebSocket.OPEN) {
        ws.send(JSON.stringify({
          id: msg.id,
          error: {
            code: err?.code || 'EXTENSION_ERROR',
            message: String(err?.message || err),
            ...(err?.details ? { details: err.details } : {})
          }
        }));
      }
    }
  }
}

// Forward CDP events from attached tabs only
chrome.debugger.onEvent.addListener((source, method, params) => {
  if (typeof source?.tabId !== 'number' || !attachedTabs.has(source.tabId)) return;
  sendSocket({
    type: 'event',
    event: 'debugger.event',
    params: {
      tabId: source.tabId,
      cdpSessionId: source.sessionId || null,
      method,
      params: params || {}
    }
  });
});

chrome.debugger.onDetach.addListener((source, reason) => {
  if (typeof source?.tabId !== 'number') return;
  if (!attachedTabs.has(source.tabId)) return;
  attachedTabs.delete(source.tabId);
  updateBadge();
  sendSocket({
    type: 'event',
    event: 'debugger.detach',
    params: { tabId: source.tabId, reason: String(reason || 'detached') }
  });
});

// Detect popups spawned by an attached agent tab (including rel=noopener during active input)
chrome.tabs.onCreated.addListener(tab => {
  if (creatingWorkTabCount > 0) return;
  if (!tab || typeof tab.id !== 'number' || attachedTabs.has(tab.id)) return;
  const url = String(tab.pendingUrl || tab.url || '');
  if (/^(chrome|edge|devtools|chrome-extension):/i.test(url)) return;

  const openerRecord = typeof tab.openerTabId === 'number' ? attachedTabs.get(tab.openerTabId) : null;
  const duringRecentMutation =
    !openerRecord &&
    lastMutationAt > 0 &&
    Date.now() - lastMutationAt < 450 &&
    (lastMutationWindowId === null || tab.windowId === lastMutationWindowId) &&
    lastMutationTabId !== null &&
    attachedTabs.has(lastMutationTabId);

  if (!openerRecord && !duringRecentMutation) return;

  const effectiveOpener = openerRecord || attachedTabs.get(lastMutationTabId) || null;
  void (async () => {
    try {
      const groupId = await groupTabIntoAntigravity(tab);
      const attached = await attachTabDebugger(tab.id, 'popup', {
        groupId,
        openerId: effectiveOpener?.targetInfo?.targetId ?? null
      });
      sendSocket({
        type: 'event',
        event: 'tab.popupCreated',
        params: {
          tabId: tab.id,
          windowId: tab.windowId,
          groupId,
          openerTabId: effectiveOpener?.tabId ?? null,
          openerTargetId: effectiveOpener?.targetInfo?.targetId ?? null,
          targetInfo: attached.targetInfo
        }
      });
    } catch {}
  })();
});

chrome.tabs.onRemoved.addListener(tabId => {
  if (!attachedTabs.has(tabId)) return;
  attachedTabs.delete(tabId);
  updateBadge();
  sendSocket({
    type: 'event',
    event: 'tab.removed',
    params: { tabId }
  });
});

chrome.tabGroups?.onRemoved?.addListener(group => {
  for (const [winId, gId] of windowGroupIds) {
    if (gId === group.id) windowGroupIds.delete(winId);
  }
});

chrome.runtime.onMessage.addListener((message, sender, sendResponse) => {
  if (message?.type === 'agy_status') {
    readProfileIdentity().then(identity => {
      sendResponse({
        connected: !!(socket && socket.readyState === WebSocket.OPEN),
        attachedCount: attachedTabs.size,
        tabGroupTitle: TAB_GROUP_TITLE,
        email: identity.email,
        extensionId: chrome.runtime.id
      });
    });
    return true;
  }
  if (message?.type === 'agy_reconnect') {
    ensureConnected().then(ok => {
      if (message.closeSenderTab && sender?.tab?.id !== undefined) {
        chrome.tabs.remove(sender.tab.id).catch(() => {});
      }
      sendResponse({ ok });
    });
    return true;
  }
  return false;
});

function setupAlarms() {
  chrome.alarms?.create(ALARM_NAME, { periodInMinutes: 0.5 });
}

chrome.alarms?.onAlarm?.addListener(alarm => {
  if (alarm?.name === ALARM_NAME) void ensureConnected();
});

chrome.runtime.onInstalled.addListener(() => {
  setupAlarms();
  void ensureConnected();
});

chrome.runtime.onStartup.addListener(() => {
  setupAlarms();
  void ensureConnected();
});

setupAlarms();
void ensureConnected();
