import { createServer } from 'node:http';
import { randomBytes, randomUUID } from 'node:crypto';
import { existsSync, mkdirSync, readFileSync, writeFileSync } from 'node:fs';
import { createRequire } from 'node:module';
import { tmpdir } from 'node:os';
import { dirname, join } from 'node:path';
import { spawn, execFileSync } from 'node:child_process';
import { fileURLToPath } from 'node:url';

const require = createRequire(import.meta.url);
const { wsServer: WebSocketServer } = require('../node_modules/playwright-core/lib/utilsBundle.js');

export const AGY_EXTENSION_ID = 'mpgcmkbhhailhoejnoojlllppnibibok';
export const AGY_EXTENSION_ORIGIN = `chrome-extension://${AGY_EXTENSION_ID}`;
export const AGY_NATIVE_HOST_NAME = 'com.antigravity.computer_use';
export const AGY_EXTENSION_DIR = fileURLToPath(new URL('../extension', import.meta.url));
const HUB_FILE_PATH = fileURLToPath(import.meta.url);
const NATIVE_HOST_MJS_PATH = fileURLToPath(new URL('./native-host.mjs', import.meta.url));

export function agyAppDataDir() {
  return join(process.env.LOCALAPPDATA ?? tmpdir(), 'agy-computer-use');
}

export function hubStateFilePath() {
  return join(agyAppDataDir(), 'extension-hub.json');
}

export function isExtensionInstalledInChromeProfile(profileDirPath) {
  for (const fileName of ['Secure Preferences', 'Preferences']) {
    const prefsPath = join(profileDirPath, fileName);
    try {
      if (!existsSync(prefsPath)) continue;
      const parsed = JSON.parse(readFileSync(prefsPath, 'utf8'));
      const rec = parsed?.extensions?.settings?.[AGY_EXTENSION_ID];
      if (!rec || typeof rec !== 'object') continue;
      if (rec.state === 0) return false;
      if (Array.isArray(rec.disable_reasons) && rec.disable_reasons.length > 0) return false;
      if (typeof rec.disable_reasons === 'number' && rec.disable_reasons !== 0) return false;
      return true;
    } catch {}
  }
  return false;
}

export function findChromeProfilesWithExtension(userDataDir = process.env.LOCALAPPDATA ? join(process.env.LOCALAPPDATA, 'Google', 'Chrome', 'User Data') : null) {
  if (!userDataDir || !existsSync(userDataDir)) return [];
  const localStatePath = join(userDataDir, 'Local State');
  const installed = [];
  try {
    if (existsSync(localStatePath)) {
      const parsed = JSON.parse(readFileSync(localStatePath, 'utf8'));
      const cache = parsed?.profile?.info_cache ?? {};
      for (const dir of Object.keys(cache)) {
        if (!/^(Default|Profile \d+)$/.test(dir)) continue;
        if (isExtensionInstalledInChromeProfile(join(userDataDir, dir))) installed.push(dir);
      }
      return installed;
    }
  } catch {}
  if (isExtensionInstalledInChromeProfile(join(userDataDir, 'Default'))) installed.push('Default');
  return installed;
}

let nativeHostRegisteredOnce = false;
export function ensureNativeMessagingHostRegistered({ force = false } = {}) {
  if (nativeHostRegisteredOnce && !force) return true;
  if (process.platform !== 'win32') return false;
  try {
    const dir = agyAppDataDir();
    mkdirSync(dir, { recursive: true });
    const cmdPath = join(dir, 'native-host.cmd');
    const manifestPath = join(dir, `${AGY_NATIVE_HOST_NAME}.json`);
    const expectedCmd = `@echo off\r\n"${process.execPath}" "${NATIVE_HOST_MJS_PATH}" %*\r\n`;
    if (!existsSync(cmdPath) || readFileSync(cmdPath, 'utf8') !== expectedCmd) {
      writeFileSync(cmdPath, expectedCmd, 'utf8');
    }
    const manifestObj = {
      name: AGY_NATIVE_HOST_NAME,
      description: 'AGY Computer Use Chrome Extension Native Bridge',
      path: cmdPath,
      type: 'stdio',
      allowed_origins: [`${AGY_EXTENSION_ORIGIN}/`]
    };
    const expectedManifest = JSON.stringify(manifestObj, null, 2) + '\n';
    if (!existsSync(manifestPath) || readFileSync(manifestPath, 'utf8') !== expectedManifest) {
      writeFileSync(manifestPath, expectedManifest, 'utf8');
    }
    for (const regKey of [
      `HKCU\\Software\\Google\\Chrome\\NativeMessagingHosts\\${AGY_NATIVE_HOST_NAME}`,
      `HKCU\\Software\\Microsoft\\Edge\\NativeMessagingHosts\\${AGY_NATIVE_HOST_NAME}`
    ]) {
      execFileSync('reg.exe', ['add', regKey, '/ve', '/t', 'REG_SZ', '/d', manifestPath, '/f'], {
        windowsHide: true,
        stdio: 'ignore'
      });
    }
    nativeHostRegisteredOnce = true;
    return true;
  } catch {
    return false;
  }
}

