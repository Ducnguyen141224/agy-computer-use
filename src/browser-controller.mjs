import { spawn } from 'node:child_process';
import { randomUUID } from 'node:crypto';
import { existsSync, mkdirSync, readdirSync, readFileSync, rmSync } from 'node:fs';
import { createConnection } from 'node:net';
import { tmpdir } from 'node:os';
import { join } from 'node:path';
import { chromium } from 'playwright-core';
import { annotatePng, fitPng } from './som-png.mjs';
import {
  AGY_EXTENSION_DIR,
  AGY_EXTENSION_ORIGIN,
  ExtensionHubClient,
  findChromeProfilesWithExtension,
  isExtensionInstalledInChromeProfile
} from './extension-hub.mjs';

export class BrowserError extends Error {
  constructor(code, message, details) { super(message); this.code = code; this.details = details; }
}
const fail = (code, message, details) => { throw new BrowserError(code, message, details); };
const sleep = ms => new Promise(resolve => setTimeout(resolve, ms));
const bounded = (text, limit) => { let length = Math.min(text.length, limit); if (length && /[\uD800-\uDBFF]/.test(text[length - 1])) length--; return text.slice(0, length); };
export function browserUrl(value) {
  if (value === 'about:blank') return value;
  let url; try { url = new URL(value); } catch { fail('INVALID_URL', 'Use an absolute HTTP(S) URL or about:blank.'); }
  if (!['http:', 'https:'].includes(url.protocol) || url.username || url.password) fail('INVALID_URL', 'Only HTTP(S) URLs without embedded credentials and about:blank are supported.');
  return url.href;
}

const INTERACTIVE_SELECTOR = 'a[href],button,input:not([type=hidden]),textarea,select,output,[role]:not([role="presentation"]):not([role="none"]),[contenteditable]:not([contenteditable="false"]),summary,[onclick],[tabindex]:not([tabindex="-1"])';

const DIACRITIC_CLASSES = {
  a: '[aàáảãạăằắẳẵặâầấẩẫậäåæ][\\u0300-\\u036f]*',
  c: '[cçćč][\\u0300-\\u036f]*',
  d: '[dđðď][\\u0300-\\u036f]*',
  e: '[eèéẻẽẹêềếểễệë][\\u0300-\\u036f]*',
  i: '[iìíỉĩịïî][\\u0300-\\u036f]*',
  n: '[nñńň][\\u0300-\\u036f]*',
  o: '[oòóỏõọôồốổỗộơờớởỡợöøőœ][\\u0300-\\u036f]*',
  s: '[sśšş][\\u0300-\\u036f]*',
  u: '[uùúủũụưừứửữựüûűů][\\u0300-\\u036f]*',
  y: '[yỳýỷỹỵÿ][\\u0300-\\u036f]*',
  z: '[zźżž][\\u0300-\\u036f]*'
};

function buildDiacriticRegex(query) {
  const trimmed = String(query ?? '').trim();
  if (!trimmed || trimmed.length > 160) return null;
  const base = trimmed.normalize('NFD').replace(/[\u0300-\u036f]/g, '').replace(/[\u0110\u0111]/g, 'd');
  let pattern = '';
  let inSpace = false;
  for (const ch of base) {
    if (/\s/.test(ch)) {
      if (!inSpace) { pattern += '\\s+'; inSpace = true; }
      continue;
    }
    inSpace = false;
    const lower = ch.toLowerCase();
    if (DIACRITIC_CLASSES[lower]) pattern += DIACRITIC_CLASSES[lower];
    else if (/[a-z]/i.test(ch)) pattern += ch.replace(/[.*+?^${}()|[\]\\]/g, '\\$&') + '[\\u0300-\\u036f]*';
    else pattern += ch.replace(/[.*+?^${}()|[\]\\]/g, '\\$&');
  }
  try { return pattern ? new RegExp(pattern, 'iu') : null; } catch { return null; }
}

const DEFAULT_BANNER_CAPTION = 'Antigravity is using your computer  ·  ESC to cancel';
const browserCaption = () => DEFAULT_BANNER_CAPTION;

const normalizeKeyPart = part => ({
  Ctrl: 'Control', Esc: 'Escape', Up: 'ArrowUp', Down: 'ArrowDown', Left: 'ArrowLeft', Right: 'ArrowRight'
}[part] ?? part);

// Fixed internal DOM inspection, never user-provided JavaScript. No globals are exported to the page.
function elementInfo(element) {
  if (!element.isConnected) return null;
  const tag = element.tagName.toLowerCase(), type = (element.getAttribute('type') ?? '').toLowerCase();
  const isEditable = !!element.isContentEditable && !['input', 'textarea', 'select', 'button', 'a', 'summary'].includes(tag);
  const explicitRole = element.getAttribute('role');
  const role = explicitRole || (isEditable ? 'textbox' : ({ button: 'button', a: 'link', textarea: 'textbox', select: 'combobox', summary: 'button', output: 'status', input: type === 'checkbox' ? 'checkbox' : type === 'radio' ? 'radio' : ['button', 'submit', 'reset'].includes(type) ? 'button' : 'textbox' }[tag] ?? tag));
  const rootNode = element.getRootNode?.();
  const labelled = (element.getAttribute('aria-labelledby') ?? '').split(/\s+/).filter(Boolean).map(id => (rootNode?.getElementById?.(id) ?? element.ownerDocument.getElementById(id))?.textContent ?? '').join(' ').trim();
  const contentNameRoles = ['button', 'link', 'tab', 'menuitem', 'menuitemcheckbox', 'menuitemradio', 'option', 'treeitem', 'switch'];
  const textLabel = !isEditable && (['button', 'a', 'summary'].includes(tag) || contentNameRoles.includes(role)) ? (element.innerText ?? '').replace(/\s+/g, ' ').trim() : '';
  const name = element.getAttribute('aria-label') || labelled || [...(element.labels ?? [])].map(label => label.innerText).join(' ').trim() || textLabel || element.getAttribute('placeholder') || element.getAttribute('aria-placeholder') || element.getAttribute('data-placeholder') || element.getAttribute('title') || '';
  const password = tag === 'input' && type === 'password';
  let value;
  if (!password) {
    if (tag === 'input' || tag === 'textarea' || tag === 'select' || tag === 'output') {
      value = String(element.value ?? '').slice(0, 10000);
    } else {
      const ed = isEditable ? element : (role === 'textbox' ? element.querySelector('[contenteditable]:not([contenteditable="false"])') : null);
      if (ed) {
        const rawTC = (ed.textContent ?? '').replace(/[\u200B\uFEFF]/g, '');
        value = (!rawTC ? '' : (ed.innerText ?? rawTC).replace(/[\u200B\uFEFF]/g, '').replace(/\r\n/g, '\n').replace(/\n$/, '')).slice(0, 10000);
      }
    }
  }
  const box = element.getBoundingClientRect(); const style = getComputedStyle(element);
  return { tag, type, role, name: name.slice(0, 500), password, value, contenteditable: isEditable || undefined, checked: typeof element.checked === 'boolean' ? element.checked : undefined, disabled: !!element.disabled || element.getAttribute('aria-disabled') === 'true', visible: box.width > 0 && box.height > 0 && style.visibility !== 'hidden' && style.display !== 'none' && Number(style.opacity) !== 0, href: element.closest('a[href]')?.href ?? null, bounds: { x: Math.round(box.x), y: Math.round(box.y), width: Math.round(box.width), height: Math.round(box.height) } };
}
const identity = item => JSON.stringify([item.tag, item.type, item.role, item.name, item.href]);