class ExtensionPeer {
  constructor(ws, hello) {
    this.id = 'ext-' + randomUUID();
    this.ws = ws;
    this.instanceId = String(hello.instanceId || '');
    this.extensionId = String(hello.extensionId || '');
    this.version = String(hello.version || '1.3.0');
    this.userAgent = String(hello.userAgent || 'Mozilla/5.0 (Windows NT 10.0; Win64; x64) Chrome/158.0.0.0');
    this.profileEmail = String(hello.profileEmail || '').trim().toLowerCase();
    this.profileGaiaId = String(hello.profileGaiaId || '').trim();
    this.connectedAt = Date.now();
    this.lastSeenAt = Date.now();
    this._seq = 0;
    this._pending = new Map();
    // tabId -> CdpClientSession
    this.tabOwners = new Map();
    this.closed = false;

    const chromeMatch = /Chrome\/([\d.]+)/.exec(this.userAgent);
    this.product = chromeMatch ? `Chrome/${chromeMatch[1]}` : 'Chrome/158.0.0.0';
  }

  rpc(method, params = {}, timeoutMs = 12000) {
    if (this.closed || this.ws.readyState !== 1) {
      return Promise.reject(new Error('Extension connection closed.'));
    }
    const id = ++this._seq;
    return new Promise((resolve, reject) => {
      const timer = setTimeout(() => {
        this._pending.delete(id);
        reject(new Error(`Extension RPC timed out: ${method}`));
      }, timeoutMs);
      this._pending.set(id, { resolve, reject, timer });
      try {
        this.ws.send(JSON.stringify({ id, method, params }));
      } catch (err) {
        clearTimeout(timer);
        this._pending.delete(id);
        reject(err);
      }
    });
  }

  handleMessage(msg) {
    this.lastSeenAt = Date.now();
    if (msg.type === 'pong') return;
    if (typeof msg.id === 'number' && this._pending.has(msg.id)) {
      const entry = this._pending.get(msg.id);
      this._pending.delete(msg.id);
      clearTimeout(entry.timer);
      if (msg.error) {
        const err = new Error(msg.error.message || 'Extension RPC failed.');
        err.code = msg.error.code || 'EXTENSION_ERROR';
        err.details = msg.error.details;
        entry.reject(err);
      } else {
        entry.resolve(msg.result);
      }
      return;
    }
    if (msg.type === 'event') {
      const ev = msg.event;
      const p = msg.params || {};
      if (ev === 'debugger.event' && typeof p.tabId === 'number') {
        this.tabOwners.get(p.tabId)?.onDebuggerEvent(p.tabId, p.cdpSessionId, p.method, p.params);
      } else if ((ev === 'debugger.detach' || ev === 'tab.removed') && typeof p.tabId === 'number') {
        const owner = this.tabOwners.get(p.tabId);
        this.tabOwners.delete(p.tabId);
        owner?.onTabDetachedOrRemoved(p.tabId);
      } else if (ev === 'tab.popupCreated' && typeof p.tabId === 'number') {
        let owner = typeof p.openerTabId === 'number' ? this.tabOwners.get(p.openerTabId) : null;
        if (!owner) {
          // Route to the most recently active CDP session on this extension peer
          for (const candidate of this.tabOwners.values()) owner = candidate;
        }
        if (owner) {
          this.tabOwners.set(p.tabId, owner);
          owner.onPopupAttached(p.tabId, p.targetInfo);
        } else {
          void this.rpc('agy.detachTab', { tabId: p.tabId }).catch(() => {});
        }
      }
    }
  }

  ping() {
    if (!this.closed && this.ws.readyState === 1) {
      try { this.ws.send(JSON.stringify({ type: 'ping', ts: Date.now() })); } catch {}
    }
  }

  dispose() {
    if (this.closed) return;
    this.closed = true;
    for (const [, p] of this._pending) {
      clearTimeout(p.timer);
      p.reject(new Error('Extension disconnected.'));
    }
    this._pending.clear();
    const sessions = new Set(this.tabOwners.values());
    this.tabOwners.clear();
    for (const s of sessions) s.close('Extension disconnected');
  }
}

class CdpClientSession {
  constructor(token, peer, onDispose) {
    this.token = token;
    this.peer = peer;
    this.onDispose = onDispose;
    this.ws = null;
    this._seq = 0;
    // tabId -> { tabId, sessionId, targetInfo, kind, extraSessions: Set<string>, childSessions: Set<string>, preserved: boolean }
    this.tabs = new Map();
    this.browserAliasSessions = new Set();
    this.closed = false;
  }

  attachWebSocket(ws) {
    if (this.ws || this.closed) {
      try { ws.close(1008, 'Session already bound'); } catch {}
      return;
    }
    this.ws = ws;
    ws.on('message', raw => {
      void this._onPlaywrightMessage(String(raw || ''));
    });
    ws.on('close', () => {
      void this.cleanupOnDisconnect();
    });
    ws.on('error', () => {});
  }

  _send(payload) {
    if (!this.closed && this.ws && this.ws.readyState === 1) {
      try { this.ws.send(JSON.stringify(payload)); } catch {}
    }
  }

  _findTabByTargetId(targetId) {
    for (const t of this.tabs.values()) {
      if (t.targetInfo?.targetId === targetId) return t;
    }
    return null;
  }

  _findTabBySessionId(sessionId) {
    for (const t of this.tabs.values()) {
      if (t.sessionId === sessionId || t.extraSessions.has(sessionId)) {
        return { tabRecord: t, cdpSessionId: null };
      }
      if (t.childSessions.has(sessionId)) {
        return { tabRecord: t, cdpSessionId: sessionId };
      }
    }
    return null;
  }

  _registerAttachedTab(tabId, targetInfo, kind = 'work') {
    const existing = this.tabs.get(tabId);
    if (existing) return existing;
    const normalized = {
      ...targetInfo,
      targetId: targetInfo?.targetId || `ext-tab-${tabId}`,
      type: 'page',
      attached: true,
      browserContextId: targetInfo?.browserContextId || 'agy-default-context'
    };
    const record = {
      tabId,
      sessionId: `agy-tab-${++this._seq}`,
      targetInfo: normalized,
      kind,
      extraSessions: new Set(),
      childSessions: new Set(),
      preserved: kind === 'claimed'
    };
    this.tabs.set(tabId, record);
    this.peer.tabOwners.set(tabId, this);
    this._send({
      method: 'Target.attachedToTarget',
      params: {
        sessionId: record.sessionId,
        targetInfo: record.targetInfo,
        waitingForDebugger: false
      }
    });
    return record;
  }

  _emitDetached(record) {
    if (!record) return;
    this.tabs.delete(record.tabId);
    if (this.peer.tabOwners.get(record.tabId) === this) {
      this.peer.tabOwners.delete(record.tabId);
    }
    for (const extraId of record.extraSessions) {
      for (const bAlias of this.browserAliasSessions) {
        this._send({
          sessionId: bAlias,
          method: 'Target.detachedFromTarget',
          params: { sessionId: extraId, targetId: record.targetInfo?.targetId }
        });
      }
    }
    record.extraSessions.clear();
    this._send({
      method: 'Target.detachedFromTarget',
      params: {
        sessionId: record.sessionId,
        targetId: record.targetInfo?.targetId
      }
    });
  }

  onPopupAttached(tabId, targetInfo) {
    this._registerAttachedTab(tabId, targetInfo, 'popup');
  }

  onTabDetachedOrRemoved(tabId) {
    const record = this.tabs.get(tabId);
    if (record) this._emitDetached(record);
  }

  onDebuggerEvent(tabId, cdpSessionId, method, params) {
    const record = this.tabs.get(tabId);
    if (!record) return;
    if (method === 'Target.targetInfoChanged' && params?.targetInfo?.targetId === record.targetInfo.targetId) {
      Object.assign(record.targetInfo, params.targetInfo, {
        browserContextId: record.targetInfo.browserContextId
      });
    }
    if (method === 'Target.attachedToTarget' && params?.sessionId) {
      record.childSessions.add(params.sessionId);
    } else if (method === 'Target.detachedFromTarget' && params?.sessionId) {
      record.childSessions.delete(params.sessionId);
    }

    if (cdpSessionId) {
      this._send({ sessionId: cdpSessionId, method, params });
      return;
    }
    if (method === 'Runtime.bindingCalled' && typeof params?.name === 'string' && params.name.startsWith('__agy')) {
      for (const extraId of record.extraSessions) {
        this._send({ sessionId: extraId, method, params });
      }
      return;
    }
    this._send({ sessionId: record.sessionId, method, params });
    for (const extraId of record.extraSessions) {
      this._send({ sessionId: extraId, method, params });
    }
  }