export class BrowserController {
  constructor(bridge) {
    this.bridge = bridge; this.browser = null; this.context = null; this.scoped = false; this.sessionId = null;
    this.tabs = new Map(); this.pages = new WeakMap(); this.interrupted = null; this.generation = 0; this.closing = null; this.pagesClosing = null; this.refSeq = 0;
    this.persistentProfile = null; this.starterPage = null; this.handoff = null; this.contextClosed = false; this.headless = false; this.channel = undefined;
    this.attached = false; this.connectionMode = 'existing';
    this.workflowActivityToken = null; this.workflowActivityGen = 0;
    this.mutatingTabCount = 0; this.lastTabActionAt = 0; this.creatingTab = false;
    this.presentedTabId = null;
    this.cachedAttachedBrowser = null; this.cachedAttachedEndpoint = null;
    this.extensionBacked = false; this.cachedExtensionBacked = false;
    this.hubClient = null; this.hubSessionToken = null;
    this.sessionCleanupListeners = null;
    this.stopWaiters = new Set();
    this.userCandidates = new Map(); this.pageCandidateIds = new WeakMap(); this.extTabCandidateIds = new Map(); this.candidateSeq = 0;
  }
  get active() { return (this.browser ? this.browser.isConnected() : !this.contextClosed) && !!this.context; }
  #profilesRoot() { return join(process.env.LOCALAPPDATA ?? tmpdir(), 'agy-computer-use', 'profiles'); }
  #profileDir(name) {
    if (!/^[A-Za-z0-9][A-Za-z0-9_-]{0,63}$/.test(name)) fail('INVALID_ARGUMENT', 'Invalid profile name.');
    return join(this.#profilesRoot(), name);
  }
  #listProfiles() {
    const root = this.#profilesRoot();
    if (!existsSync(root)) return [];
    return readdirSync(root, { withFileTypes: true }).filter(d => d.isDirectory() && /^[A-Za-z0-9][A-Za-z0-9_-]{0,63}$/.test(d.name)).map(d => d.name).sort();
  }
  #clearProfile(name) {
    if (this.active && this.persistentProfile === name) fail('PROFILE_IN_USE', 'End the active session using this profile before clearing it.');
    const dir = this.#profileDir(name);
    const existed = existsSync(dir);
    if (existed) rmSync(dir, { recursive: true, force: true });
    return { profile: name, cleared: true, existed };
  }
  #summary() {
    return {
      session_id: this.sessionId, active: this.active, scoped: this.scoped, browser: this.channel, connection: this.connectionMode,
      headless: this.headless, profile: this.persistentProfile ?? null, persistent_profile: !!this.persistentProfile, handoff: this.handoff,
      tab_count: [...this.tabs.values()].filter(tab => !tab.page.isClosed()).length, stop_reason: this.interrupted,
      transport: this.attached
        ? (this.extensionBacked ? 'AGY Chrome Extension bridge; existing login (Antigravity tab group)' : 'Chrome user-approved CDP; existing login')
        : this.persistentProfile ? 'Playwright pipe; isolated agent work profile' : 'Playwright pipe; owned temporary browser profile',
      ...(this.attached ? { extension_bridge: this.extensionBacked, ...(this.extensionBacked ? { tab_group: 'Antigravity' } : {}) } : {}),
      personal_profile_attached: this.attached && this.active, existing_personal_tabs_exposed: [...this.tabs.values()].some(tab => tab.claimedUserTab && !tab.page.isClosed()), desktop_fallback: false, memory_only_content: true
    };
  }

  async beginWorkflowActivity(signal) {
    if (this.headless || !this.active) return;
    if (this.workflowActivityToken && this.bridge.child && this.bridge.generation === this.workflowActivityGen && !this.bridge.closed) return;
    const reply = await this.bridge.request('presentation', { operation: 'begin' }, { signal });
    if (reply.ok && reply.data?.token) {
      this.workflowActivityToken = reply.data.token;
      this.workflowActivityGen = this.bridge.generation;
    }
  }

  async endWorkflowActivity() {
    const token = this.workflowActivityToken;
    const gen = this.workflowActivityGen;
    this.workflowActivityToken = null;
    this.workflowActivityGen = 0;
    if (token && this.bridge.child && this.bridge.generation === gen && !this.bridge.closed) {
      try { await this.bridge.request('presentation', { operation: 'end', token }); } catch {}
    }
  }

  async #visualCue(entry, { box = null, point = null, pulse = false, immediate = false, waitGlide = true, label = null, cue = null, metrics: preMetrics = null, promoteWindow = false } = {}) {
    if (this.headless || !this.bridge.child || this.bridge.closed || !entry || entry.page.isClosed()) return;
    try {
      const metrics = preMetrics ?? await entry.page.evaluate(() => ({
        vis: document.visibilityState === 'visible',
        wx: window.screenX, wy: window.screenY, ww: window.outerWidth, wh: window.outerHeight,
        vw: window.innerWidth, vh: window.innerHeight, title: document.title
      }));
      if (!metrics || !metrics.vw || !metrics.vh) return;
      if (metrics.vis === false || entry.tabVisible === false) {
        if (this.presentedTabId === entry.id) {
          await this.bridge.request('presentation', { operation: 'tab_visibility', tab_id: entry.id, visible: false }).catch(() => {});
        }
        return;
      }
      this.presentedTabId = entry.id;
      await this.bridge.request('presentation', {
        operation: 'cue',
        tab_id: entry.id,
        tab_visible: true,
        ...(promoteWindow ? { promote_window: true } : {}),
        ...(metrics.title ? { title: String(metrics.title).slice(0, 280) } : {}),
        window_x: Math.round(metrics.wx ?? 0),
        window_y: Math.round(metrics.wy ?? 0),
        window_width: Math.round(metrics.ww ?? 0),
        window_height: Math.round(metrics.wh ?? 0),
        viewport_width: Math.round(metrics.vw),
        viewport_height: Math.round(metrics.vh),
        emulated_viewport: entry.page.viewportSize() !== null,
        ...(point ? { x: Math.round(point.x), y: Math.round(point.y) } : {}),
        ...(box && box.width > 0 && box.height > 0 ? {
          box_x: Math.round(box.x), box_y: Math.round(box.y),
          box_width: Math.round(box.width), box_height: Math.round(box.height)
        } : {}),
        pulse: !!pulse,
        immediate: !!immediate,
        wait_glide: waitGlide !== false,
        ...(cue ? { cue } : {}),
        ...(label ? { label } : {})
      });
    } catch { /* Never interrupt Playwright delivery if visual cue lookup cannot map window coordinates. */ }
  }

  async request(name, args, { signal } = {}) {
    let entry = null, createdPage = null, mutating = false, tabMutationCounted = false, timer, abort, onEntryClosed = null, cancelledCleanup, activityToken = null, activityGeneration = 0, finishing = false, cancelled = null;
    const releaseActivity = async () => {
      const token = activityToken; activityToken = null;
      if (token && this.bridge.child && this.bridge.generation === activityGeneration && !this.bridge.closed) {
        let released = false;
        try { released = (await this.bridge.request('presentation', { operation: 'end', token })).ok === true; } catch {}
        if (!released) this.bridge.invalidate();
      }
    };
    try {
      if (name === 'browser_session' && args.operation === 'info') return { ok: true, data: this.#summary() };
      if (name === 'browser_session' && args.operation === 'end') { await this.close(); return { ok: true, data: { ...this.#summary(), ended: true } }; }
      if (name === 'browser_session' && args.operation === 'list_profiles') return { ok: true, data: { profiles: this.#listProfiles(), personal_profile_attached: false } };
      if (name === 'browser_session' && args.operation === 'list_chrome_profiles') {
        const info = BrowserController.#readChromeLocalProfiles();
        return { ok: true, data: { chrome_profiles: info.profiles, count: info.profiles.length, show_picker_on_startup: info.showPickerOnStartup } };
      }
      if (name === 'browser_session' && args.operation === 'clear_profile') return { ok: true, data: this.#clearProfile(args.profile) };
      if (signal?.aborted) fail('CANCELLED', 'Browser request cancelled before execution.', { delivery: 'not_sent' });
      if (name === 'browser_tabs' && args.operation === 'list') {
        this.#connected(); return { ok: true, data: { ...this.#summary(), tabs: await Promise.all([...this.tabs.values()].filter(tab => !tab.page.isClosed()).map(tab => this.#tabInfo(tab))) } };
      }
      if (name === 'browser_tabs' && args.operation === 'list_user_tabs') {
        this.#connected();
        if (!this.attached) return { ok: true, data: { ...this.#summary(), user_tabs: [] } };
        if (this.extensionBacked && this.hubClient && this.hubSessionToken) {
          const reply = await this.hubClient.listUserTabs(this.hubSessionToken);
          if (!reply?.ok) fail(reply?.error?.code ?? 'BROWSER_ERROR', reply?.error?.message ?? 'Failed to list open Chrome tabs via extension.');
          const userTabs = [];
          for (const t of (reply.tabs ?? []).slice(0, 60)) {
            let cleanUrl;
            try { cleanUrl = browserUrl(t.url); } catch { continue; }
            if (cleanUrl === 'about:blank') continue;
            let cid = this.extTabCandidateIds.get(t.tabId);
            if (!cid) { cid = 'utab-' + (++this.candidateSeq); this.extTabCandidateIds.set(t.tabId, cid); }
            this.userCandidates.set(cid, { kind: 'extension_tab', chromeTabId: t.tabId });
            userTabs.push({
              candidate_id: cid,
              url: bounded(cleanUrl, 4000),
              title: bounded(String(t.title ?? ''), 300),
              ...(t.groupTitle ? { tab_group: bounded(String(t.groupTitle), 80) } : {})
            });
          }
          return { ok: true, data: { ...this.#summary(), user_tabs: userTabs } };
        }
        const userTabs = [];
        for (const page of (this.context?.pages?.() ?? []).slice(0, 60)) {
          if (page.isClosed() || this.pages.has(page)) continue;
          let cleanUrl;
          try { cleanUrl = browserUrl(page.url()); } catch { continue; }
          if (cleanUrl === 'about:blank') continue;
          let cid = this.pageCandidateIds.get(page);
          if (!cid) { cid = 'utab-' + (++this.candidateSeq); this.pageCandidateIds.set(page, cid); }
          this.userCandidates.set(cid, page);
          const title = bounded(await page.title().catch(() => ''), 300);
          userTabs.push({ candidate_id: cid, url: bounded(cleanUrl, 4000), title });
        }
        return { ok: true, data: { ...this.#summary(), user_tabs: userTabs } };
      }
      if (args.tab_id) {
        const allowUnmanaged = name === 'browser_tabs' && ['adopt', 'close', 'info'].includes(args.operation);
        const allowNonHttp = allowUnmanaged || (name === 'browser_tabs' && ['navigate', 'back', 'forward', 'reload', 'reconcile'].includes(args.operation));
        entry = this.#tab(args.tab_id, allowUnmanaged, allowNonHttp);
      }
      const isHeadless = (name === 'browser_session' && args.operation === 'start') ? args.headless === true : this.headless === true;
      const hasWorkflowLease = () => !!(this.workflowActivityToken && this.bridge.child && this.bridge.generation === this.workflowActivityGen && !this.bridge.closed);
      if (!hasWorkflowLease() || this.bridge.userStopped) {
        const scope = await this.bridge.request('system', { operation: 'control_start' }, { signal });
        if (!scope.ok) {
          if (scope.error?.code === 'USER_STOPPED') { this.stop('USER_STOPPED'); return scope; }
          if (!(isHeadless && scope.error?.code === 'DESKTOP_UNAVAILABLE')) return scope;
        }
      }
      if (this.bridge.userStopped) fail('USER_STOPPED', 'Control was stopped; resume only after a new explicit user request.');
      if (this.interrupted === 'USER_STOPPED') this.interrupted = null; // Only the bridge's explicit control_resume can clear its latch.
      const timeout = args.timeout_ms ?? (name === 'browser_session' ? 35000 : 5000);
      const dispatched = async (label = null) => {
        if (finishing || cancelled || signal?.aborted) fail(cancelled ?? 'CANCELLED', 'Request expired before input.', { delivery: 'not_sent' });
        if (!this.headless && !activityToken && !hasWorkflowLease()) {
          const activity = await this.bridge.request('presentation', { operation: 'begin', ...(label ? { label } : {}) }, { signal });
          if (!activity.ok) fail(activity.error?.code ?? 'PRESENTATION_UNAVAILABLE', activity.error?.message ?? 'Control indicator unavailable. No new input was sent.');
          activityToken = activity.data.token; activityGeneration = this.bridge.generation;
          if (finishing || cancelled) { await releaseActivity(); fail(cancelled ?? 'CANCELLED', 'Request expired before input.', { delivery: 'not_sent' }); }
        }
        if (this.bridge.userStopped || this.interrupted === 'USER_STOPPED') fail('USER_STOPPED', 'Escape stopped control; no new input was sent.', { delivery: 'not_sent' });
        if (signal?.aborted) fail('CANCELLED', 'Request cancelled before input.', { delivery: 'not_sent' });
        if (finishing || cancelled || signal?.aborted) fail(cancelled ?? 'CANCELLED', 'Request expired before input.', { delivery: 'not_sent' });
        mutating = true;
        if (entry && !tabMutationCounted) {
          tabMutationCounted = true;
          this.mutatingTabCount++;
          this.lastTabActionAt = Date.now();
        }
      };
      const cancellation = new Promise((_, reject) => {
        const cancel = (code = 'CANCELLED') => {
          cancelled = code;
          // Closing only the active mutating target or newly-created page prevents killing healthy tabs on read/preflight timeouts.
          const cleanup = code === 'TAB_CLOSED' ? null : (entry
            ? (!entry.claimedUserTab && (mutating || code === 'USER_STOPPED') ? entry.page.close({ runBeforeUnload: false }) : null)
            : (createdPage ? createdPage.close({ runBeforeUnload: false }) : (name === 'browser_session' || code === 'USER_STOPPED' ? this.stop(code) : null)));
          cancelledCleanup = cleanup ? Promise.resolve(cleanup).catch(() => {}) : null;
          reject(new BrowserError(code, code === 'TAB_CLOSED' ? 'This tab is closed. It was not replaced with the active tab.' : code === 'BROWSER_TIMEOUT' ? 'Browser operation exceeded its time budget; no action was replayed.' : 'Browser operation was cancelled; no action was replayed.', { delivery: mutating ? 'unknown' : 'not_sent' }));
        };
        abort = () => cancel('CANCELLED');
        signal?.addEventListener('abort', abort, { once: true });
        if (signal?.aborted) abort();
        if (entry && !(name === 'browser_tabs' && args.operation === 'close')) {
          onEntryClosed = () => cancel('TAB_CLOSED');
          entry.page.once('close', onEntryClosed);
          if (entry.page.isClosed()) onEntryClosed();
        }
        timer = setTimeout(() => cancel('BROWSER_TIMEOUT'), timeout + 1000);
      });
      const work = (async () => {
        if (cancelled || signal?.aborted) fail('CANCELLED', 'Browser request cancelled before execution.', { delivery: 'not_sent' });
        if (name === 'browser_session') {
          if (args.operation === 'start') return this.#start(args);
          if (args.operation === 'handoff') return this.#handoff(args);
          if (args.operation === 'resume_handoff') return this.#resumeHandoff();
          fail('INVALID_ARGUMENT', 'Unsupported browser_session operation.');
        }
        this.#connected();
        if (name === 'browser_tabs') return this.#tabs(args, entry, timeout, dispatched, async page => {
          createdPage = page;
          if (finishing || cancelled || signal?.aborted) { await page.close({ runBeforeUnload: false }); fail(cancelled ?? 'CANCELLED', 'Tab creation expired; the late work tab was closed.'); }
        });
        if (entry.dialog && name !== 'browser_dialog') fail('BROWSER_DIALOG_OPEN', 'Resolve this tab dialog explicitly before another page operation.');
        if (name === 'browser_read') return this.#read(entry, args, timeout);
        if (name === 'browser_capture') return this.#capture(entry, args, timeout);
        if (name === 'browser_wait') return this.#wait(entry, args, timeout);
        if (name === 'browser_dialog') {
          if (this.handoff?.active && ['accept', 'dismiss'].includes(args.operation)) fail('USER_HANDOFF_ACTIVE', 'User handoff is active. Call browser_session resume_handoff after user finishes.');
          return this.#dialog(entry, args, dispatched);
        }
        if (name === 'browser_act') {
          if (this.handoff?.active) fail('USER_HANDOFF_ACTIVE', 'User handoff is active. Call browser_session resume_handoff after user finishes.');
          if (entry.uncertain) fail('RECONCILIATION_REQUIRED', 'Read this tab and explicitly reconcile before new input.', { delivery: 'not_sent' });
          return this.#act(entry, args, timeout, dispatched);
        }
        fail('UNKNOWN_TOOL', 'Unknown browser tool.');
      })();
      const data = await Promise.race([work, cancellation]);
      if (cancelled) fail(cancelled, 'Browser request interrupted.');
      return { ok: true, data };
    } catch (error) {
      const code = this.interrupted === 'USER_STOPPED' || this.bridge.userStopped ? 'USER_STOPPED' : this.interrupted === 'NATIVE_CONTROL_LOST' ? 'NATIVE_CONTROL_LOST' : error.code ?? (error.name === 'TimeoutError' ? 'BROWSER_TIMEOUT' : this.browser && !this.browser.isConnected() ? 'BROWSER_DISCONNECTED' : 'BROWSER_ERROR');
      if (entry && mutating && code !== 'TAB_CLOSED') { entry.uncertain = { code }; entry.freshRead = false; }
      return { ok: false, error: { code, message: error instanceof BrowserError ? error.message : code === 'BROWSER_DISCONNECTED' ? 'Owned browser disconnected. Start a new session explicitly; no fallback was used.' : 'Browser operation failed or timed out. Inspect the same tab before any retry.', details: error.details ?? { delivery: mutating ? 'unknown' : 'not_sent', replayed_actions: 0 } } };
    } finally {
      finishing = true;
      if (entry && onEntryClosed) entry.page.removeListener('close', onEntryClosed);
      if (tabMutationCounted) {
        this.mutatingTabCount = Math.max(0, this.mutatingTabCount - 1);
        this.lastTabActionAt = Date.now();
      }
      clearTimeout(timer); if (abort) signal?.removeEventListener('abort', abort);
      await releaseActivity();
      if (cancelledCleanup) await cancelledCleanup;
      if (['USER_STOPPED', 'NATIVE_CONTROL_LOST'].includes(this.interrupted) && this.pagesClosing) await this.pagesClosing;
    }
  }
  #connected() { if (this.interrupted === 'NATIVE_CONTROL_LOST') fail('NATIVE_CONTROL_LOST', 'Native Escape/control helper was lost. The owned browser was stopped; explicitly end/start the session.'); if (!this.active) fail(this.interrupted === 'USER_STOPPED' ? 'USER_STOPPED' : 'BROWSER_DISCONNECTED', 'No connected owned browser session. Start one explicitly; there is no desktop fallback.'); }
  #tab(id, allowUnmanaged = false, allowNonHttpUrl = allowUnmanaged) {
    this.#connected(); const entry = this.tabs.get(id);
    if (!entry) fail('TAB_NOT_OWNED', 'tab_id does not belong to this browser session.');
    if (entry.page.isClosed()) fail('TAB_CLOSED', 'This tab is closed. It was not replaced with the active tab.');
    if (!entry.managed && !allowUnmanaged) fail('POPUP_NOT_ADOPTED', 'Popup is quarantined. Adopt its returned tab_id explicitly before controlling it.');
    if (!allowNonHttpUrl) browserUrl(entry.page.url());
    return entry;
  }
  async #start(args) {
    if (this.scoped) fail('BROWSER_SESSION_EXISTS', 'End the existing browser session before starting another.');
    this.scoped = true; this.interrupted = null; this.handoff = null; this.contextClosed = false; const generation = ++this.generation;
    this.channel = args.browser ?? 'chrome'; this.headless = args.headless ?? false;
    this.connectionMode = args.connection ?? 'existing'; this.attached = this.connectionMode === 'existing';
    this.persistentProfile = args.profile ?? null;
    let launched = null, persistentCtx = null;
    try {
      const channelName = this.channel === 'edge' ? 'msedge' : 'chrome';
      const commonOpts = { channel: channelName, headless: this.headless, chromiumSandbox: true, handleSIGINT: false, handleSIGTERM: false, handleSIGHUP: false, timeout: 15000, ...(this.headless ? {} : { args: ['--window-position=80,36', '--window-size=1320,920'] }) };
      let reusedAttached = false;
      let selectedChromeAccount = null;
      if (this.attached) {
        selectedChromeAccount = await this.#ensureRunningChrome(args);
        this.extensionBacked = false;
        const isTestScope = /^[0-9a-f]{32}$/i.test(process.env.AGY_DESKTOP_TEST_SCOPE ?? '');
        const hasExtTestHub = isTestScope && !!process.env.AGY_EXTENSION_HUB_TEST_URL && !!process.env.AGY_EXTENSION_HUB_TEST_TOKEN;
        const canUseExtensionHub = hasExtTestHub || (!isTestScope && Number.isInteger(this.bridge.child?.pid));

        let endpoint = BrowserController.#resolveChromeActiveWsUrl() ?? 'chrome';
        // Fixture-only selector. Production never accepts arbitrary CDP endpoints/profile paths from MCP.
        if (process.env.AGY_CHROME_CDP_TEST_ENDPOINT && isTestScope) {
          const url = new URL(process.env.AGY_CHROME_CDP_TEST_ENDPOINT);
          if (url.protocol !== 'http:' || !['127.0.0.1', 'localhost', '[::1]'].includes(url.hostname) || url.username || url.password) fail('INVALID_ARGUMENT', 'Test CDP endpoint must be loopback HTTP.');
          endpoint = url.href;
        }

        const wantEmail = String(selectedChromeAccount?.email ?? '').trim().toLowerCase();
        const extPoolKey = `agy-extension:${wantEmail || 'default'}`;

        if (canUseExtensionHub && this.cachedExtensionBacked && this.cachedAttachedBrowser?.isConnected() && this.cachedAttachedEndpoint === extPoolKey && this.cachedAttachedBrowser.contexts()[0]) {
          launched = this.cachedAttachedBrowser;
          this.extensionBacked = true;
          reusedAttached = true;
        } else {
          let extConn = null;
          if (canUseExtensionHub) {
            extConn = await this.#tryConnectExtensionBridge(selectedChromeAccount, hasExtTestHub);
          }
          if (extConn) {
            if (this.cachedAttachedBrowser) {
              const stale = this.cachedAttachedBrowser;
              this.cachedAttachedBrowser = null; this.cachedAttachedEndpoint = null; this.cachedExtensionBacked = false;
              await stale.close().catch(() => {});
            }
            launched = await chromium.connectOverCDP(extConn.cdpWsUrl, { noDefaults: true, timeout: 15000 });
            if (generation !== this.generation) { await launched.close(); fail('CANCELLED', 'Chrome extension connection was cancelled.'); }
            this.hubClient = extConn.client;
            this.hubSessionToken = extConn.sessionToken;
            this.extensionBacked = true;
            this.cachedExtensionBacked = true;
            this.cachedAttachedBrowser = launched;
            this.cachedAttachedEndpoint = extPoolKey;
            launched.on('disconnected', () => {
              if (this.cachedAttachedBrowser === launched) {
                this.cachedAttachedBrowser = null;
                this.cachedAttachedEndpoint = null;
                this.cachedExtensionBacked = false;
                this.hubSessionToken = null;
              }
            });
          } else if (!this.cachedExtensionBacked && this.cachedAttachedBrowser?.isConnected() && this.cachedAttachedEndpoint === endpoint && this.cachedAttachedBrowser.contexts()[0]) {
            launched = this.cachedAttachedBrowser;
            reusedAttached = true;
          } else {
            if (this.cachedAttachedBrowser) {
              const stale = this.cachedAttachedBrowser;
              this.cachedAttachedBrowser = null; this.cachedAttachedEndpoint = null; this.cachedExtensionBacked = false;
              await stale.close().catch(() => {});
            }
            if (!isTestScope && Number.isInteger(this.bridge.child?.pid) && endpoint.startsWith('ws://')) {
              const winRes = await this.bridge.request('windows', { query: 'chrome', limit: 12 }).catch(() => null);
              const { tabWins } = BrowserController.#classifyChromeWindows(winRes);
              if (tabWins[0]?.id) {
                await this.bridge.request('system', { operation: 'focus_window', window_id: tabWins[0].id }).catch(() => {});
                await this.bridge.request('system', { operation: 'control_end' }).catch(() => {});
              }
            }
            try {
              launched = await chromium.connectOverCDP(endpoint, { noDefaults: true, timeout: 35000 });
            } catch {
              fail('CHROME_CONNECTION_REQUIRED', `Load the AGY Computer Use extension once at chrome://extensions (Developer mode -> Load unpacked -> ${AGY_EXTENSION_DIR}) for permanent zero-prompt access, or enable chrome://inspect/#remote-debugging and approve Chrome's connection prompt. No separate browser/profile was opened.`, {
                extension_dir: AGY_EXTENSION_DIR,
                extensions_url: 'chrome://extensions',
                settings_url: 'chrome://inspect/#remote-debugging',
                fallback_opened: false
              });
            }
            if (generation !== this.generation) { await launched.close(); fail('CANCELLED', 'Chrome connection was cancelled.'); }
            this.cachedAttachedBrowser = launched;
            this.cachedAttachedEndpoint = endpoint;
            this.cachedExtensionBacked = false;
            launched.on('disconnected', () => {
              if (this.cachedAttachedBrowser === launched) {
                this.cachedAttachedBrowser = null;
                this.cachedAttachedEndpoint = null;
              }
            });
          }
        }
        const contexts = launched.contexts();
        this.browser = launched;
        this.context = (contexts.length > 1 ? [...contexts].reverse().find(c => c.pages().some(p => /^(https?:|chrome:\/\/newtab|about:blank)/i.test(p.url()))) : null) ?? contexts[0];
        if (!this.context) fail('CHROME_CONTEXT_UNAVAILABLE', 'The running Chrome did not provide its default context.');
        this.starterPage = null;
      } else if (this.persistentProfile) {
        const profileDir = this.#profileDir(this.persistentProfile);
        mkdirSync(profileDir, { recursive: true });
        persistentCtx = await chromium.launchPersistentContext(profileDir, { ...commonOpts, acceptDownloads: false, viewport: { width: 1280, height: 800 }, deviceScaleFactor: 1, serviceWorkers: 'block' });
        if (generation !== this.generation) { await persistentCtx.close(); fail('CANCELLED', 'Browser launch was cancelled.'); }
        this.context = persistentCtx;
        this.browser = persistentCtx.browser();
        const existing = persistentCtx.pages();
        this.starterPage = existing[0] ?? null;
        for (const extra of existing.slice(1)) void extra.close({ runBeforeUnload: false }).catch(() => {});
      } else {
        launched = await chromium.launch(commonOpts);
        if (generation !== this.generation) { await launched.close(); fail('CANCELLED', 'Browser launch was cancelled.'); }
        this.browser = launched;
        this.context = await launched.newContext({ acceptDownloads: false, viewport: { width: 1280, height: 800 }, deviceScaleFactor: 1, serviceWorkers: 'block' });
        this.starterPage = null;
      }
      this.context.setDefaultTimeout(5000); this.context.setDefaultNavigationTimeout(5000);
      const boundContext = this.context, boundBrowser = this.browser;
      const onPage = page => {
        if (generation !== this.generation || !this.context) return;
        if (!this.attached) { if (page !== this.starterPage) this.#register(page, false); return; }
        if (this.creatingTab) return;
        const duringTabAction = this.mutatingTabCount > 0 || (this.lastTabActionAt > 0 && Date.now() - this.lastTabActionAt < 280);
        void page.opener().then(opener => {
          if (generation !== this.generation || !this.context || page.isClosed() || this.pages.has(page)) return;
          if ((opener && this.pages.has(opener)) || duringTabAction) this.#register(page, false);
        }).catch(() => {});
      };
      const onContextClose = () => { this.contextClosed = true; };
      const onBrowserDisconnected = () => { this.interrupted ??= 'BROWSER_DISCONNECTED'; for (const tab of this.tabs.values()) this.#invalidate(tab); };
      boundContext.on('page', onPage);
      boundContext.on('close', onContextClose);
      boundBrowser?.on('disconnected', onBrowserDisconnected);
      this.sessionCleanupListeners = () => {
        (boundContext.off ?? boundContext.removeListener)?.call(boundContext, 'page', onPage);
        (boundContext.off ?? boundContext.removeListener)?.call(boundContext, 'close', onContextClose);
        if (boundBrowser) (boundBrowser.off ?? boundBrowser.removeListener)?.call(boundBrowser, 'disconnected', onBrowserDisconnected);
      };
      this.sessionId = 'browser-' + randomUUID();
      return { ...this.#summary(), reused_connection: reusedAttached, ...(selectedChromeAccount ? { selected_chrome_profile: selectedChromeAccount } : {}) };
    } catch (error) {
      if (persistentCtx) await persistentCtx.close().catch(() => {});
      if (launched && launched !== this.cachedAttachedBrowser) await launched.close().catch(() => {});
      this.browser = null; this.context = null; this.scoped = false; this.sessionId = null; this.persistentProfile = null; this.starterPage = null; this.attached = false;
      throw error;
    }
  }
  async #handoff(args) {
    this.#connected();
    const openTabs = [...this.tabs.values()].filter(tab => !tab.page.isClosed());
    const focusTab = [...openTabs].reverse().find(t => t.managed) ?? openTabs.at(-1);
    if (focusTab && !this.headless) await focusTab.page.bringToFront().catch(() => {});
    await this.endWorkflowActivity();
    await this.bridge.request('system', { operation: 'control_end' }).catch(() => {});
    this.handoff = { active: true, reason: args.reason ?? 'User handoff active' };
    if (!this.bridge.closed) await this.bridge.request('system', { operation: 'control_end' }).catch(() => {});
    return { ...this.#summary(), instructions: 'User handoff active. Wait for the user to finish, then call browser_session resume_handoff.' };
  }
  async #resumeHandoff() {
    this.#connected();
    this.handoff = null;
    for (const tab of this.tabs.values()) this.#invalidate(tab);
    const tabs = await Promise.all([...this.tabs.values()].filter(tab => !tab.page.isClosed()).map(tab => this.#tabInfo(tab)));
    return { ...this.#summary(), handoff_resumed: true, tabs };
  }
  async #attachVisibilityWatcher(entry) {
    if (this.headless || entry.visCdp || entry.page.isClosed()) return;
    try {
      const cdp = await entry.page.context().newCDPSession(entry.page);
      if (entry.page.isClosed()) { await cdp.detach().catch(() => {}); return; }
      entry.visCdp = cdp;
      const worldName = '__agy_tab_scope';
      const hookSource = "(() => { if (globalThis.__agyVisInstalled) return; globalThis.__agyVisInstalled = true; const push = () => { try { globalThis.__agyVis(document.visibilityState); } catch {} }; document.addEventListener('visibilitychange', push, { passive: true, capture: true }); window.addEventListener('pagehide', () => { try { globalThis.__agyVis('hidden'); } catch {} }, { passive: true }); window.addEventListener('pageshow', push, { passive: true }); push(); })()";
      cdp.on('Runtime.bindingCalled', ev => {
        if (ev.name !== '__agyVis') return;
        const vis = ev.payload === 'visible';
        entry.tabVisible = vis;
        if (this.presentedTabId === entry.id && this.bridge.child && !this.bridge.closed) {
          void this.bridge.request('presentation', { operation: 'tab_visibility', tab_id: entry.id, visible: vis }).catch(() => {});
        }
      });
      await cdp.send('Page.enable');
      await cdp.send('Runtime.enable');
      await cdp.send('Emulation.setFocusEmulationEnabled', { enabled: true }).catch(() => {});
      await cdp.send('Runtime.addBinding', { name: '__agyVis', executionContextName: worldName });
      await cdp.send('Page.addScriptToEvaluateOnNewDocument', { source: hookSource, worldName });
      const tree = await cdp.send('Page.getFrameTree').catch(() => null);
      const frameId = tree?.frameTree?.frame?.id;
      if (frameId) {
        const world = await cdp.send('Page.createIsolatedWorld', { frameId, worldName }).catch(() => null);
        if (world?.executionContextId) {
          await cdp.send('Runtime.evaluate', { expression: hookSource, contextId: world.executionContextId }).catch(() => {});
        }
      }
    } catch { /* Non-fatal if CDP session cannot attach */ }
  }
  #register(page, managed) {
    const existing = this.pages.get(page); if (existing) { if (managed) existing.managed = true; return existing; }
    for (const [id, tab] of this.tabs) if (this.tabs.size >= 64 && tab.page.isClosed()) this.tabs.delete(id);
    if ([...this.tabs.values()].filter(tab => !tab.page.isClosed()).length >= 16) { void page.close({ runBeforeUnload: false }).catch(() => {}); return null; }
    const entry = { id: 'tab-' + randomUUID(), page, managed, refs: new Map(), frames: new Map(), frameIds: new WeakMap(), captures: new Map(), revision: 0, dialog: null, pending: null, uncertain: null, freshRead: false, stamp: null, lastSnapshot: null, tabVisible: true, visCdp: null };
    this.pages.set(page, entry); this.tabs.set(entry.id, entry);
    void this.#attachVisibilityWatcher(entry);
    page.on('framenavigated', () => this.#invalidate(entry));
    page.on('close', () => {
      this.#invalidate(entry);
      const cdp = entry.visCdp; entry.visCdp = null;
      if (cdp) void cdp.detach().catch(() => {});
      if (this.presentedTabId === entry.id) {
        this.presentedTabId = null;
        if (this.bridge.child && !this.bridge.closed) {
          void this.bridge.request('presentation', { operation: 'tab_visibility', tab_id: entry.id, visible: false }).catch(() => {});
        }
      }
    });
    page.on('crash', () => { this.#invalidate(entry); entry.uncertain = { code: 'TAB_CRASHED' }; });
    page.on('dialog', dialog => { entry.dialog = dialog; entry.dialogWake?.(); });
    page.on('download', download => { void download.cancel().catch(() => {}); });
    return entry;
  }
  #invalidate(entry) {
    entry.revision++; entry.freshRead = false; entry.lastSnapshot = null;
    for (const ref of entry.refs.values()) void ref.handle.dispose().catch(() => {});
    entry.refs.clear(); entry.captures.clear();
    const stamp = entry.stamp; entry.stamp = null;
    if (stamp) void stamp.evaluate(state => state.observer.disconnect()).catch(() => {}).finally(() => stamp.dispose().catch(() => {}));
  }
  async #tabInfo(entry) { return { tab_id: entry.id, url: bounded(entry.page.url(), 4000), title: entry.dialog ? '' : bounded(await entry.page.title().catch(() => ''), 300), managed: entry.managed, ...(entry.claimedUserTab ? { claimed_user_tab: true } : {}), ...(entry.keepOpen ? { keep_open: true } : {}), closed: entry.page.isClosed(), dialog: !!entry.dialog, uncertain_delivery: !!entry.uncertain }; }
  #ready(entry) { if (entry.dialog) fail('BROWSER_DIALOG_OPEN', 'Resolve this tab dialog first.'); if (entry.uncertain) fail('RECONCILIATION_REQUIRED', 'Read this tab and reconcile its uncertain delivery first.'); }
  async #tabs(args, entry, timeout, dispatched, onNewPage) {
    const operation = args.operation;
    if (operation === 'claim_tab') {
      if (!this.attached) fail('INVALID_ARGUMENT', 'claim_tab applies only when attached to existing Chrome.');
      if ([...this.tabs.values()].filter(tab => !tab.page.isClosed()).length >= 16) fail('TAB_LIMIT', 'Close an owned tab before claiming another.');
      const candidate = this.userCandidates.get(args.candidate_id);
      if (candidate && candidate.kind === 'extension_tab') {
        if (!this.extensionBacked || !this.hubClient || !this.hubSessionToken) fail('BROWSER_DISCONNECTED', 'Extension bridge session is not active.');
        const expectedUrl = browserUrl(args.expected_url);
        for (const existingTab of this.tabs.values()) {
          if (!existingTab.page.isClosed() && existingTab.extensionTabId === candidate.chromeTabId) {
            fail('TAB_ALREADY_CLAIMED', 'This tab is already registered in the current browser session.');
          }
        }
        const knownPages = new Set(this.context.pages());
        let claimedPage = null;
        this.creatingTab = true;
        try {
          const claimRes = await this.hubClient.claimUserTab(this.hubSessionToken, {
            tabId: candidate.chromeTabId,
            expectedUrl,
            expectedTitle: args.expected_title
          });
          if (!claimRes?.ok) {
            fail(claimRes?.error?.code ?? 'CLAIM_MISMATCH', claimRes?.error?.message ?? 'User tab URL or title changed before claim. Verify with list_user_tabs; fail-closed without claiming.', claimRes?.error?.details);
          }
          await dispatched(DEFAULT_BANNER_CAPTION);
          const waitDeadline = Date.now() + Math.min(timeout, 3500);
          while (Date.now() < waitDeadline) {
            const found = this.context.pages().find(p => !p.isClosed() && !knownPages.has(p) && !this.pages.has(p));
            if (found) { claimedPage = found; break; }
            await sleep(20);
          }
        } finally {
          this.creatingTab = false;
        }
        if (!claimedPage) fail('CLAIM_MISMATCH', 'Extension attached the candidate user tab, but Playwright page initialization timed out.');
        const claimed = this.#register(claimedPage, true);
        if (!claimed) fail('TAB_LIMIT', 'Owned-tab limit was reached.');
        claimed.claimedUserTab = true;
        claimed.keepOpen = true;
        claimed.extensionTabId = candidate.chromeTabId;
        return { ...await this.#tabInfo(claimed), verification: 'passed', delivery: 'sent' };
      }
      if (!candidate || typeof candidate.isClosed !== 'function' || candidate.isClosed()) fail('CLAIM_MISMATCH', 'Candidate user tab is missing or closed. Call list_user_tabs again.');
      if (this.pages.has(candidate)) fail('TAB_ALREADY_CLAIMED', 'This tab is already registered in the current browser session.');
      const expectedUrl = browserUrl(args.expected_url);
      let liveUrl;
      try { liveUrl = browserUrl(candidate.url()); } catch { fail('CLAIM_MISMATCH', 'Candidate user tab is not on a supported HTTP(S) URL.'); }
      const liveTitle = await candidate.title().catch(() => '');
      if (liveUrl !== expectedUrl || liveTitle !== args.expected_title) {
        fail('CLAIM_MISMATCH', 'User tab URL or title changed before claim. Verify with list_user_tabs; fail-closed without claiming.', {
          live_url: bounded(liveUrl, 4000),
          live_title: bounded(liveTitle, 300)
        });
      }
      await dispatched(DEFAULT_BANNER_CAPTION);
      const claimed = this.#register(candidate, true);
      if (!claimed) fail('TAB_LIMIT', 'Owned-tab limit was reached.');
      claimed.claimedUserTab = true;
      claimed.keepOpen = true;
      return { ...await this.#tabInfo(claimed), verification: 'passed', delivery: 'sent' };
    }
    if (operation === 'mark_deliverable') {
      entry.keepOpen = args.keep_open ?? true;
      return { ...await this.#tabInfo(entry), deliverable: entry.keepOpen, verification: 'passed' };
    }
    if (operation === 'new') {
      if ([...this.tabs.values()].filter(tab => !tab.page.isClosed()).length >= 16) fail('TAB_LIMIT', 'Close an owned tab before opening another.');
      const url = browserUrl(args.url ?? 'about:blank');
      await dispatched(DEFAULT_BANNER_CAPTION);
      let page = null;
      this.creatingTab = true;
      try {
        if (this.starterPage && !this.starterPage.isClosed()) { page = this.starterPage; this.starterPage = null; }
        else page = await this.context.newPage();
      } finally { this.creatingTab = false; }
      await onNewPage?.(page); entry = this.#register(page, true);
      if (!entry) fail('TAB_LIMIT', 'This new tab was closed because the owned-tab limit was reached.');
      if (args.keep_open === true) entry.keepOpen = true;
      try { await page.goto(url, { waitUntil: 'domcontentloaded', timeout }); } catch { entry.uncertain = { code: 'NAVIGATION_FAILED' }; return { ...await this.#tabInfo(entry), verification: 'failed', delivery: 'sent', reason: 'Navigation was not confirmed. Inspect this exact tab; it was not recreated.' }; }
      if (!this.headless && this.bridge.child && !this.bridge.closed) {
        const m = await page.evaluate(() => ({ wx: window.screenX, wy: window.screenY, ww: window.outerWidth, wh: window.outerHeight, title: document.title })).catch(() => null);
        if (m) void this.bridge.request('presentation', { operation: 'promote_window', ...(m.title ? { title: String(m.title).slice(0, 280) } : {}), window_x: Math.round(m.wx ?? 0), window_y: Math.round(m.wy ?? 0), window_width: Math.round(m.ww ?? 0), window_height: Math.round(m.wh ?? 0) }).catch(() => {});
      }
      return { ...await this.#tabInfo(entry), verification: 'passed', delivery: 'sent' };
    }
    if (operation === 'info') return this.#tabInfo(entry);
    if (operation === 'adopt') { browserUrl(entry.page.url()); entry.managed = true; return this.#tabInfo(entry); }
    if (operation === 'close') { await dispatched(DEFAULT_BANNER_CAPTION); await entry.page.close({ runBeforeUnload: false }); return { tab_id: entry.id, closed: true, verification: 'passed' }; }
    if (operation === 'reconcile') {
      if (!entry.uncertain || !entry.freshRead) fail('FRESH_READ_REQUIRED', 'Inspect this tab after its uncertain action before reconciling.');
      entry.uncertain = null; return { tab_id: entry.id, reconciled: true, note: args.recovery_note };
    }
    this.#ready(entry);
    if (operation === 'activate') {
      await dispatched(DEFAULT_BANNER_CAPTION);
      if (this.presentedTabId && this.presentedTabId !== entry.id && this.bridge.child && !this.bridge.closed) {
        void this.bridge.request('presentation', { operation: 'tab_visibility', tab_id: this.presentedTabId, visible: false }).catch(() => {});
      }
      await entry.page.bringToFront();
      entry.tabVisible = true;
      return { ...await this.#tabInfo(entry), activation_requested: true };
    }
    if (operation === 'navigate') { const url = browserUrl(args.url); await dispatched(DEFAULT_BANNER_CAPTION); await entry.page.goto(url, { waitUntil: 'domcontentloaded', timeout }); }
    if (operation === 'back') { await dispatched(DEFAULT_BANNER_CAPTION); await entry.page.goBack({ waitUntil: 'domcontentloaded', timeout }); }
    if (operation === 'forward') { await dispatched(DEFAULT_BANNER_CAPTION); await entry.page.goForward({ waitUntil: 'domcontentloaded', timeout }); }
    if (operation === 'reload') { await dispatched(DEFAULT_BANNER_CAPTION); await entry.page.reload({ waitUntil: 'domcontentloaded', timeout }); }
    return { ...await this.#tabInfo(entry), verification: 'passed', delivery: 'sent' };
  }
  #frame(entry, id) {
    if (!id) return entry.page.mainFrame();
    const frame = entry.frames.get(id); if (!frame || frame.isDetached()) fail('FRAME_NOT_OWNED', 'frame_id does not belong to this tab or has detached.'); return frame;
  }
  #frameList(entry) { for (const [id, frame] of entry.frames) if (frame.isDetached()) entry.frames.delete(id); return entry.page.frames().slice(0, 80).map(frame => { let id = entry.frameIds.get(frame); if (!id) { id = 'frame-' + randomUUID(); entry.frameIds.set(frame, id); entry.frames.set(id, frame); } return { frame_id: id, name: bounded(frame.name(), 100), url: bounded(frame.url(), 2000), main: frame === entry.page.mainFrame() }; }); }
  #pruneRefs(entry) {
    const now = Date.now();
    for (const [ref, saved] of entry.refs) if (saved.expires < now) { entry.refs.delete(ref); void saved.handle.dispose().catch(() => {}); }
    while (entry.refs.size >= 400) {
      const oldestKey = entry.refs.keys().next().value;
      if (!oldestKey) break;
      const oldest = entry.refs.get(oldestKey);
      entry.refs.delete(oldestKey);
      void oldest?.handle?.dispose().catch(() => {});
    }
  }
  async #collectNotFoundCandidates(entry, frame, spec) {
    try {
      const hint = String(spec?.name ?? spec?.text ?? spec?.test_id ?? '').trim();
      const selector = INTERACTIVE_SELECTOR;
      const batch = await frame.evaluateHandle(({ selector, wantRole, hint }) => {
        const fold = s => String(s ?? '').normalize('NFD').replace(/[\u0300-\u036f]/g, '').replace(/[\u0110\u0111]/g, 'd').replace(/\s+/g, ' ').trim().toLowerCase();
        const foldedHint = fold(hint);
        const tokens = foldedHint ? foldedHint.split(' ').filter(t => t.length >= 2) : [];
        const candidates = [];
        let scanned = 0;
        const visitMatch = el => {
          if (scanned >= 260) return;
          scanned++;
          const box = el.getBoundingClientRect();
          if (box.width <= 0 || box.height <= 0) return;
          const tag = el.tagName.toLowerCase(), type = (el.getAttribute('type') ?? '').toLowerCase();
          if (tag === 'input' && type === 'password') return;
          if (el.isContentEditable && el.parentElement?.isContentEditable && !el.getAttribute('role') && !['a', 'button'].includes(tag)) return;
          const style = getComputedStyle(el);
          if (style.visibility === 'hidden' || style.display === 'none' || Number(style.opacity) === 0) return;
          const isEditable = !!el.isContentEditable && !['input', 'textarea', 'select', 'button', 'a', 'summary'].includes(tag);
          const role = el.getAttribute('role') || (isEditable ? 'textbox' : ({ button: 'button', a: 'link', textarea: 'textbox', select: 'combobox', summary: 'button', output: 'status', input: type === 'checkbox' ? 'checkbox' : type === 'radio' ? 'radio' : ['button', 'submit', 'reset'].includes(type) ? 'button' : 'textbox' }[tag] ?? tag));
          const rootNode = el.getRootNode?.();
          const labelled = (el.getAttribute('aria-labelledby') ?? '').split(/\s+/).filter(Boolean).map(id => (rootNode?.getElementById?.(id) ?? el.ownerDocument.getElementById(id))?.textContent ?? '').join(' ').trim();
          const textLabel = !isEditable && ['button', 'link', 'tab', 'menuitem', 'option', 'switch'].includes(role) ? (el.innerText ?? '').replace(/\s+/g, ' ').trim() : '';
          const name = (el.getAttribute('aria-label') || labelled || [...(el.labels ?? [])].map(l => l.innerText).join(' ').trim() || textLabel || el.getAttribute('placeholder') || el.getAttribute('aria-placeholder') || el.getAttribute('data-placeholder') || el.getAttribute('title') || '').slice(0, 200);
          const foldedName = fold(name);
          let score = 0;
          if (wantRole && role === wantRole) score += 40;
          if (foldedHint && foldedName) {
            if (foldedName === foldedHint) score += 100;
            else if (foldedName.includes(foldedHint) || foldedHint.includes(foldedName)) score += 65;
            else {
              for (const tk of tokens) if (foldedName.includes(tk)) score += 20;
            }
          }
          if (score > 0 || (!wantRole && !foldedHint && candidates.length < 6)) {
            candidates.push({ el, score });
          }
        };
        const walk = node => {
          if (scanned >= 260) return;
          if (node.shadowRoot) walk(node.shadowRoot);
          for (const el of node.querySelectorAll(selector)) {
            if (scanned >= 260) return;
            visitMatch(el);
          }
          const doc = node.ownerDocument ?? document;
          const tw = doc.createTreeWalker(node, 1);
          let cur = tw.nextNode(), hostBudget = 0;
          while (cur && scanned < 260 && hostBudget < 500) {
            if (cur.shadowRoot) { hostBudget++; walk(cur.shadowRoot); }
            cur = tw.nextNode();
          }
        };
        walk(document.body || document.documentElement);
        candidates.sort((a, b) => b.score - a.score);
        return candidates.slice(0, 6).map(c => c.el);
      }, { selector, wantRole: spec?.role ?? null, hint });
      const props = await batch.getProperties();
      await batch.dispose();
      this.#pruneRefs(entry);
      const out = [];
      for (const [, prop] of props) {
        const handle = prop.asElement();
        if (!handle) { await prop.dispose().catch(() => {}); continue; }
        const info = await handle.evaluate(elementInfo).catch(() => null);
        if (!info || info.password) { await handle.dispose().catch(() => {}); continue; }
        out.push({ ref: this.#ref(entry, handle, info), role: info.role, name: info.name, bounds: info.bounds });
      }
      return out;
    } catch { return []; }
  }
  async #resolve(entry, args, { root = false, includeCandidates = true } = {}) {
    if (args.ref) {
      const saved = entry.refs.get(args.ref);
      if (!saved || saved.expires < Date.now() || saved.revision !== entry.revision) fail('STALE_BROWSER_REF', 'Reference is expired or belongs to another tab/navigation. Read the chosen tab again.');
      const current = await saved.handle.evaluate(elementInfo).catch(() => null);
      if (!current || identity(current) !== saved.identity) fail('STALE_BROWSER_REF', 'Element identity changed; no replacement target was selected.');
      return { handle: saved.handle, info: current, owned: false };
    }
    const spec = args.locator; const frame = this.#frame(entry, spec?.frame_id);
    const exact = spec?.exact ?? true;
    let locator;
    if (!spec) { if (!root) fail('INVALID_ARGUMENT', 'An element target is required.'); locator = frame.locator('body'); }
    else if (spec.role) locator = frame.getByRole(spec.role, { ...(spec.name !== undefined ? { name: spec.name } : {}), exact });
    else if (spec.test_id) locator = frame.getByTestId(spec.test_id);
    else if (spec.text) locator = frame.getByText(spec.text, { exact });
    else locator = frame.locator(spec.selector);

    let count = await locator.count();
    if (count === 0 && spec) {
      if (!exact && (spec.name || spec.text)) {
        const rx = buildDiacriticRegex(spec.name ?? spec.text);
        if (rx) {
          const fallbackLoc = spec.role ? frame.getByRole(spec.role, { name: rx }) : frame.getByText(rx);
          const fbCount = await fallbackLoc.count();
          if (fbCount > 0) { locator = fallbackLoc; count = fbCount; }
        }
      } else if (exact && (spec.name || spec.text)) {
        const raw = spec.name ?? spec.text;
        const alt = raw === raw.normalize('NFC') ? raw.normalize('NFD') : raw.normalize('NFC');
        if (alt !== raw) {
          const altLoc = spec.role ? frame.getByRole(spec.role, { name: alt, exact: true }) : frame.getByText(alt, { exact: true });
          const altCount = await altLoc.count();
          if (altCount > 0) { locator = altLoc; count = altCount; }
        }
      }
    }

    if (count !== 1) {
      if (count > 1) {
        let candidates;
        if (includeCandidates) {
          this.#pruneRefs(entry);
          const allHandles = await locator.elementHandles().catch(() => []);
          const take = allHandles.slice(0, 8);
          await Promise.all(allHandles.slice(8).map(h => h.dispose().catch(() => {})));
          candidates = [];
          for (const h of take) {
            const info = await h.evaluate(elementInfo).catch(() => null);
            if (!info || info.password) { await h.dispose().catch(() => {}); continue; }
            candidates.push({ ref: this.#ref(entry, h, info), role: info.role, name: info.name, bounds: info.bounds });
          }
        }
        fail('AMBIGUOUS_TARGET', 'Several elements match; choose a specific candidate ref or narrow the locator. No first/nth target was silently chosen.', {
          delivery: 'not_sent', replayed_actions: 0, match_count: count, ...(candidates?.length ? { candidates } : {})
        });
      }
      const candidates = includeCandidates && spec ? await this.#collectNotFoundCandidates(entry, frame, spec) : [];
      fail('TARGET_NOT_FOUND', 'No element matches this locator in the selected tab/frame.', {
        delivery: 'not_sent', replayed_actions: 0, match_count: 0, ...(candidates.length ? { candidates } : {})
      });
    }
    const handles = await locator.elementHandles();
    if (handles.length !== 1) { await Promise.all(handles.map(handle => handle.dispose().catch(() => {}))); fail(handles.length ? 'AMBIGUOUS_TARGET' : 'STALE_BROWSER_REF', 'The unique target changed before it could be pinned.'); }
    const handle = handles[0];
    const info = await handle.evaluate(elementInfo);
    if (!info) { await handle.dispose(); fail('STALE_BROWSER_REF', 'Target detached.'); }
    return { handle, info, owned: true };
  }
  #ref(entry, handle, info) { const ref = 'b' + (++this.refSeq); entry.refs.set(ref, { handle, identity: identity(info), expires: Date.now() + 60000, revision: entry.revision }); return ref; }
  static #resolveChromeActiveWsUrl() {
    if (!process.env.LOCALAPPDATA) return null;
    const candidates = [
      join(process.env.LOCALAPPDATA, 'Google', 'Chrome', 'User Data', 'DevToolsActivePort'),
      join(process.env.LOCALAPPDATA, 'Google', 'Chrome Beta', 'User Data', 'DevToolsActivePort'),
      join(process.env.LOCALAPPDATA, 'Google', 'Chrome SxS', 'User Data', 'DevToolsActivePort')
    ];
    for (const file of candidates) {
      try {
        if (!existsSync(file)) continue;
        const [rawPort, rawPath] = readFileSync(file, 'utf8').trim().split(/\r?\n/);
        const port = Number((rawPort ?? '').trim());
        const wsPath = (rawPath ?? '').trim();
        if (Number.isInteger(port) && port > 0 && port < 65536 && /^\/devtools\/browser\/[0-9a-f-]+$/i.test(wsPath)) {
          return `ws://127.0.0.1:${port}${wsPath}`;
        }
      } catch {}
    }
    return null;
  }
  static #findChromeExecutable() {
    const candidates = [
      process.env.PROGRAMFILES ? join(process.env.PROGRAMFILES, 'Google', 'Chrome', 'Application', 'chrome.exe') : null,
      process.env['PROGRAMFILES(X86)'] ? join(process.env['PROGRAMFILES(X86)'], 'Google', 'Chrome', 'Application', 'chrome.exe') : null,
      process.env.LOCALAPPDATA ? join(process.env.LOCALAPPDATA, 'Google', 'Chrome', 'Application', 'chrome.exe') : null
    ].filter(Boolean);
    return candidates.find(p => existsSync(p)) ?? null;
  }
  static #readChromeLocalProfiles() {
    if (!process.env.LOCALAPPDATA) return { profiles: [], showPickerOnStartup: null };
    const userDataDir = join(process.env.LOCALAPPDATA, 'Google', 'Chrome', 'User Data');
    const localStatePath = join(userDataDir, 'Local State');
    try {
      if (!existsSync(localStatePath)) return { profiles: [], showPickerOnStartup: null };
      const parsed = JSON.parse(readFileSync(localStatePath, 'utf8'));
      const profSection = parsed?.profile ?? {};
      const cache = profSection.info_cache ?? {};
      const lastUsed = typeof profSection.last_used === 'string' ? profSection.last_used : '';
      const activeSet = new Set(Array.isArray(profSection.last_active_profiles) ? profSection.last_active_profiles : []);
      const showPickerOnStartup = typeof profSection.show_picker_on_startup === 'boolean' ? profSection.show_picker_on_startup : null;
      const list = [];
      for (const [dir, raw] of Object.entries(cache)) {
        if (!/^(Default|Profile \d+)$/.test(dir) || !raw || typeof raw !== 'object') continue;
        const name = String(raw.name ?? '').trim();
        const gaia_name = String(raw.gaia_name ?? '').trim();
        const email = String(raw.user_name ?? '').trim();
        const display = gaia_name || name || dir;
        const label = email ? `${display} (${email})` : `${display} [${dir}]`;
        list.push({
          dir,
          name,
          gaia_name,
          email,
          label,
          is_last_used: dir === lastUsed,
          was_active: activeSet.has(dir),
          extension_installed: isExtensionInstalledInChromeProfile(join(userDataDir, dir))
        });
      }
      list.sort((a, b) => {
        if (a.is_last_used !== b.is_last_used) return a.is_last_used ? -1 : 1;
        if (a.was_active !== b.was_active) return a.was_active ? -1 : 1;
        if (Boolean(a.email) !== Boolean(b.email)) return a.email ? -1 : 1;
        return a.dir.localeCompare(b.dir, undefined, { numeric: true });
      });
      return { profiles: list, showPickerOnStartup };
    } catch {
      return { profiles: [], showPickerOnStartup: null };
    }
  }
  static #resolveChromeProfileChoice(profiles, query) {
    const raw = String(query ?? '').trim();
    if (!raw) return null;
    const lower = raw.toLowerCase();
    const folded = BrowserController.#foldOcr(raw);
    const byDir = profiles.find(p => p.dir.toLowerCase() === lower);
    if (byDir) return byDir;
    const byEmail = profiles.find(p => p.email && p.email.toLowerCase() === lower);
    if (byEmail) return byEmail;
    const byExactLabel = profiles.filter(p => p.label.toLowerCase() === lower || BrowserController.#foldOcr(p.label) === folded);
    if (byExactLabel.length === 1) return byExactLabel[0];
    const fuzzy = profiles.filter(p =>
      (p.email && p.email.toLowerCase().includes(lower)) ||
      BrowserController.#foldOcr(p.label).includes(folded) ||
      (p.gaia_name && BrowserController.#foldOcr(p.gaia_name).includes(folded)) ||
      (p.name && BrowserController.#foldOcr(p.name).includes(folded))
    );
    if (fuzzy.length === 1) return fuzzy[0];
    if (fuzzy.length > 1) {
      fail('CHROME_PROFILE_AMBIGUOUS', `Multiple Chrome accounts (${fuzzy.length}) match '${bounded(raw, 80)}'. Ask the user which specific account/email to open and pass its dir (e.g. '${fuzzy[0].dir}') or email.`, {
        candidates: fuzzy
      });
    }
    fail('CHROME_PROFILE_NOT_FOUND', `No local Chrome account matched '${bounded(raw, 80)}'.`, {
      available_profiles: profiles
    });
  }
  static #probeLoopbackPort(port, timeoutMs = 250) {
    return new Promise(resolve => {
      let settled = false;
      const done = ok => { if (!settled) { settled = true; sock.destroy(); resolve(ok); } };
      const sock = createConnection({ host: '127.0.0.1', port });
      sock.setTimeout(timeoutMs);
      sock.once('connect', () => done(true));
      sock.once('error', () => done(false));
      sock.once('timeout', () => done(false));
    });
  }
  static async #waitForChromeCdpReady(maxWaitMs = 6000) {
    const deadline = Date.now() + maxWaitMs;
    while (Date.now() < deadline) {
      const wsUrl = BrowserController.#resolveChromeActiveWsUrl();
      if (wsUrl) {
        const m = /^ws:\/\/127\.0\.0\.1:(\d+)\//.exec(wsUrl);
        if (m && await BrowserController.#probeLoopbackPort(Number(m[1]), 220)) return wsUrl;
      }
      await sleep(160);
    }
    return null;
  }
  static #classifyChromeWindows(windowsReply) {
    const all = (windowsReply?.data?.windows ?? []).filter(w => String(w.app ?? '').toLowerCase() === 'chrome');
    const tabWins = [];
    const pickerWins = [];
    for (const w of all) {
      const title = String(w.title ?? '').trim();
      if (/-\s*Google Chrome$/i.test(title)) tabWins.push(w);
      else if (/^(Google Chrome|Ai đang dùng Chrome|Who's using Chrome)/i.test(title)) pickerWins.push(w);
    }
    return { all, tabWins, pickerWins };
  }
  async #tryConnectExtensionBridge(selectedChromeAccount, hasExtTestHub = false) {
    try {
      const client = hasExtTestHub
        ? await ExtensionHubClient.connect({
            httpUrl: process.env.AGY_EXTENSION_HUB_TEST_URL,
            clientToken: process.env.AGY_EXTENSION_HUB_TEST_TOKEN,
            extWsUrl: process.env.AGY_EXTENSION_HUB_TEST_WS_URL ?? '',
            extToken: process.env.AGY_EXTENSION_HUB_TEST_EXT_TOKEN ?? ''
          })
        : await ExtensionHubClient.connect();
      const email = String(selectedChromeAccount?.email ?? '').trim().toLowerCase();
      const testPeerId = hasExtTestHub ? String(process.env.AGY_EXTENSION_HUB_TEST_PEER_ID ?? '').trim() : '';
      let sess = await client.createCdpSession({ email, peerId: testPeerId, waitMs: hasExtTestHub ? 4000 : 0 });
      if (!sess?.ok && !hasExtTestHub) {
        const installedDirs = findChromeProfilesWithExtension();
        const targetDir = selectedChromeAccount?.dir
          ? (installedDirs.includes(selectedChromeAccount.dir) ? selectedChromeAccount.dir : null)
          : (installedDirs[0] ?? null);
        if (targetDir) {
          const chromeExe = BrowserController.#findChromeExecutable();
          if (chromeExe) {
            const wakeUrl = `${AGY_EXTENSION_ORIGIN}/wakeup.html`;
            const wake = spawn(chromeExe, [`--profile-directory=${targetDir}`, '--open-in-background', wakeUrl], {
              detached: true,
              windowsHide: true,
              stdio: 'ignore'
            });
            wake.on('error', () => {});
            wake.unref();
          }
          sess = await client.createCdpSession({ email, waitMs: 4500 });
        }
      }
      if (sess?.ok && sess.cdpWsUrl && sess.sessionToken) {
        return { client, sessionToken: sess.sessionToken, cdpWsUrl: sess.cdpWsUrl };
      }
    } catch {}
    return null;
  }
  async #ensureRunningChrome(args) {
    if (!Number.isInteger(this.bridge.child?.pid) || process.env.AGY_DESKTOP_TEST_SCOPE) return null;
    const { profiles, showPickerOnStartup } = BrowserController.#readChromeLocalProfiles();
    const winRes = await this.bridge.request('windows', { query: 'chrome', limit: 24 }).catch(() => null);
    let { tabWins, pickerWins } = BrowserController.#classifyChromeWindows(winRes);

    // 1. If caller did NOT specify chrome_profile yet:
    if (!args.chrome_profile) {
      if (tabWins.length > 0) return null; // Chrome already has an active profile browser window open!
      const chromeExe = BrowserController.#findChromeExecutable();
      if (!chromeExe) return null;

      if (profiles.length > 1) {
        if (pickerWins.length === 0 && showPickerOnStartup !== false) {
          await this.bridge.request('system', { operation: 'launch', app: chromeExe, activate: true }).catch(() => {});
          await this.bridge.request('system', { operation: 'control_end' }).catch(() => {});
          await sleep(950);
          const afterWin = await this.bridge.request('windows', { query: 'chrome', limit: 24 }).catch(() => null);
          ({ tabWins, pickerWins } = BrowserController.#classifyChromeWindows(afterWin));
          if (tabWins.length > 0 && pickerWins.length === 0) {
            await BrowserController.#waitForChromeCdpReady(5000);
            return null;
          }
        }
        await this.bridge.request('system', { operation: 'control_end' }).catch(() => {});
        fail('CHROME_PROFILE_SELECTION_REQUIRED', 'Multiple Chrome accounts are available on this PC. Ask the user which Chrome account to open (showing name + email), then call browser_session start with chrome_profile set to the chosen dir (e.g. "Profile 1") or email.', {
          chrome_launched: pickerWins.length > 0,
          picker_open: pickerWins.length > 0,
          picker_window_id: pickerWins[0]?.id ?? null,
          profiles
        });
      }

      // Single profile: launch Chrome directly and wait for CDP port
      await this.bridge.request('system', { operation: 'launch', app: chromeExe, activate: true }).catch(() => {});
      await this.bridge.request('system', { operation: 'control_end' }).catch(() => {});
      await BrowserController.#waitForChromeCdpReady(6000);
      return profiles[0] ?? null;
    }

    // 2. Caller specified chrome_profile (user answered which account to open!):
    const chosen = profiles.length > 0
      ? BrowserController.#resolveChromeProfileChoice(profiles, args.chrome_profile)
      : { dir: String(args.chrome_profile).trim(), name: String(args.chrome_profile).trim(), gaia_name: '', email: '', label: String(args.chrome_profile).trim() };
    const chromeExe = BrowserController.#findChromeExecutable();
    if (!chromeExe) return chosen;

    let clickedPickerCard = false;
    if (pickerWins.length > 0) {
      const pickerWin = pickerWins[0];
      const foldedEmail = BrowserController.#foldOcr(chosen.email);
      const foldedGaia = BrowserController.#foldOcr(chosen.gaia_name);
      const foldedName = BrowserController.#foldOcr(chosen.name);
      const duplicateDisplayCount = profiles.filter(p =>
        (foldedGaia && BrowserController.#foldOcr(p.gaia_name) === foldedGaia) ||
        (foldedName && BrowserController.#foldOcr(p.name) === foldedName)
      ).length;

      const obs = await this.bridge.request('observe', { window_id: pickerWin.id, depth: 8, limit: 120 }).catch(() => null);
      const items = (obs?.data?.items ?? []).filter(it =>
        it.enabled !== false && it.offscreen !== true && ['button', 'listitem', 'group', 'custom', 'hyperlink'].includes(it.role)
      );
      const emailMatches = foldedEmail
        ? items.filter(it => BrowserController.#foldOcr(it.name).includes(foldedEmail))
        : [];
      const nameMatches = duplicateDisplayCount <= 1
        ? items.filter(it => {
            const fn = BrowserController.#foldOcr(it.name);
            return fn && ((foldedGaia && fn.includes(foldedGaia)) || (foldedName && fn.includes(foldedName)));
          })
        : [];
      const targetCard = emailMatches.length === 1 ? emailMatches[0] : (nameMatches.length === 1 ? nameMatches[0] : null);
      if (targetCard) {
        const actRes = await this.bridge.request('act', { action: 'click', ref: targetCard.ref }).catch(() => null);
        clickedPickerCard = actRes?.ok === true;
      }
    }

    if (!clickedPickerCard) {
      await this.bridge.request('system', {
        operation: 'launch',
        app: chromeExe,
        args: [`--profile-directory=${chosen.dir}`],
        activate: true
      }).catch(() => {});
      if (pickerWins.length > 0) {
        await sleep(350);
        await this.bridge.request('system', { operation: 'close_window', window_id: pickerWins[0].id }).catch(() => {});
      }
    }
    await this.bridge.request('system', { operation: 'control_end' }).catch(() => {});
    await BrowserController.#waitForChromeCdpReady(6500);
    return chosen;
  }
  static #foldOcr(s) {
    return String(s ?? '').normalize('NFD').replace(/[\u0300-\u036f]/g, '').replace(/[\u0110\u0111]/g, 'd').replace(/\s+/g, ' ').trim().toLowerCase();
  }
  static #matchOcrPhrases(phrases, query, exact = true) {
    const cleanQ = String(query ?? '').replace(/\s+/g, ' ').trim();
    if (!cleanQ) return [];
    const lowerQ = cleanQ.toLowerCase();
    const foldedQ = BrowserController.#foldOcr(cleanQ);
    const direct = phrases.filter(p => {
      const cleanP = String(p.text ?? '').replace(/\s+/g, ' ').trim();
      return exact ? cleanP.toLowerCase() === lowerQ : (cleanP.toLowerCase().includes(lowerQ) || BrowserController.#foldOcr(cleanP).includes(foldedQ));
    });
    if (direct.length > 0 || !exact || !foldedQ) return direct.map((p, i) => ({ ...p, matchIndex: i }));
    return phrases.filter(p => BrowserController.#foldOcr(p.text) === foldedQ).map((p, i) => ({ ...p, matchIndex: i }));
  }
  async #runTabOcr(entry, { language, timeout = 4000 } = {}) {
    const state = await this.#stamp(entry), revision = entry.revision;
    const bytes = await entry.page.screenshot({ type: 'png', fullPage: false, caret: 'initial', scale: 'css', timeout });
    if (entry.revision !== revision || JSON.stringify(state) !== JSON.stringify(await this.#stamp(entry))) {
      fail('CAPTURE_CHANGED', 'The page changed during OCR capture. Read again.');
    }
    const ocrReply = await this.bridge.request('ocr', {
      png_base64: bytes.toString('base64'),
      ...(language ? { language } : {}),
      timeout_ms: Math.min(8000, Math.max(500, timeout))
    });
    if (!ocrReply.ok) fail(ocrReply.error?.code ?? 'OCR_FAILED', ocrReply.error?.message ?? 'Local Windows OCR failed on tab.', ocrReply.error?.details);
    return { state, revision, scan: ocrReply.data };
  }
  async #read(entry, args) {
    this.#pruneRefs(entry);
    const limit = args.limit ?? 50, max = args.max_chars ?? 16000, includeText = args.include_text ?? true;
    if (args.operation === 'ocr') {
      const { state, revision, scan } = await this.#runTabOcr(entry, { language: args.language, timeout: args.timeout_ms ?? 5000 });
      const phrases = scan.phrases ?? [];
      const maxMarks = args.max_marks ?? args.limit ?? 100;
      const marksList = phrases.slice(0, maxMarks).map((p, i) => ({
        mark: i + 1,
        text: p.text,
        x: p.x,
        y: p.y,
        bounds: p.bounds
      }));
      const fittedW = Math.min(1600, state.width), scale = fittedW / Math.max(1, state.width);
      const fittedH = Math.max(1, Math.round(state.height * scale));
      const capture_id = 'bcap-' + randomUUID();
      entry.captures.clear();
      entry.captures.set(capture_id, {
        state,
        revision,
        width: fittedW,
        height: fittedH,
        scaleX: state.width / fittedW,
        scaleY: state.height / fittedH,
        expires: Date.now() + 10000,
        marks: new Map(marksList.map(m => [m.mark, { x: m.x, y: m.y, role: 'ocr_text', name: m.text, bounds: m.bounds }])),
        ocrPhrases: phrases
      });
      entry.freshRead = true;
      return {
        ...await this.#tabInfo(entry),
        source: 'windows_ocr',
        capture_id,
        expires_in_ms: 10000,
        language: scan.language,
        available_languages: scan.available_languages,
        text: includeText ? bounded(scan.text ?? '', max) : '',
        text_complete: includeText ? (scan.text ?? '').length <= max && phrases.length <= maxMarks : false,
        line_count: scan.line_count,
        word_count: scan.word_count,
        marks: marksList.map(m => ({ mark: m.mark, text: m.text, bounds: m.bounds })),
        image_count: 0,
        ocr_ms: scan.elapsed_ms,
        elapsed_ms: scan.elapsed_ms,
        scope: 'local Windows.Media.Ocr on owned tab viewport in RAM (zero image tokens)'
      };
    }
    const root = await this.#resolve(entry, args, { root: true });
    try {
      if (root.info.password) fail('PASSWORD_FIELD', 'Password content is excluded.');
      const textData = await root.handle.evaluate((element, { max, includeText }) => {
        const scroll = element.tagName === 'BODY' ? element.ownerDocument.scrollingElement : element;
        const scrollBox = { x: scroll.scrollLeft, y: scroll.scrollTop, width: scroll.clientWidth, height: scroll.clientHeight, content_width: scroll.scrollWidth, content_height: scroll.scrollHeight };
        if (!includeText) return { text: '', length: 0, scroll: scrollBox };
        const text = element.innerText ?? element.textContent ?? '';
        return { text: text.slice(0, max + 1), length: text.length, scroll: scrollBox };
      }, { max, includeText });
      const result = { ...await this.#tabInfo(entry), source: 'dom', text: includeText ? bounded(textData.text, max) : '', text_complete: includeText ? textData.length <= max : false, ...(includeText ? {} : { text_omitted: true }), scroll: textData.scroll, frames: this.#frameList(entry), frames_complete: entry.page.frames().length <= 80, scope: 'selected DOM root/frame; bounds are relative to that frame viewport; other frames are listed, not flattened', image_count: 0 };
      if (args.operation === 'snapshot') {
        const selector = INTERACTIVE_SELECTOR;
        const batch = await root.handle.evaluateHandle((rootEl, { selector, limit }) => {
          const items = []; let scanned = 0, overflow = false;
          const doc = rootEl.ownerDocument ?? document;
          const vw = doc.defaultView?.innerWidth ?? innerWidth, vh = doc.defaultView?.innerHeight ?? innerHeight;
          const contentNameRoles = ['button', 'link', 'tab', 'menuitem', 'menuitemcheckbox', 'menuitemradio', 'option', 'treeitem', 'switch'];
          const deepElementFromPoint = (x, y) => {
            if (x < 0 || y < 0 || x >= vw || y >= vh) return null;
            let hit = doc.elementFromPoint(x, y);
            const seen = new Set();
            while (hit && hit.shadowRoot && !seen.has(hit)) {
              seen.add(hit);
              const inner = hit.shadowRoot.elementFromPoint(x, y);
              if (!inner || inner === hit) break;
              hit = inner;
            }
            return hit;
          };
          const nextHostParent = n => n ? (n.parentElement || (n.getRootNode?.() instanceof ShadowRoot ? n.getRootNode().host : null)) : null;
          const hitsTarget = (el, x, y) => {
            const hit = deepElementFromPoint(x, y);
            if (!hit) return false;
            for (let cur = hit; cur; cur = nextHostParent(cur)) if (cur === el) return true;
            for (let cur = el; cur; cur = nextHostParent(cur)) {
              if (cur === hit && (hit.tagName === 'LABEL' || hit.matches?.('a[href],button,[role="button"]'))) return true;
            }
            const lbl = hit.closest?.('label');
            return !!(lbl && (lbl.control === el || lbl.contains(el)));
          };
          const isOccludedInViewport = (el, box) => {
            const x0 = Math.max(0, box.left), y0 = Math.max(0, box.top), x1 = Math.min(vw, box.right), y1 = Math.min(vh, box.bottom);
            if (x1 - x0 < 2 || y1 - y0 < 2) return false;
            const w = x1 - x0, h = y1 - y0;
            const pts = [
              [x0 + w * 0.5, y0 + h * 0.5],
              [x0 + w * 0.25, y0 + h * 0.25],
              [x0 + w * 0.75, y0 + h * 0.25],
              [x0 + w * 0.25, y0 + h * 0.75],
              [x0 + w * 0.75, y0 + h * 0.75]
            ];
            return !pts.some(([px, py]) => hitsTarget(el, px, py));
          };
          const readInfo = el => {
            if (!el.isConnected) return null;
            const box = el.getBoundingClientRect();
            if (box.width <= 0 || box.height <= 0) return null;
            const tag = el.tagName.toLowerCase(), type = (el.getAttribute('type') ?? '').toLowerCase();
            if (el.isContentEditable && el.parentElement?.isContentEditable && !el.getAttribute('role') && !['a', 'button'].includes(tag)) return null;
            const style = getComputedStyle(el);
            if (style.visibility === 'hidden' || style.display === 'none' || Number(style.opacity) === 0) return null;
            const isEditable = !!el.isContentEditable && !['input', 'textarea', 'select', 'button', 'a', 'summary'].includes(tag);
            const role = el.getAttribute('role') || (isEditable ? 'textbox' : ({ button: 'button', a: 'link', textarea: 'textbox', select: 'combobox', summary: 'button', output: 'status', input: type === 'checkbox' ? 'checkbox' : type === 'radio' ? 'radio' : ['button', 'submit', 'reset'].includes(type) ? 'button' : 'textbox' }[tag] ?? tag));
            const rootNode = el.getRootNode?.();
            const labelled = (el.getAttribute('aria-labelledby') ?? '').split(/\s+/).filter(Boolean).map(id => (rootNode?.getElementById?.(id) ?? doc.getElementById(id))?.textContent ?? '').join(' ').trim();
            const textLabel = !isEditable && (['button', 'a', 'summary'].includes(tag) || contentNameRoles.includes(role)) ? (el.innerText ?? '').replace(/\s+/g, ' ').trim() : '';
            const name = el.getAttribute('aria-label') || labelled || [...(el.labels ?? [])].map(label => label.innerText).join(' ').trim() || textLabel || el.getAttribute('placeholder') || el.getAttribute('aria-placeholder') || el.getAttribute('data-placeholder') || el.getAttribute('title') || '';
            const password = tag === 'input' && type === 'password';
            let value;
            if (!password) {
              if (tag === 'input' || tag === 'textarea' || tag === 'select' || tag === 'output') {
                value = String(el.value ?? '').slice(0, 500);
              } else {
                const ed = isEditable ? el : (role === 'textbox' ? el.querySelector('[contenteditable]:not([contenteditable="false"])') : null);
                if (ed) {
                  const rawTC = (ed.textContent ?? '').replace(/[\u200B\uFEFF]/g, '');
                  value = (!rawTC ? '' : (ed.innerText ?? rawTC).replace(/[\u200B\uFEFF]/g, '').replace(/\r\n/g, '\n').replace(/\n$/, '')).slice(0, 500);
                }
              }
            }
            const occluded = isOccludedInViewport(el, box);
            let depth = 0;
            for (let p = el.parentElement; p && p !== rootEl && depth < 8; p = p.parentElement) {
              const pt = p.tagName.toLowerCase(), pr = p.getAttribute('role');
              if (['nav','main','header','footer','aside','section','article','form','dialog','fieldset','ul','ol','table','menu'].includes(pt)
                || ['dialog','navigation','main','region','form','menu','listbox','tablist','toolbar','tree','grid'].includes(pr)) depth++;
            }
            return { tag, type, role, name: name.slice(0, 500), password, value, checked: typeof el.checked === 'boolean' ? el.checked : undefined, disabled: !!el.disabled || el.getAttribute('aria-disabled') === 'true', occluded, depth, visible: true, href: el.closest('a[href]')?.href ?? null, bounds: { x: Math.round(box.x), y: Math.round(box.y), width: Math.round(box.width), height: Math.round(box.height) } };
          };
          const visitInteractive = child => {
            if (overflow) return;
            if (scanned >= 520) { overflow = true; return; }
            scanned++;
            const info = readInfo(child);
            if (info) {
              if (items.length >= limit) { overflow = true; return; }
              items.push({ el: child, info });
            }
          };
          const walk = node => {
            if (overflow) return;
            if (node.shadowRoot) walk(node.shadowRoot);
            const tw = doc.createTreeWalker(node, 1);
            let cur = tw.nextNode();
            while (cur && !overflow) {
              if (cur.matches?.(selector)) visitInteractive(cur);
              if (cur.shadowRoot) walk(cur.shadowRoot);
              cur = tw.nextNode();
            }
          };
          if (rootEl.tagName !== 'BODY' && rootEl.tagName !== 'HTML' && rootEl.matches?.(selector)) visitInteractive(rootEl);
          walk(rootEl);
          return { elements: items.map(item => item.el), meta: { infos: items.map(item => item.info), complete: !overflow } };
        }, { selector, limit });
        const metaHandle = await batch.getProperty('meta');
        const { infos, complete } = await metaHandle.jsonValue();
        await metaHandle.dispose();
        const elementsHandle = await batch.getProperty('elements');
        const props = await elementsHandle.getProperties();
        await elementsHandle.dispose();
        await batch.dispose();
        const items = [];
        const itemDepths = [];
        const snapMap = new Map();
        for (let i = 0; i < infos.length; i++) {
          const prop = props.get(String(i));
          const handle = prop?.asElement() ?? null;
          if (!handle) { await prop?.dispose().catch(() => {}); continue; }
          const info = infos[i];
          const item = { ref: this.#ref(entry, handle, info), role: info.role, name: info.name };
          if (info.value !== undefined) item.value = info.value;
          if (info.checked !== undefined) item.checked = info.checked;
          if (info.disabled) item.disabled = true;
          if (info.occluded) item.occluded = true;
          if (info.password) item.password = true;
          item.bounds = info.bounds;
          items.push(item);
          itemDepths.push({ depth: info.depth ?? 0, frameLabel: null });
          const key = item.role + '|' + item.name + '|' + item.bounds.x + ',' + item.bounds.y;
          if (!snapMap.has(key)) snapMap.set(key, item);
        }
        for (const [k, prop] of props) {
          const idx = Number(k);
          if (!Number.isInteger(idx) || idx < 0 || idx >= infos.length) await prop.dispose().catch(() => {});
        }
        let iframesComplete = true;
        if (args.include_iframes === true && !args.ref && !args.locator && items.length < limit) {
          const childFrames = entry.page.frames().filter(f => f !== entry.page.mainFrame() && !f.isDetached()).slice(0, 10);
          for (const cf of childFrames) {
            if (items.length >= limit) { iframesComplete = false; break; }
            try {
              const fe = await cf.frameElement().catch(() => null);
              const fBox = fe ? await fe.boundingBox().catch(() => null) : null;
              await fe?.dispose?.().catch(() => {});
              if (!fBox || fBox.width < 4 || fBox.height < 4) continue;
              let fid = entry.frameIds.get(cf);
              if (!fid) { fid = 'frame-' + randomUUID(); entry.frameIds.set(cf, fid); entry.frames.set(fid, cf); }
              const rem = limit - items.length;
              const fBatch = await cf.evaluateHandle(({ selector, rem }) => {
                const found = [];
                const doc = document;
                const els = doc.querySelectorAll(selector);
                for (let i = 0; i < els.length && found.length < rem && i < 160; i++) {
                  const el = els[i];
                  const box = el.getBoundingClientRect();
                  if (box.width <= 0 || box.height <= 0) continue;
                  const style = getComputedStyle(el);
                  if (style.visibility === 'hidden' || style.display === 'none' || Number(style.opacity) === 0) continue;
                  found.push(el);
                }
                return found;
              }, { selector, rem }).catch(() => null);
              if (!fBatch) continue;
              const fProps = await fBatch.getProperties();
              await fBatch.dispose();
              const fLabel = cf.name() || bounded(cf.url(), 80) || fid;
              for (const [, fProp] of fProps) {
                const fh = fProp.asElement();
                if (!fh || items.length >= limit) { await fProp.dispose().catch(() => {}); continue; }
                const fInfo = await fh.evaluate(elementInfo).catch(() => null);
                if (!fInfo) { await fh.dispose().catch(() => {}); continue; }
                const adjBounds = {
                  x: Math.round(fBox.x + fInfo.bounds.x),
                  y: Math.round(fBox.y + fInfo.bounds.y),
                  width: fInfo.bounds.width,
                  height: fInfo.bounds.height
                };
                const fItem = { ref: this.#ref(entry, fh, fInfo), role: fInfo.role, name: fInfo.name, frame_id: fid };
                if (fInfo.value !== undefined) fItem.value = fInfo.value;
                if (fInfo.checked !== undefined) fItem.checked = fInfo.checked;
                if (fInfo.disabled) fItem.disabled = true;
                if (fInfo.password) fItem.password = true;
                fItem.bounds = adjBounds;
                items.push(fItem);
                itemDepths.push({ depth: 1, frameLabel: fLabel });
                const key = fItem.role + '|' + fItem.name + '|' + adjBounds.x + ',' + adjBounds.y;
                if (!snapMap.has(key)) snapMap.set(key, fItem);
              }
            } catch { /* Cross-origin or detached child frame skipped safely */ }
          }
        }
        result.items = items; result.controls_complete = complete && iframesComplete;
        if (args.format === 'tree') {
          const lines = [];
          let currentFrame = null;
          for (let i = 0; i < items.length; i++) {
            const it = items[i], meta = itemDepths[i] ?? { depth: 0, frameLabel: null };
            if (meta.frameLabel && meta.frameLabel !== currentFrame) {
              currentFrame = meta.frameLabel;
              lines.push(`[iframe "${currentFrame.replace(/[\r\n]+/g, ' ')}"]`);
            }
            const pad = '  '.repeat(Math.min(8, meta.depth + (meta.frameLabel ? 1 : 0)));
            let line = `${pad}[${it.ref}] ${it.role}`;
            if (it.name) line += ` "${it.name.replace(/[\r\n]+/g, ' ').slice(0, 140)}"`;
            if (it.value !== undefined && it.value !== '') line += ` val="${String(it.value).replace(/[\r\n]+/g, ' ').slice(0, 80)}"`;
            const flags = [];
            if (it.disabled) flags.push('disabled');
            if (['checkbox','radio','menuitemcheckbox','menuitemradio','switch'].includes(it.role)) {
              if (it.checked === true) flags.push('checked');
              else if (it.checked === false) flags.push('unchecked');
            }
            if (it.occluded) flags.push('occluded');
            if (it.password) flags.push('password');
            if (flags.length > 0) line += ` [${flags.join(', ')}]`;
            lines.push(line);
          }
          result.tree = lines.join('\n');
        }
        entry.lastSnapshot = { url: entry.page.url(), items: snapMap };
      }
      entry.freshRead = true; return result;
    } finally { if (root.owned) await root.handle.dispose(); }
  }
  async #observeAfter(entry, args, beforeStamp = null) {
    const mode = args.observe_after;
    if (mode !== 'diff' && mode !== 'snapshot') return {};
    if (args.settle_ms !== 0 && !entry.page.isClosed() && !entry.dialog) {
      const maxMs = args.settle_ms ?? 110;
      const quietMs = Math.min(24, maxMs);
      const initialWaitMs = Math.min(maxMs, args.settle_ms ?? 52);
      let alreadyChanged = false;
      if (beforeStamp) {
        const curStamp = await this.#stamp(entry).catch(() => null);
        alreadyChanged = !curStamp || JSON.stringify(curStamp) !== JSON.stringify(beforeStamp);
      }
      await entry.page.evaluate(({ maxMs, quietMs, initialWaitMs, alreadyChanged }) => new Promise(resolve => {
        const t0 = performance.now();
        let changed = alreadyChanged;
        let lastChange = t0;
        let done = false;
        let timer = null;
        const observers = [];
        const onMutate = () => { changed = true; lastChange = performance.now(); schedule(); };
        const finish = () => {
          if (done) return;
          done = true;
          clearTimeout(timer);
          for (const obs of observers) obs.disconnect();
          window.removeEventListener('scroll', onMutate, true);
          Promise.race([
            new Promise(r => requestAnimationFrame(() => r())),
            new Promise(r => setTimeout(r, 14))
          ]).then(resolve);
        };
        const schedule = () => {
          if (done) return;
          clearTimeout(timer);
          const now = performance.now();
          const remainingBudget = maxMs - (now - t0);
          if (remainingBudget <= 0) { finish(); return; }
          if (changed) {
            const remQuiet = quietMs - (now - lastChange);
            if (remQuiet <= 0) { finish(); return; }
            timer = setTimeout(schedule, Math.min(remainingBudget, remQuiet + 2));
          } else {
            const remInit = initialWaitMs - (now - t0);
            if (remInit <= 0) { finish(); return; }
            timer = setTimeout(schedule, Math.min(remainingBudget, remInit + 2));
          }
        };
        try {
          const rootObs = new MutationObserver(onMutate);
          rootObs.observe(document, { subtree: true, childList: true, attributes: true, characterData: true });
          observers.push(rootObs);
          const bodyEl = document.body || document.documentElement;
          if (bodyEl) {
            const tw = document.createTreeWalker(bodyEl, 1);
            let cur = tw.nextNode(), checked = 0, shadows = 0;
            while (cur && checked < 360 && shadows < 16) {
              checked++;
              if (cur.shadowRoot) {
                shadows++;
                const so = new MutationObserver(onMutate);
                so.observe(cur.shadowRoot, { subtree: true, childList: true, attributes: true, characterData: true });
                observers.push(so);
              }
              cur = tw.nextNode();
            }
          }
          window.addEventListener('scroll', onMutate, { capture: true, passive: true });
        } catch {}
        schedule();
      }), { maxMs, quietMs, initialWaitMs, alreadyChanged }).catch(() => sleep(Math.min(40, maxMs)));
    }
    if (entry.page.isClosed() || entry.dialog) return {};
    try {
      browserUrl(entry.page.url());
      const prev = entry.lastSnapshot;
      const snap = await this.#read(entry, { operation: 'snapshot', limit: 50, include_text: false });
      if (mode === 'diff' && prev && prev.url === snap.url) {
        const added = [], changed = [], seenKeys = new Set();
        for (const item of snap.items) {
          const key = item.role + '|' + item.name + '|' + item.bounds.x + ',' + item.bounds.y;
          seenKeys.add(key);
          const old = prev.items.get(key);
          if (!old) added.push(item);
          else if (old.value !== item.value || old.checked !== item.checked || old.disabled !== item.disabled || Boolean(old.occluded) !== Boolean(item.occluded)) changed.push(item);
        }
        let removedCount = 0;
        for (const oldKey of prev.items.keys()) if (!seenKeys.has(oldKey)) removedCount++;
        return { observation: { mode: 'diff', url: snap.url, title: snap.title, scroll: snap.scroll, added, changed, removed_count: removedCount, unchanged_count: snap.items.length - added.length - changed.length, controls_complete: snap.controls_complete } };
      }
      return { observation: { mode: 'full', url: snap.url, title: snap.title, scroll: snap.scroll, items: snap.items, controls_complete: snap.controls_complete } };
    } catch (err) {
      return { observation_error: err.code ?? 'OBSERVATION_FAILED' };
    }
  }
  async #withModifiers(page, modifiers, fn) {
    const list = modifiers ?? [];
    const held = [];
    try {
      for (const m of list) { await page.keyboard.down(m); held.push(m); }
      return await fn();
    } finally {
      for (const m of held.reverse()) await page.keyboard.up(m).catch(() => {});
    }
  }
  async #resolveEditableHandle(handle) {
    const tag = await handle.evaluate(el => el.tagName.toLowerCase());
    if (tag === 'input' || tag === 'textarea' || tag === 'select') return { edHandle: null, owned: false };
    const isSelfEditable = await handle.evaluate(el => !!el.isContentEditable);
    if (isSelfEditable) return { edHandle: handle, owned: false };
    const inner = await handle.$('[contenteditable]:not([contenteditable="false"])');
    return inner ? { edHandle: inner, owned: true } : { edHandle: null, owned: false };
  }
  async #fillOrClear(entry, target, text, opts) {
    const { edHandle, owned } = await this.#resolveEditableHandle(target.handle);
    if (!edHandle) {
      await target.handle.fill(text, opts);
      return;
    }
    try {
      if (!opts?.force) {
        await edHandle.waitForElementState('visible', opts);
        await edHandle.waitForElementState('editable', opts);
      }
      await edHandle.focus();
      await edHandle.evaluate(() => new Promise(r => setTimeout(r, 0)));
      const readCurrent = () => edHandle.evaluate(el => (el.textContent ?? '').replace(/[\u200B\uFEFF]/g, ''));
      if ((await readCurrent()).length > 0) {
        await entry.page.keyboard.press('Control+A');
        await entry.page.keyboard.press('Backspace');
        if ((await readCurrent()).length > 0) {
          await edHandle.evaluate(el => {
            el.focus();
            const sel = el.ownerDocument.getSelection?.();
            if (sel) {
              const range = el.ownerDocument.createRange();
              range.selectNodeContents(el);
              sel.removeAllRanges();
              sel.addRange(range);
            }
            el.ownerDocument.execCommand?.('delete', false);
          });
        }
      }
      if (text.length > 0) {
        const lines = text.split(/\r?\n/);
        for (let i = 0; i < lines.length; i++) {
          if (i > 0) await entry.page.keyboard.press('Shift+Enter');
          if (lines[i].length > 0) await entry.page.keyboard.insertText(lines[i]);
        }
        if ((await readCurrent()).length === 0) {
          await edHandle.evaluate((el, val) => {
            el.focus();
            el.ownerDocument.execCommand?.('insertText', false, val);
          }, text);
        }
      }
    } finally {
      if (owned) await edHandle.dispose().catch(() => {});
    }
  }
  async #typeInto(entry, target, text, opts) {
    const { edHandle, owned } = await this.#resolveEditableHandle(target.handle);
    if (!edHandle) {
      await target.handle.type(text, opts);
      return;
    }
    try {
      if (!opts?.force) {
        await edHandle.waitForElementState('visible', opts);
        await edHandle.waitForElementState('editable', opts);
      }
      await edHandle.evaluate(el => {
        el.focus();
        const sel = el.ownerDocument.getSelection?.();
        if (sel && (!sel.anchorNode || !el.contains(sel.anchorNode))) {
          const range = el.ownerDocument.createRange();
          range.selectNodeContents(el);
          range.collapse(false);
          sel.removeAllRanges();
          sel.addRange(range);
        }
      });
      await edHandle.evaluate(() => new Promise(r => setTimeout(r, 0)));
      const lines = text.split(/\r?\n/);
      for (let i = 0; i < lines.length; i++) {
        if (i > 0) await entry.page.keyboard.press('Shift+Enter');
        if (lines[i].length > 0) await entry.page.keyboard.type(lines[i]);
      }
    } finally {
      if (owned) await edHandle.dispose().catch(() => {});
    }
  }
  async #pasteInto(target, text, html, opts) {
    const { edHandle, owned } = await this.#resolveEditableHandle(target.handle);
    const activeHandle = edHandle ?? target.handle;
    try {
      if (!opts?.force) {
        await activeHandle.waitForElementState('visible', opts);
      }
      await activeHandle.evaluate((el, { text, html }) => {
        el.focus?.();
        const dt = new DataTransfer();
        dt.setData('text/plain', text);
        if (html) dt.setData('text/html', html);
        const pasteEv = new ClipboardEvent('paste', { bubbles: true, cancelable: true, clipboardData: dt });
        const notCancelled = el.dispatchEvent(pasteEv);
        if (!notCancelled) return;
        const tag = el.tagName.toLowerCase();
        if (tag === 'input' || tag === 'textarea') {
          const start = typeof el.selectionStart === 'number' ? el.selectionStart : el.value.length;
          const end = typeof el.selectionEnd === 'number' ? el.selectionEnd : el.value.length;
          if (typeof el.setRangeText === 'function') {
            el.setRangeText(text, start, end, 'end');
          } else {
            const proto = tag === 'textarea' ? HTMLTextAreaElement.prototype : HTMLInputElement.prototype;
            const setter = Object.getOwnPropertyDescriptor(proto, 'value')?.set;
            const nextVal = el.value.slice(0, start) + text + el.value.slice(end);
            if (setter) setter.call(el, nextVal); else el.value = nextVal;
          }
          el.dispatchEvent(new InputEvent('input', { bubbles: true, inputType: 'insertFromPaste', data: text }));
          el.dispatchEvent(new Event('change', { bubbles: true }));
        } else if (el.isContentEditable) {
          const doc = el.ownerDocument ?? document;
          const sel = doc.getSelection?.();
          if (sel && (!sel.anchorNode || !el.contains(sel.anchorNode))) {
            const range = doc.createRange();
            range.selectNodeContents(el);
            range.collapse(false);
            sel.removeAllRanges();
            sel.addRange(range);
          }
          if (html) doc.execCommand?.('insertHTML', false, html);
          else doc.execCommand?.('insertText', false, text);
        }
      }, { text: String(text), html: html ?? null });
    } finally {
      if (owned) await edHandle.dispose().catch(() => {});
    }
  }
  async #selectTextIn(target, text, prefix, suffix, opts) {
    if (!opts?.force) await target.handle.waitForElementState('visible', opts).catch(() => {});
    const found = await target.handle.evaluate((el, { text, prefix, suffix }) => {
      const full = (prefix || '') + text + (suffix || '');
      const tag = el.tagName.toLowerCase();
      if (tag === 'input' || tag === 'textarea') {
        const val = String(el.value ?? '');
        let idx = val.indexOf(full);
        if (idx < 0) idx = val.toLowerCase().indexOf(full.toLowerCase());
        if (idx < 0) return false;
        const start = idx + (prefix ? prefix.length : 0);
        const end = start + text.length;
        el.focus?.();
        if (typeof el.setSelectionRange === 'function') el.setSelectionRange(start, end);
        return true;
      }
      const doc = el.ownerDocument ?? document;
      const tw = doc.createTreeWalker(el, 4 /* NodeFilter.SHOW_TEXT */);
      const segs = [];
      let combined = '', node;
      while ((node = tw.nextNode())) {
        const chunk = node.nodeValue ?? '';
        if (!chunk.length) continue;
        segs.push({ node, start: combined.length, end: combined.length + chunk.length });
        combined += chunk;
      }
      let idx = combined.indexOf(full);
      if (idx < 0) idx = combined.toLowerCase().indexOf(full.toLowerCase());
      if (idx < 0) return false;
      const startOff = idx + (prefix ? prefix.length : 0);
      const endOff = startOff + text.length;
      const startSeg = segs.find(s => startOff >= s.start && startOff <= s.end);
      const endSeg = segs.find(s => endOff >= s.start && endOff <= s.end && endOff > s.start) ?? segs.find(s => endOff >= s.start && endOff <= s.end);
      if (!startSeg || !endSeg) return false;
      el.focus?.();
      const range = doc.createRange();
      range.setStart(startSeg.node, startOff - startSeg.start);
      range.setEnd(endSeg.node, endOff - endSeg.start);
      const sel = doc.getSelection?.();
      if (!sel) return false;
      sel.removeAllRanges();
      sel.addRange(range);
      return true;
    }, { text: String(text), prefix: prefix ?? '', suffix: suffix ?? '' });
    if (!found) fail('TARGET_NOT_FOUND', `Text span '${bounded(text, 80)}' was not found inside the target element.`, { delivery: 'not_sent', replayed_actions: 0 });
  }
  static #resolveWheelDirection(args) {
    if (args.direction) return args.direction;
    const dx = args.delta_x ?? 0, dy = args.delta_y ?? 0;
    if (Math.abs(dy) >= Math.abs(dx)) return dy < 0 ? 'up' : 'down';
    return dx < 0 ? 'left' : 'right';
  }
  async #act(entry, args, timeout, dispatched) {
    const wantsObserve = args.observe_after === 'diff' || args.observe_after === 'snapshot';
    if (args.action === 'click_ocr') {
      let phrases, baseState;
      if (args.capture_id) {
        const cap = entry.captures.get(args.capture_id);
        entry.captures.delete(args.capture_id);
        if (!cap || cap.expires < Date.now() || cap.revision !== entry.revision || !cap.ocrPhrases) {
          fail('STALE_CAPTURE', 'OCR capture_id is expired, consumed, or has no OCR phrases.');
        }
        const curState = await this.#stamp(entry);
        if (JSON.stringify(curState) !== JSON.stringify(cap.state)) fail('STALE_CAPTURE', 'Page/viewport/scroll changed after OCR read.');
        phrases = cap.ocrPhrases;
        baseState = curState;
      } else {
        const ocrRun = await this.#runTabOcr(entry, { language: args.language, timeout });
        phrases = ocrRun.scan.phrases ?? [];
        baseState = ocrRun.state;
      }
      const matches = BrowserController.#matchOcrPhrases(phrases, args.text, args.exact ?? true);
      if (matches.length === 0) {
        fail('TARGET_NOT_FOUND', `No OCR text matched '${bounded(args.text, 80)}' in this tab viewport.`, {
          delivery: 'not_sent', replayed_actions: 0, match_count: 0,
          candidates: phrases.slice(0, 8).map((p, idx) => ({ index: idx, text: p.text, bounds: p.bounds }))
        });
      }
      let chosen;
      if (args.index !== undefined) {
        if (args.index < 0 || args.index >= matches.length) fail('INVALID_ARGUMENT', `OCR match index ${args.index} is out of range (0..${matches.length - 1}).`);
        chosen = matches[args.index];
      } else if (matches.length > 1) {
        fail('AMBIGUOUS_TARGET', `Multiple OCR regions (${matches.length}) matched '${bounded(args.text, 80)}'. Pass index (0..${matches.length - 1}) or a more specific text.`, {
          delivery: 'not_sent', replayed_actions: 0, match_count: matches.length,
          candidates: matches.slice(0, 8).map(m => ({ index: m.matchIndex, text: m.text, bounds: m.bounds }))
        });
      } else {
        chosen = matches[0];
      }
      const caption = browserCaption('click_ocr', chosen.text);
      await dispatched(caption);
      await this.#visualCue(entry, { box: chosen.bounds, point: { x: chosen.x, y: chosen.y }, pulse: true, cue: 'click', label: caption });
      const btn = args.button ?? 'left';
      const clickCount = args.count ?? 1;
      await this.#withModifiers(entry.page, args.modifiers, () => entry.page.mouse.click(chosen.x, chosen.y, { button: btn, clickCount }));
      entry.captures.clear();
      const obs = await this.#observeAfter(entry, args, baseState);
      return { tab_id: entry.id, delivery: 'sent', verification: 'not_requested', clicked_text: chosen.text, bounds: chosen.bounds, ...obs };
    }
    const pointCaptureActions = ['click_point', 'mouse_move', 'click_mark', 'drag_point'];
    const wheelWithCapture = args.action === 'mouse_wheel' && args.capture_id !== undefined;
    if (pointCaptureActions.includes(args.action) || wheelWithCapture) {
      const capture = entry.captures.get(args.capture_id);
      if (args.action !== 'mouse_move') entry.captures.delete(args.capture_id);
      if (!capture || capture.expires < Date.now() || capture.revision !== entry.revision) fail('STALE_CAPTURE', 'Point token is expired, consumed or belongs to another tab.');
      const state = await this.#stamp(entry);
      if (JSON.stringify(state) !== JSON.stringify(capture.state)) fail('STALE_CAPTURE', 'Page/viewport/scroll changed after capture.');
      let x = args.x, y = args.y, cueBox = null, targetLabel = null;
      if (args.action === 'click_mark') {
        const mark = capture.marks?.get(args.mark);
        if (!mark) fail('INVALID_ARGUMENT', `Mark ${args.mark} does not exist in this capture.`);
        x = mark.x; y = mark.y; cueBox = mark.bounds ?? null; targetLabel = mark.name || `#${args.mark}`;
      } else {
        if (x >= capture.width || y >= capture.height) fail('STALE_CAPTURE', 'Coordinates are outside this image.');
        if (args.action === 'drag_point' && (args.to_x >= capture.width || args.to_y >= capture.height)) fail('STALE_CAPTURE', 'Destination coordinates are outside this image.');
        x = x * (capture.scaleX ?? 1); y = y * (capture.scaleY ?? 1);
        cueBox = { x: Math.round(x - 14), y: Math.round(y - 14), width: 28, height: 28 };
      }
      const wheelDir = args.action === 'mouse_wheel' ? BrowserController.#resolveWheelDirection(args) : null;
      const caption = browserCaption(args.action, targetLabel, wheelDir);
      const cueKind = args.action === 'mouse_wheel' ? `scroll_${wheelDir}` : ['click_point', 'click_mark'].includes(args.action) ? 'click' : null;
      await dispatched(caption);
      await this.#visualCue(entry, { box: cueBox, point: { x, y }, pulse: ['click_point', 'click_mark'].includes(args.action), cue: cueKind, label: caption });

      if (args.action === 'mouse_move') {
        await entry.page.mouse.move(x, y);
      } else if (args.action === 'mouse_wheel') {
        await entry.page.mouse.move(x, y);
        const hasDelta = args.delta_x !== undefined || args.delta_y !== undefined;
        const vertical = ['up', 'down'].includes(args.direction);
        const dirDelta = (args.pixels ?? 480) * (['up', 'left'].includes(args.direction) ? -1 : 1);
        await entry.page.mouse.wheel(hasDelta ? (args.delta_x ?? 0) : (vertical ? 0 : dirDelta), hasDelta ? (args.delta_y ?? 0) : (vertical ? dirDelta : 0));
        entry.captures.clear();
      } else if (args.action === 'drag_point') {
        const toX = args.to_x * (capture.scaleX ?? 1), toY = args.to_y * (capture.scaleY ?? 1);
        await entry.page.mouse.move(x, y);
        try {
          await entry.page.mouse.down();
          const steps = 12;
          for (let s = 1; s <= steps; s++) {
            const sx = x + (toX - x) * s / steps, sy = y + (toY - y) * s / steps;
            await entry.page.mouse.move(sx, sy);
            await this.#visualCue(entry, { point: { x: sx, y: sy }, immediate: true, waitGlide: false });
          }
        } finally { await entry.page.mouse.up().catch(() => {}); }
        await this.#visualCue(entry, { box: { x: Math.round(toX - 14), y: Math.round(toY - 14), width: 28, height: 28 }, point: { x: toX, y: toY }, pulse: true, cue: 'click', immediate: true, waitGlide: false });
        entry.captures.clear();
      } else {
        const btn = args.button ?? 'left';
        const clickCount = args.count ?? 1;
        await this.#withModifiers(entry.page, args.modifiers, () => entry.page.mouse.click(x, y, { button: btn, clickCount }));
        entry.captures.clear();
      }
      const obs = await this.#observeAfter(entry, args, state);
      return { tab_id: entry.id, delivery: 'sent', verification: 'not_requested', ...obs };
    }
    const target = args.ref || args.locator ? await this.#resolve(entry, args) : null;
    try {
      if (target?.info.password) fail('PASSWORD_FIELD', 'Password fields are excluded from this plugin.');
      if (target?.info.type === 'file') fail('ACTION_UNSUPPORTED', 'File uploads are not exposed by browser_act.');
      if (target?.info.href && ['click', 'double_click'].includes(args.action)) browserUrl(target.info.href);
      if (target?.info.disabled) fail('NOT_ACTIONABLE', 'The chosen target is disabled.');
      entry.captures.clear();
      const beforeStamp = wantsObserve ? await this.#stamp(entry).catch(() => null) : null;
      const scrollDir = ['scroll', 'mouse_wheel'].includes(args.action) ? BrowserController.#resolveWheelDirection(args) : null;
      const targetName = args.action === 'press'
        ? (target?.info.name ? `${args.key} · ${target.info.name}` : args.key)
        : (target?.info.name || '');
      const caption = browserCaption(args.action, targetName, scrollDir);
      const cueKind = ['scroll', 'mouse_wheel'].includes(args.action) && scrollDir
        ? `scroll_${scrollDir}`
        : ['fill', 'clear', 'type', 'paste', 'select_text', 'press'].includes(args.action)
          ? 'type'
          : ['click', 'right_click', 'double_click', 'check', 'uncheck', 'select_option'].includes(args.action)
            ? 'click'
            : null;
      if (args.action === 'drag') {
        const destination = await this.#resolve(entry, { ref: args.to_ref });
        if (destination.info.password) fail('PASSWORD_FIELD', 'Password targets are excluded.');
        await target.handle.scrollIntoViewIfNeeded({ timeout: Math.min(timeout, 1500) }).catch(() => {});
        await destination.handle.scrollIntoViewIfNeeded({ timeout: Math.min(timeout, 1500) }).catch(() => {});
        const sourceBox = await target.handle.boundingBox(), endBox = await destination.handle.boundingBox();
        const viewport = entry.page.viewportSize() ?? await entry.page.evaluate(() => ({ width: innerWidth, height: innerHeight }));
        if (!sourceBox || !endBox || [sourceBox, endBox].some(box => box.x < 0 || box.y < 0 || box.x + box.width > viewport.width || box.y + box.height > viewport.height)) fail('NOT_ACTIONABLE', 'Scroll both drag endpoints fully into this tab viewport first.');
        const sx0 = sourceBox.x + sourceBox.width / 2, sy0 = sourceBox.y + sourceBox.height / 2;
        const sx1 = endBox.x + endBox.width / 2, sy1 = endBox.y + endBox.height / 2;
        await dispatched(caption);
        await this.#visualCue(entry, { box: sourceBox, point: { x: sx0, y: sy0 }, pulse: true, cue: 'click', label: caption });
        await entry.page.mouse.move(sx0, sy0);
        try {
          await entry.page.mouse.down();
          const steps = 12;
          for (let s = 1; s <= steps; s++) {
            const cx = sx0 + (sx1 - sx0) * s / steps, cy = sy0 + (sy1 - sy0) * s / steps;
            await entry.page.mouse.move(cx, cy);
            await this.#visualCue(entry, { point: { x: cx, y: cy }, immediate: true, waitGlide: false });
          }
        } finally { await entry.page.mouse.up().catch(() => {}); }
        await this.#visualCue(entry, { box: endBox, point: { x: sx1, y: sy1 }, pulse: true, cue: 'click', immediate: true, waitGlide: false });
      } else {
        let dialogWake; const dialogOpened = new Promise(resolve => { dialogWake = resolve; }); entry.dialogWake = dialogWake;
        const execute = async () => {
          await dispatched(caption);
          if (target && !['scroll', 'mouse_wheel'].includes(args.action) && !this.headless) {
            await target.handle.scrollIntoViewIfNeeded({ timeout: Math.min(timeout, 900) }).catch(() => {});
          }
          let cueMetrics = null;
          if (!this.headless) {
            cueMetrics = await (target
              ? target.handle.evaluate(el => {
                  const r = el.getBoundingClientRect();
                  return {
                    vis: document.visibilityState === 'visible',
                    wx: window.screenX, wy: window.screenY, ww: window.outerWidth, wh: window.outerHeight,
                    vw: window.innerWidth, vh: window.innerHeight, title: document.title,
                    box: r.width > 0 && r.height > 0 ? { x: r.x, y: r.y, width: r.width, height: r.height } : null
                  };
                })
              : entry.page.evaluate(() => ({
                  vis: document.visibilityState === 'visible',
                  wx: window.screenX, wy: window.screenY, ww: window.outerWidth, wh: window.outerHeight,
                  vw: window.innerWidth, vh: window.innerHeight, title: document.title,
                  box: null
                }))).catch(() => null);
          }
          const liveBox = cueMetrics?.box ?? null;
          const tabHidden = cueMetrics ? cueMetrics.vis === false : entry.tabVisible === false;
          if (cueMetrics) entry.tabVisible = !tabHidden;
          const opts = this.attached && tabHidden ? { timeout, force: true } : { timeout };
          if (!this.headless && cueMetrics && !tabHidden) {
            if (liveBox) {
              await this.#visualCue(entry, {
                box: liveBox,
                pulse: cueKind === 'click',
                cue: cueKind,
                label: caption,
                metrics: cueMetrics
              });
            } else if (['scroll', 'mouse_wheel'].includes(args.action)) {
              await this.#visualCue(entry, {
                point: { x: cueMetrics.vw / 2, y: cueMetrics.vh / 2 },
                pulse: false,
                cue: cueKind,
                label: caption,
                metrics: cueMetrics
              });
            }
          } else if (!this.headless && tabHidden && this.presentedTabId === entry.id) {
            void this.bridge.request('presentation', { operation: 'tab_visibility', tab_id: entry.id, visible: false }).catch(() => {});
          }
          switch (args.action) {
            case 'click':
              await target.handle.click({
                ...opts,
                ...(args.button ? { button: args.button } : {}),
                ...(args.count ? { clickCount: args.count } : {}),
                ...(args.modifiers ? { modifiers: args.modifiers } : {})
              });
              break;
            case 'right_click':
              await target.handle.click({ ...opts, button: 'right', ...(args.modifiers ? { modifiers: args.modifiers } : {}) });
              break;
            case 'double_click':
              await target.handle.dblclick({ ...opts, ...(args.modifiers ? { modifiers: args.modifiers } : {}) });
              break;
            case 'hover': await target.handle.hover(opts); break;
            case 'fill': await this.#fillOrClear(entry, target, args.text, opts); break;
            case 'clear': await this.#fillOrClear(entry, target, '', opts); break;
            case 'type': await this.#typeInto(entry, target, args.text, opts); break;
            case 'paste': await this.#pasteInto(target, args.text, args.html, opts); break;
            case 'select_text': await this.#selectTextIn(target, args.text, args.prefix, args.suffix, opts); break;
            case 'press': await target.handle.press(args.key.split('+').map(normalizeKeyPart).join('+'), opts); break;
            case 'check': await target.handle.setChecked(true, opts); break;
            case 'uncheck': await target.handle.setChecked(false, opts); break;
            case 'select_option': await target.handle.selectOption({ label: args.option }, { timeout }); break;
            case 'scroll': {
              const vertical = ['up', 'down'].includes(args.direction), delta = (args.pixels ?? 600) * (['up', 'left'].includes(args.direction) ? -1 : 1);
              if (target) await target.handle.evaluate((element, { vertical, delta }) => element.scrollBy({ left: vertical ? 0 : delta, top: vertical ? delta : 0, behavior: 'instant' }), { vertical, delta });
              else await entry.page.evaluate(({ vertical, delta }) => window.scrollBy({ left: vertical ? 0 : delta, top: vertical ? delta : 0, behavior: 'instant' }), { vertical, delta });
              break;
            }
            case 'mouse_wheel': {
              const hasDelta = args.delta_x !== undefined || args.delta_y !== undefined;
              const vertical = ['up', 'down'].includes(args.direction), dirDelta = (args.pixels ?? 480) * (['up', 'left'].includes(args.direction) ? -1 : 1);
              if (target) {
                const box = liveBox ?? await target.handle.boundingBox();
                if (box) await entry.page.mouse.move(box.x + box.width / 2, box.y + box.height / 2);
              } else {
                const vw = cueMetrics?.vw, vh = cueMetrics?.vh;
                const vp = (vw && vh) ? { width: vw, height: vh } : (entry.page.viewportSize() ?? await entry.page.evaluate(() => ({ width: innerWidth, height: innerHeight })));
                await entry.page.mouse.move(vp.width / 2, vp.height / 2);
              }
              await entry.page.mouse.wheel(hasDelta ? (args.delta_x ?? 0) : (vertical ? 0 : dirDelta), hasDelta ? (args.delta_y ?? 0) : (vertical ? dirDelta : 0));
              break;
            }
            default: fail('INVALID_ARGUMENT', 'Unsupported browser action.');
          }
        };
        const action = execute(); action.catch(() => {});
        await Promise.race([action, dialogOpened]); entry.dialogWake = null;
        if (entry.dialog) { entry.pending = action; return { tab_id: entry.id, delivery: 'sent', verification: 'pending_dialog', dialog: { type: entry.dialog.type(), message: bounded(entry.dialog.message(), 2000) } }; }
      }
      const obs = await this.#observeAfter(entry, args, beforeStamp);
      return { tab_id: entry.id, delivery: 'sent', verification: 'not_requested', note: 'Read the target state or use browser_wait to verify the requested effect.', ...obs };
    } finally { if (target?.owned) await target.handle.dispose().catch(() => {}); }
  }
  async #wait(entry, args, timeout) {
    const deadline = Date.now() + timeout; let actual = null;
    do {
      if (this.interrupted === 'USER_STOPPED' || this.bridge.userStopped) fail('USER_STOPPED', 'Escape stopped control while waiting.');
      if (this.interrupted === 'NATIVE_CONTROL_LOST') fail('NATIVE_CONTROL_LOST', 'Native control helper was lost while waiting.');
      if (entry.page.isClosed()) fail('TAB_CLOSED', 'The selected tab closed while waiting.');
      let ocrPhrases = [];
      if (args.condition === 'url') actual = entry.page.url();
      else if (args.condition === 'ocr_text') {
        try {
          const { scan } = await this.#runTabOcr(entry, { language: args.language, timeout: Math.max(400, deadline - Date.now()) });
          actual = scan.text ?? '';
          ocrPhrases = scan.phrases ?? [];
        } catch (err) {
          if (err.code === 'CAPTURE_CHANGED') actual = null;
          else throw err;
        }
      }
      else {
        let target;
        try {
          target = await this.#resolve(entry, args, { includeCandidates: false });
          if (target.info.password) fail('PASSWORD_FIELD', 'Password content is excluded.');
          actual = args.condition === 'visible' ? target.info.visible : args.condition === 'hidden' ? !target.info.visible : args.condition === 'value' ? target.info.value : args.condition === 'checked' ? target.info.checked : await target.handle.innerText();
        } catch (error) {
          if (args.condition === 'hidden' && error.code === 'TARGET_NOT_FOUND') actual = true;
          else if (error.code === 'TARGET_NOT_FOUND' || (!args.ref && error.code === 'STALE_BROWSER_REF')) actual = null;
          else throw error;
        }
        finally { if (target?.owned) await target.handle.dispose().catch(() => {}); }
      }
      const ocrLoose = args.condition === 'ocr_text' && (args.contains === true || args.exact === false);
      const matches = ['visible', 'hidden'].includes(args.condition)
        ? actual === true
        : args.condition === 'ocr_text'
          ? typeof actual === 'string' && (
              ocrLoose
                ? (actual.toLowerCase().includes(String(args.equals).toLowerCase()) || BrowserController.#foldOcr(actual).includes(BrowserController.#foldOcr(args.equals)) || BrowserController.#matchOcrPhrases(ocrPhrases, args.equals, false).length > 0)
                : (actual === args.equals || BrowserController.#matchOcrPhrases(ocrPhrases, args.equals, true).length > 0)
            )
          : args.contains
            ? typeof actual === 'string' && actual.includes(args.equals)
            : actual === args.equals;
      if (matches) return { tab_id: entry.id, verification: 'passed', condition: args.condition, value: typeof actual === 'string' ? bounded(actual, 10000) : actual };
      if (Date.now() >= deadline) break;
      await new Promise(resolve => {
        let timer = null;
        const wake = () => { clearTimeout(timer); this.stopWaiters.delete(wake); resolve(); };
        this.stopWaiters.add(wake);
        timer = setTimeout(wake, args.condition === 'ocr_text' ? 120 : 50);
      });
    } while (true);
    return { tab_id: entry.id, verification: 'failed', condition: args.condition, value: typeof actual === 'string' ? bounded(actual, 10000) : actual, reason: 'Postcondition was not observed before timeout.' };
  }
  async #stamp(entry) {
    if (!entry.stamp) entry.stamp = await entry.page.evaluateHandle(() => { const state = { revision: 0, observer: null }; state.observer = new MutationObserver(() => state.revision++); state.observer.observe(document, { subtree: true, attributes: true, childList: true, characterData: true }); return state; });
    return entry.stamp.evaluate(state => ({ revision: state.revision, x: scrollX, y: scrollY, width: innerWidth, height: innerHeight, url: location.href }));
  }
  async #capture(entry, args, timeout) {
    const maxMarks = args.max_marks ?? 40;
    const selector = INTERACTIVE_SELECTOR;
    const rawMarks = args.annotate ? await entry.page.evaluate(({ maxMarks, selector }) => {
      const out = [], seen = [];
      let scanned = 0;
      const vw = window.innerWidth, vh = window.innerHeight;
      const contentNameRoles = ['button', 'link', 'tab', 'menuitem', 'menuitemcheckbox', 'menuitemradio', 'option', 'treeitem', 'switch'];
      const deepElementFromPoint = (x, y) => {
        if (x < 0 || y < 0 || x >= vw || y >= vh) return null;
        let hit = document.elementFromPoint(x, y);
        const visited = new Set();
        while (hit && hit.shadowRoot && !visited.has(hit)) {
          visited.add(hit);
          const inner = hit.shadowRoot.elementFromPoint(x, y);
          if (!inner || inner === hit) break;
          hit = inner;
        }
        return hit;
      };
      const nextHostParent = n => n ? (n.parentElement || (n.getRootNode?.() instanceof ShadowRoot ? n.getRootNode().host : null)) : null;
      const hitsTarget = (el, x, y) => {
        const hit = deepElementFromPoint(x, y);
        if (!hit) return false;
        for (let cur = hit; cur; cur = nextHostParent(cur)) if (cur === el) return true;
        for (let cur = el; cur; cur = nextHostParent(cur)) {
          if (cur === hit && (hit.tagName === 'LABEL' || hit.matches?.('a[href],button,[role="button"]'))) return true;
        }
        const lbl = hit.closest?.('label');
        return !!(lbl && (lbl.control === el || lbl.contains(el)));
      };
      const findUncoveredPoint = (el, x0, y0, x1, y1) => {
        const w = x1 - x0, h = y1 - y0;
        const pts = [
          [x0 + w * 0.5, y0 + h * 0.5],
          [x0 + w * 0.25, y0 + h * 0.25],
          [x0 + w * 0.75, y0 + h * 0.25],
          [x0 + w * 0.25, y0 + h * 0.75],
          [x0 + w * 0.75, y0 + h * 0.75]
        ];
        for (const [px, py] of pts) {
          if (hitsTarget(el, px, py)) return { x: Math.round(px), y: Math.round(py) };
        }
        return null;
      };
      const visitMarkEl = el => {
        if (out.length >= maxMarks || scanned >= 600) return;
        scanned++;
        const box = el.getBoundingClientRect();
        if (box.width < 6 || box.height < 6) return;
        const x0 = Math.max(0, box.left), y0 = Math.max(0, box.top), x1 = Math.min(vw, box.right), y1 = Math.min(vh, box.bottom);
        if (x1 - x0 < 6 || y1 - y0 < 6) return;
        const tag = el.tagName.toLowerCase(), type = (el.getAttribute('type') ?? '').toLowerCase();
        if (el.isContentEditable && el.parentElement?.isContentEditable && !el.getAttribute('role') && !['a', 'button'].includes(tag)) return;
        if (el.closest?.('[inert],[aria-hidden="true"]')) return;
        const style = getComputedStyle(el);
        if (style.visibility === 'hidden' || style.display === 'none' || Number(style.opacity) === 0) return;
        const hitPt = findUncoveredPoint(el, x0, y0, x1, y1);
        if (!hitPt) return;
        const cx = hitPt.x, cy = hitPt.y;
        if (seen.some(p => Math.abs(p.x - cx) <= 5 && Math.abs(p.y - cy) <= 5)) return;
        seen.push({ x: cx, y: cy });
        const isEditable = !!el.isContentEditable && !['input', 'textarea', 'select', 'button', 'a', 'summary'].includes(tag);
        const role = el.getAttribute('role') || (isEditable ? 'textbox' : ({ button: 'button', a: 'link', textarea: 'textbox', select: 'combobox', summary: 'button', output: 'status', input: type === 'checkbox' ? 'checkbox' : type === 'radio' ? 'radio' : ['button', 'submit', 'reset'].includes(type) ? 'button' : 'textbox' }[tag] ?? tag));
        const rootNode = el.getRootNode?.();
        const labelled = (el.getAttribute('aria-labelledby') ?? '').split(/\s+/).filter(Boolean).map(id => (rootNode?.getElementById?.(id) ?? document.getElementById(id))?.textContent ?? '').join(' ').trim();
        const textLabel = !isEditable && (['button', 'a', 'summary'].includes(tag) || contentNameRoles.includes(role)) ? (el.innerText ?? '').replace(/\s+/g, ' ').trim() : '';
        const name = (el.getAttribute('aria-label') || labelled || [...(el.labels ?? [])].map(l => l.innerText).join(' ').trim() || textLabel || el.getAttribute('placeholder') || el.getAttribute('aria-placeholder') || el.getAttribute('data-placeholder') || el.getAttribute('title') || '').slice(0, 120);
        out.push({ mark: out.length + 1, role, name, cx, cy, bounds: { x: Math.round(x0), y: Math.round(y0), width: Math.round(x1 - x0), height: Math.round(y1 - y0) } });
      };
      const walk = node => {
        if (out.length >= maxMarks || scanned >= 600) return;
        if (node.shadowRoot) walk(node.shadowRoot);
        const tw = document.createTreeWalker(node, 1);
        let cur = tw.nextNode();
        while (cur && out.length < maxMarks && scanned < 600) {
          if (cur.matches?.(selector)) visitMarkEl(cur);
          if (cur.shadowRoot) walk(cur.shadowRoot);
          cur = tw.nextNode();
        }
      };
      walk(document.body || document.documentElement);
      return out;
    }, { maxMarks, selector }) : null;
    const state = await this.#stamp(entry), revision = entry.revision;
    let bytes = await entry.page.screenshot({ type: 'png', fullPage: false, caret: 'initial', scale: 'css', timeout });
    if (entry.revision !== revision || JSON.stringify(state) !== JSON.stringify(await this.#stamp(entry))) fail('CAPTURE_CHANGED', 'The page changed during capture. No point token was issued.');
    let ocrPhrases = null;
    if (rawMarks && args.include_ocr && rawMarks.length < maxMarks) {
      const ocrReply = await this.bridge.request('ocr', {
        png_base64: bytes.toString('base64'),
        ...(args.language ? { language: args.language } : {}),
        timeout_ms: Math.min(8000, Math.max(500, timeout))
      });
      if (!ocrReply.ok) fail(ocrReply.error?.code ?? 'OCR_FAILED', ocrReply.error?.message ?? 'Browser OCR failed.', ocrReply.error?.details);
      ocrPhrases = ocrReply.data?.phrases ?? [];
      for (const p of ocrPhrases) {
        if (rawMarks.length >= maxMarks) break;
        const b = p.bounds;
        if (!b || b.width < 6 || b.height < 6) continue;
        const area = Math.max(1, b.width * b.height);
        const covered = rawMarks.some(m => {
          const mb = m.bounds;
          if (p.x >= mb.x && p.x <= mb.x + mb.width && p.y >= mb.y && p.y <= mb.y + mb.height) return true;
          const ix = Math.max(0, Math.min(mb.x + mb.width, b.x + b.width) - Math.max(mb.x, b.x));
          const iy = Math.max(0, Math.min(mb.y + mb.height, b.y + b.height) - Math.max(mb.y, b.y));
          return ix * iy >= area * 0.35;
        });
        if (!covered) {
          rawMarks.push({ mark: rawMarks.length + 1, role: 'ocr_text', name: p.text.slice(0, 120), source: 'ocr', cx: p.x, cy: p.y, bounds: b });
        }
      }
    }
    const fitted = fitPng(bytes); bytes = fitted.image;
    const width = fitted.width, height = fitted.height, scaleX = state.width / width, scaleY = state.height / height;
    if (rawMarks && rawMarks.length > 0) bytes = annotatePng(bytes, rawMarks.map(mark => ({ ...mark, bounds: { x: Math.round(mark.bounds.x / scaleX), y: Math.round(mark.bounds.y / scaleY), width: Math.round(mark.bounds.width / scaleX), height: Math.round(mark.bounds.height / scaleY) } })));
    const capture_id = 'bcap-' + randomUUID(); entry.captures.clear();
    entry.captures.set(capture_id, { state, revision, width, height, scaleX, scaleY, expires: Date.now() + 10000, marks: rawMarks ? new Map(rawMarks.map(m => [m.mark, { x: m.cx, y: m.cy, role: m.role, name: m.name, bounds: m.bounds }])) : null, ocrPhrases });
    entry.freshRead = true;
    return { tab_id: entry.id, capture_id, width, height, source_viewport: { width: state.width, height: state.height }, ...(rawMarks ? { marks: rawMarks.map(m => ({ mark: m.mark, role: m.role, name: m.name, ...(m.source ? { source: m.source } : {}) })) } : {}), image: bytes.toString('base64'), coordinate_system: 'returned image pixels mapped to this tab viewport; single use; 10s', memory_only: true };
  }
  async #dialog(entry, args, dispatched) {
    if (!entry.dialog) { if (args.operation === 'inspect') return { tab_id: entry.id, dialog: null }; fail('DIALOG_NOT_FOUND', 'This tab has no pending JavaScript dialog.'); }
    const dialog = entry.dialog;
    if (args.operation === 'inspect') return { tab_id: entry.id, dialog: { type: dialog.type(), message: bounded(dialog.message(), 2000), default_value: bounded(dialog.defaultValue(), 1000) } };
    if (args.prompt_text !== undefined && dialog.type() !== 'prompt') fail('INVALID_ARGUMENT', 'prompt_text requires a prompt dialog.');
    await dispatched(DEFAULT_BANNER_CAPTION);
    entry.dialog = null;
    let dialogWake; const dialogOpened = new Promise(resolve => { dialogWake = resolve; }); entry.dialogWake = dialogWake;
    try {
      if (args.operation === 'accept') await dialog.accept(args.prompt_text); else await dialog.dismiss();
      if (entry.pending) {
        const pending = entry.pending; entry.pending = null;
        try { await Promise.race([pending, dialogOpened]); }
        catch (err) { if (err?.name !== 'TimeoutError') throw err; }
      }
    } finally { entry.dialogWake = null; }
    if (entry.dialog) return { tab_id: entry.id, handled: true, action: args.operation, delivery: 'sent', verification: 'pending_dialog', dialog: { type: entry.dialog.type(), message: bounded(entry.dialog.message(), 2000) } };
    return { tab_id: entry.id, handled: true, action: args.operation, delivery: 'sent' };
  }
  stop(code = 'USER_STOPPED') {
    this.interrupted = code;
    this.generation++;
    for (const wake of [...this.stopWaiters]) wake();
    return this.#dispose(false);
  }
  async #dispose(endScope, { shutdown = false } = {}) {
    await this.endWorkflowActivity();
    this.userCandidates.clear();
    if (this.closing) { await this.closing; if (endScope) { this.tabs.clear(); this.pages = new WeakMap(); this.scoped = false; this.sessionId = null; this.interrupted = null; this.persistentProfile = null; this.starterPage = null; this.handoff = null; this.presentedTabId = null; } return; }
    const browser = this.browser, context = this.context, isPersistent = !!this.persistentProfile, isAttached = this.attached, isExtBacked = this.extensionBacked;
    const preserveDeliverable = isAttached && endScope && !shutdown;
    const pages = [...this.tabs.values()]
      .filter(tab => !tab.page.isClosed() && !tab.claimedUserTab && !(preserveDeliverable && tab.keepOpen))
      .map(tab => tab.page);
    this.sessionCleanupListeners?.(); this.sessionCleanupListeners = null;
    this.browser = null; this.context = null; this.starterPage = null; this.contextClosed = true; this.presentedTabId = null;
    for (const entry of this.tabs.values()) {
      this.#invalidate(entry);
      const cdp = entry.visCdp; entry.visCdp = null;
      if (cdp) void cdp.detach().catch(() => {});
    }
    const closePages = pages.length > 0 ? Promise.allSettled(pages.map(page => page.close({ runBeforeUnload: false }))) : Promise.resolve();
    this.pagesClosing = closePages;
    this.closing = (async () => {
      const target = isPersistent ? context : browser;
      if (target) {
        await closePages;
        if (isAttached) {
          if (pages.some(page => !page.isClosed())) { this.browser = browser; this.context = context; fail('BROWSER_CLOSE_UNCONFIRMED', 'An agent work tab did not close. Personal Chrome was left open; the session remains scoped.'); }
          if (!shutdown) {
            if (isExtBacked && this.hubClient && this.hubSessionToken) {
              await this.hubClient.releasePreservedTabs(this.hubSessionToken).catch(() => {});
            }
            return;
          }
          if (this.cachedAttachedBrowser === target) {
            this.cachedAttachedBrowser = null; this.cachedAttachedEndpoint = null; this.cachedExtensionBacked = false;
          }
        }
        try { await target.close(); }
        catch { if (browser?.isConnected()) { this.browser = browser; this.context = context; fail('BROWSER_CLOSE_UNCONFIRMED', 'Owned browser closure was not confirmed. The browser scope remains locked.'); } }
        if (browser?.isConnected()) { this.browser = browser; this.context = context; fail('BROWSER_CLOSE_UNCONFIRMED', 'Owned browser is still connected; scope was not released.'); }
      }
      if (shutdown && this.cachedAttachedBrowser) {
        const pooled = this.cachedAttachedBrowser;
        this.cachedAttachedBrowser = null; this.cachedAttachedEndpoint = null; this.cachedExtensionBacked = false;
        await pooled.close().catch(() => {});
      }
    })();
    try { await this.closing; } finally { this.closing = null; this.pagesClosing = null; if (endScope && !this.browser) { this.tabs.clear(); this.pages = new WeakMap(); this.scoped = false; this.sessionId = null; this.interrupted = null; this.persistentProfile = null; this.starterPage = null; this.handoff = null; this.presentedTabId = null; } }
  }
  async close({ shutdown = false } = {}) { this.generation++; await this.#dispose(true, { shutdown }); if (!this.bridge.closed) await this.bridge.request('system', { operation: 'control_end' }).catch(() => {}); }
}