  async _onPlaywrightMessage(raw) {
    let msg;
    try {
      msg = JSON.parse(raw);
    } catch {
      return;
    }
    const { id, sessionId, method, params } = msg;
    try {
      const result = await this._dispatchCdp(sessionId, method, params || {});
      this._send({ id, ...(sessionId ? { sessionId } : {}), result: result ?? {} });
    } catch (err) {
      this._send({
        id,
        ...(sessionId ? { sessionId } : {}),
        error: { message: String(err?.message || err) }
      });
    }
  }

  async _dispatchCdp(sessionId, method, params) {
    // 1. Root browser session
    if (!sessionId) {
      switch (method) {
        case 'Browser.getVersion':
          return {
            protocolVersion: '1.3',
            product: this.peer.product,
            revision: '@1',
            userAgent: this.peer.userAgent,
            jsVersion: ''
          };
        case 'Browser.setDownloadBehavior':
        case 'Target.setAutoAttach':
        case 'Target.setDiscoverTargets':
          return {};
        case 'Target.getBrowserContexts':
          return { browserContextIds: [] };
        case 'Target.getTargetInfo':
          return {
            targetInfo: {
              targetId: 'agy-browser-root',
              type: 'browser',
              title: '',
              url: '',
              attached: true,
              canAccessOpener: false
            }
          };
        case 'Target.attachToBrowserTarget': {
          const alias = `agy-bsess-${++this._seq}`;
          this.browserAliasSessions.add(alias);
          return { sessionId: alias };
        }
        case 'Target.createTarget': {
          const created = await this.peer.rpc('agy.createWorkTab', {
            url: params.url || 'about:blank',
            active: true
          });
          const record = this._registerAttachedTab(created.tabId, created.targetInfo, 'work');
          return { targetId: record.targetInfo.targetId };
        }
        case 'Target.closeTarget': {
          const record = this._findTabByTargetId(params.targetId);
          if (!record) return { success: false };
          this._emitDetached(record);
          await this.peer.rpc('agy.closeTab', { tabId: record.tabId }).catch(() => {});
          return { success: true };
        }
        case 'Target.activateTarget': {
          const record = this._findTabByTargetId(params.targetId);
          if (record) {
            await this.peer.rpc('agy.cdpSend', {
              tabId: record.tabId,
              cdpSessionId: null,
              cdpMethod: 'Page.bringToFront',
              cdpParams: {}
            });
          }
          return {};
        }
        default: {
          const first = this.tabs.values().next().value;
          if (!first) return {};
          return await this.peer.rpc('agy.cdpSend', {
            tabId: first.tabId,
            cdpSessionId: null,
            cdpMethod: method,
            cdpParams: params
          });
        }
      }
    }

    // 2. Browser-level alias session created via Target.attachToBrowserTarget (used by context.newCDPSession(page))
    if (this.browserAliasSessions.has(sessionId)) {
      if (method === 'Target.attachToTarget') {
        const record = this._findTabByTargetId(params.targetId);
        if (!record) throw new Error(`Target not found: ${params.targetId}`);
        const extraId = `agy-cdpsess-${++this._seq}`;
        record.extraSessions.add(extraId);
        return { sessionId: extraId };
      }
      if (method === 'Target.detachFromTarget') {
        const targetSess = params.sessionId;
        for (const rec of this.tabs.values()) {
          if (rec.extraSessions.delete(targetSess)) {
            this._send({
              sessionId,
              method: 'Target.detachedFromTarget',
              params: { sessionId: targetSess, targetId: rec.targetInfo?.targetId }
            });
            break;
          }
        }
        return {};
      }
      if (method === 'Runtime.runIfWaitingForDebugger') return {};
    }

    // 3. Tab session, extra CDP session, or child OOPIF session
    const resolved = this._findTabBySessionId(sessionId);
    if (!resolved) throw new Error(`Session not found: ${sessionId}`);
    const { tabRecord, cdpSessionId } = resolved;

    if (method === 'Target.getTargetInfo' && !params.targetId && !cdpSessionId) {
      return { targetInfo: tabRecord.targetInfo };
    }
    if (method === 'Target.detachFromTarget' && params.sessionId && tabRecord.extraSessions.delete(params.sessionId)) {
      return {};
    }
    return await this.peer.rpc('agy.cdpSend', {
      tabId: tabRecord.tabId,
      cdpSessionId,
      cdpMethod: method,
      cdpParams: params
    });
  }

  async claimUserTab({ tabId, expectedUrl, expectedTitle }) {
    const claimed = await this.peer.rpc('agy.claimUserTab', { tabId, expectedUrl, expectedTitle });
    const record = this._registerAttachedTab(claimed.tabId, claimed.targetInfo, 'claimed');
    return {
      tabId: record.tabId,
      targetId: record.targetInfo.targetId,
      url: record.targetInfo.url
    };
  }

  async releasePreservedTabs({ keepOpenUrls = [] } = {}) {
    // Any still-attached tabs at browser_session end are preserved deliverable or claimed tabs:
    // detach chrome.debugger so the yellow debug infobar disappears immediately while leaving the tabs open!
    const remaining = [...this.tabs.values()];
    for (const rec of remaining) {
      rec.preserved = true;
      this._emitDetached(rec);
      await this.peer.rpc('agy.detachTab', { tabId: rec.tabId }).catch(() => {});
    }
    return { detachedCount: remaining.length, keepOpenUrls: keepOpenUrls.length };
  }

  async cleanupOnDisconnect() {
    if (this.closed) return;
    this.closed = true;
    const remaining = [...this.tabs.values()];
    this.tabs.clear();
    for (const rec of remaining) {
      if (this.peer.tabOwners.get(rec.tabId) === this) {
        this.peer.tabOwners.delete(rec.tabId);
      }
      if (rec.preserved || rec.kind === 'claimed') {
        await this.peer.rpc('agy.detachTab', { tabId: rec.tabId }).catch(() => {});
      } else {
        await this.peer.rpc('agy.closeTab', { tabId: rec.tabId }).catch(() => {});
      }
    }
    this.onDispose?.(this.token);
  }

  close(reason = 'Closed') {
    if (this.closed) return;
    try { this.ws?.close(1000, reason); } catch {}
    void this.cleanupOnDisconnect();
  }
}

export class ExtensionRelayHub {
  constructor({ extToken = randomBytes(32).toString('hex'), clientToken = randomBytes(32).toString('hex'), allowTestOrigins = false } = {}) {
    this.extToken = extToken;
    this.clientToken = clientToken;
    this.allowTestOrigins = allowTestOrigins;
    this.peers = new Map();
    this.sessions = new Map();
    this.waiters = new Set();
    this.port = 0;
    this.httpServer = null;
    this.wss = null;
    this.heartbeatTimer = null;
  }

  get httpUrl() { return `http://127.0.0.1:${this.port}`; }
  get extWsUrl() { return `ws://127.0.0.1:${this.port}/extension`; }

  async start(port = 0) {
    this.httpServer = createServer((req, res) => {
      void this._handleHttp(req, res);
    });
    this.wss = new WebSocketServer({ noServer: true });
    this.httpServer.on('upgrade', (req, socket, head) => {
      const url = new URL(req.url || '/', 'http://127.0.0.1');
      const origin = req.headers.origin;
      if (url.pathname === '/extension') {
        if (!this.allowTestOrigins && origin && origin !== AGY_EXTENSION_ORIGIN) {
          socket.destroy();
          return;
        }
        this.wss.handleUpgrade(req, socket, head, ws => this._handleExtensionSocket(ws));
        return;
      }
      if (url.pathname.startsWith('/cdp/')) {
        // Strictly forbid browser/webpage Origins from ever connecting to /cdp/*
        if (origin) {
          socket.destroy();
          return;
        }
        const token = url.pathname.slice(5);
        const session = this.sessions.get(token);
        if (!session) {
          socket.destroy();
          return;
        }
        this.wss.handleUpgrade(req, socket, head, ws => session.attachWebSocket(ws));
        return;
      }
      socket.destroy();
    });

    await new Promise((resolve, reject) => {
      this.httpServer.once('error', reject);
      this.httpServer.listen(port, '127.0.0.1', () => {
        this.httpServer.removeListener('error', reject);
        resolve();
      });
    });
    this.port = this.httpServer.address().port;

    this.heartbeatTimer = setInterval(() => {
      for (const peer of this.peers.values()) peer.ping();
    }, 20000);
    this.heartbeatTimer.unref?.();

    return {
      port: this.port,
      httpUrl: this.httpUrl,
      extWsUrl: this.extWsUrl,
      extToken: this.extToken,
      clientToken: this.clientToken
    };
  }

  async stop() {
    clearInterval(this.heartbeatTimer);
    for (const s of [...this.sessions.values()]) s.close('Hub stopped');
    this.sessions.clear();
    for (const p of [...this.peers.values()]) {
      p.dispose();
      try { p.ws.close(1000, 'Hub stopped'); } catch {}
    }
    this.peers.clear();
    await new Promise(resolve => this.wss ? this.wss.close(() => resolve()) : resolve());
    await new Promise(resolve => this.httpServer ? this.httpServer.close(() => resolve()) : resolve());
  }

  _handleExtensionSocket(ws) {
    let peer = null;
    const authTimer = setTimeout(() => {
      if (!peer) {
        try { ws.close(1008, 'Hello timeout'); } catch {}
      }
    }, 5000);

    ws.on('message', raw => {
      let msg;
      try {
        msg = JSON.parse(String(raw || ''));
      } catch {
        try { ws.close(1003, 'Invalid JSON'); } catch {}
        return;
      }
      if (!peer) {
        clearTimeout(authTimer);
        if (msg?.type !== 'hello' || msg.token !== this.extToken) {
          try { ws.close(1008, 'Unauthorized'); } catch {}
          return;
        }
        if (!this.allowTestOrigins && msg.extensionId !== AGY_EXTENSION_ID) {
          try { ws.close(1008, 'Unknown extension ID'); } catch {}
          return;
        }
        // Replace any stale socket from the exact same browser runtime instanceId
        const instId = String(msg.instanceId || '').trim();
        if (instId) {
          for (const [oldId, oldPeer] of this.peers) {
            if (oldPeer.instanceId === instId && oldPeer.ws !== ws) {
              this.peers.delete(oldId);
              oldPeer.dispose();
              try { oldPeer.ws.close(1000, 'Replaced by fresh connection'); } catch {}
            }
          }
        }
        peer = new ExtensionPeer(ws, msg);
        this.peers.set(peer.id, peer);
        try { ws.send(JSON.stringify({ type: 'welcome', hubPid: process.pid })); } catch {}
        for (const w of [...this.waiters]) w();
        return;
      }
      peer.handleMessage(msg);
    });

    ws.on('close', () => {
      clearTimeout(authTimer);
      if (peer) {
        this.peers.delete(peer.id);
        peer.dispose();
      }
    });

    ws.on('error', () => {});
  }

  _pickPeer(email = '', peerId = '') {
    const cleanPeerId = String(peerId || '').trim();
    const cleanEmail = String(email || '').trim().toLowerCase();
    const alive = [...this.peers.values()].filter(p => !p.closed && p.ws.readyState === 1);
    if (alive.length === 0) return null;
    if (cleanPeerId) {
      return alive.find(p => p.id === cleanPeerId) ?? null;
    }
    if (cleanEmail) {
      const exact = alive.find(p => p.profileEmail === cleanEmail);
      if (exact) return exact;
      // If only 1 peer is connected and its profileEmail wasn't exposed by Chrome identity, allow it
      if (alive.length === 1 && !alive[0].profileEmail) return alive[0];
      return null;
    }
    return alive.sort((a, b) => b.lastSeenAt - a.lastSeenAt)[0];
  }

  async _waitForPeer(email = '', waitMs = 0, peerId = '') {
    let peer = this._pickPeer(email, peerId);
    if (peer || waitMs <= 0) return peer;
    const deadline = Date.now() + waitMs;
    while (Date.now() < deadline) {
      await new Promise(resolve => {
        let timer = null;
        const wake = () => { clearTimeout(timer); this.waiters.delete(wake); resolve(); };
        this.waiters.add(wake);
        timer = setTimeout(wake, Math.min(250, Math.max(25, deadline - Date.now())));
      });
      peer = this._pickPeer(email, peerId);
      if (peer) return peer;
    }
    return null;
  }

  async _readJsonBody(req) {
    const chunks = [];
    let size = 0;
    for await (const chunk of req) {
      size += chunk.length;
      if (size > 256 * 1024) throw new Error('Payload too large');
      chunks.push(chunk);
    }
    if (chunks.length === 0) return {};
    return JSON.parse(Buffer.concat(chunks).toString('utf8'));
  }

  _sendJson(res, status, body) {
    const data = JSON.stringify(body);
    res.writeHead(status, {
      'Content-Type': 'application/json; charset=utf-8',
      'Cache-Control': 'no-store'
    });
    res.end(data);
  }

  async _handleHttp(req, res) {
    // Reject any browser cross-origin HTTP call to the control API
    if (req.headers.origin) {
      this._sendJson(res, 403, { ok: false, error: { code: 'FORBIDDEN', message: 'Browser origins cannot access hub control API.' } });
      return;
    }
    const auth = req.headers.authorization || '';
    if (auth !== `Bearer ${this.clientToken}`) {
      this._sendJson(res, 401, { ok: false, error: { code: 'UNAUTHORIZED', message: 'Invalid client token.' } });
      return;
    }
    const url = new URL(req.url || '/', 'http://127.0.0.1');
    try {
      if (req.method === 'GET' && url.pathname === '/health') {
        const alive = [...this.peers.values()].filter(p => !p.closed && p.ws.readyState === 1);
        this._sendJson(res, 200, {
          ok: true,
          pid: process.pid,
          port: this.port,
          extensionCount: alive.length,
          profiles: alive.map(p => ({ id: p.id, email: p.profileEmail, version: p.version, product: p.product }))
        });
        return;
      }

      if (req.method === 'POST' && url.pathname === '/sessions') {
        const body = await this._readJsonBody(req);
        const peer = await this._waitForPeer(body.email || '', Math.min(8000, Math.max(0, Number(body.waitMs || 0))), body.peerId || '');
        if (!peer) {
          this._sendJson(res, 404, { ok: false, error: { code: 'EXTENSION_NOT_CONNECTED', message: 'AGY Chrome Extension is not connected for the requested profile.' } });
          return;
        }
        const sessionToken = randomBytes(24).toString('hex');
        const session = new CdpClientSession(sessionToken, peer, tok => this.sessions.delete(tok));
        this.sessions.set(sessionToken, session);
        this._sendJson(res, 200, {
          ok: true,
          sessionToken,
          cdpWsUrl: `ws://127.0.0.1:${this.port}/cdp/${sessionToken}`,
          profileEmail: peer.profileEmail,
          extensionVersion: peer.version
        });
        return;
      }

      const sessionMatch = /^\/sessions\/([0-9a-f]+)\/([a-z-]+)$/.exec(url.pathname);
      if (req.method === 'POST' && sessionMatch) {
        const [, tok, action] = sessionMatch;
        const session = this.sessions.get(tok);
        if (!session || session.closed) {
          this._sendJson(res, 404, { ok: false, error: { code: 'SESSION_NOT_FOUND', message: 'Extension CDP session not found.' } });
          return;
        }
        const body = await this._readJsonBody(req);
        if (action === 'list-user-tabs') {
          const result = await session.peer.rpc('agy.listUserTabs', {});
          this._sendJson(res, 200, { ok: true, tabs: result?.tabs ?? [] });
          return;
        }
        if (action === 'claim-user-tab') {
          const claimed = await session.claimUserTab(body);
          this._sendJson(res, 200, { ok: true, ...claimed });
          return;
        }
        if (action === 'release-preserved') {
          const released = await session.releasePreservedTabs(body);
          this._sendJson(res, 200, { ok: true, ...released });
          return;
        }
        if (action === 'tab-group-info') {
          let tabId = body.tabId;
          if (tabId === undefined && body.url) {
            for (const rec of session.tabs.values()) {
              if (rec.targetInfo?.url === body.url) { tabId = rec.tabId; break; }
            }
          }
          if (tabId === undefined && session.tabs.size === 1) {
            tabId = [...session.tabs.keys()][0];
          }
          if (tabId === undefined) {
            this._sendJson(res, 400, { ok: false, error: { code: 'TAB_NOT_FOUND', message: 'No matching attached tabId.' } });
            return;
          }
          const groupInfo = await session.peer.rpc('agy.getTabGroupInfo', { tabId });
          this._sendJson(res, 200, { ok: true, groupInfo });
          return;
        }
      }

      this._sendJson(res, 404, { ok: false, error: { code: 'NOT_FOUND', message: 'Unknown endpoint.' } });
    } catch (err) {
      this._sendJson(res, 400, {
        ok: false,
        error: {
          code: err?.code || 'HUB_ERROR',
          message: String(err?.message || err),
          ...(err?.details ? { details: err.details } : {})
        }
      });
    }
  }
}

async function hubFetch(info, path, { method = 'GET', body, timeoutMs = 4000 } = {}) {
  const res = await fetch(`${info.httpUrl}${path}`, {
    method,
    headers: {
      Authorization: `Bearer ${info.clientToken}`,
      ...(body !== undefined ? { 'Content-Type': 'application/json' } : {})
    },
    ...(body !== undefined ? { body: JSON.stringify(body) } : {}),
    signal: AbortSignal.timeout(timeoutMs)
  });
  return await res.json();
}

export async function readAliveHubState() {
  const file = hubStateFilePath();
  try {
    if (!existsSync(file)) return null;
    const state = JSON.parse(readFileSync(file, 'utf8'));
    if (!state?.httpUrl || !state?.clientToken || !state?.extWsUrl || !state?.extToken) return null;
    const health = await hubFetch(state, '/health', { timeoutMs: 700 });
    if (health?.ok) return { ...state, health };
  } catch {}
  return null;
}

export async function ensureExtensionHub() {
  ensureNativeMessagingHostRegistered();
  const existing = await readAliveHubState();
  if (existing) return existing;

  const dir = agyAppDataDir();
  mkdirSync(dir, { recursive: true });
  const child = spawn(process.execPath, [HUB_FILE_PATH, '--daemon'], {
    detached: true,
    windowsHide: true,
    stdio: 'ignore'
  });
  child.on('error', () => {});
  child.unref();

  const deadline = Date.now() + 5000;
  while (Date.now() < deadline) {
    const ready = await readAliveHubState();
    if (ready) return ready;
    await new Promise(r => setTimeout(r, 90));
  }
  throw new Error('Failed to start AGY Extension Relay Hub daemon.');
}

export class ExtensionHubClient {
  constructor(hubInfo) {
    this.hubInfo = hubInfo;
  }

  static async connect(customHubInfo = null) {
    if (customHubInfo) return new ExtensionHubClient(customHubInfo);
    const info = await ensureExtensionHub();
    return new ExtensionHubClient(info);
  }

  async health() {
    return await hubFetch(this.hubInfo, '/health', { timeoutMs: 1500 });
  }

  async createCdpSession({ email = '', peerId = '', waitMs = 0 } = {}) {
    return await hubFetch(this.hubInfo, '/sessions', {
      method: 'POST',
      body: { email, ...(peerId ? { peerId } : {}), waitMs },
      timeoutMs: Math.max(3500, waitMs + 2000)
    });
  }

  async listUserTabs(sessionToken) {
    return await hubFetch(this.hubInfo, `/sessions/${sessionToken}/list-user-tabs`, {
      method: 'POST',
      body: {},
      timeoutMs: 6000
    });
  }

  async claimUserTab(sessionToken, { tabId, expectedUrl, expectedTitle }) {
    return await hubFetch(this.hubInfo, `/sessions/${sessionToken}/claim-user-tab`, {
      method: 'POST',
      body: { tabId, expectedUrl, expectedTitle },
      timeoutMs: 8000
    });
  }

  async releasePreservedTabs(sessionToken) {
    return await hubFetch(this.hubInfo, `/sessions/${sessionToken}/release-preserved`, {
      method: 'POST',
      body: {},
      timeoutMs: 5000
    });
  }

  async getTabGroupInfo(sessionToken, query = {}) {
    return await hubFetch(this.hubInfo, `/sessions/${sessionToken}/tab-group-info`, {
      method: 'POST',
      body: query,
      timeoutMs: 5000
    });
  }
}

// Standalone daemon entrypoint: `node src/extension-hub.mjs --daemon`
if (process.argv[1] && resolvePathSafe(process.argv[1]) === resolvePathSafe(HUB_FILE_PATH) && process.argv.includes('--daemon')) {
  const existing = await readAliveHubState();
  if (existing) {
    process.exit(0);
  }
  const hub = new ExtensionRelayHub();
  const started = await hub.start(0);
  const file = hubStateFilePath();
  mkdirSync(dirname(file), { recursive: true });
  writeFileSync(file, JSON.stringify({
    pid: process.pid,
    ...started,
    startedAt: new Date().toISOString()
  }, null, 2) + '\n', 'utf8');
}

function resolvePathSafe(p) {
  try { return p.replace(/\\/g, '/').toLowerCase(); } catch { return ''; }
}
