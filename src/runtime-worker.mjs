import { parentPort } from 'node:worker_threads';
import { newAsyncRuntime } from 'quickjs-emscripten';

const runtime = await newAsyncRuntime();
runtime.setMemoryLimit(32 * 1024 * 1024);
runtime.setMaxStackSize(256 * 1024);
let deadline = Infinity;
runtime.setInterruptHandler(() => Date.now() >= deadline);
const vm = runtime.newContext();
let sequence = 0;
const replies = new Map();
const call = vm.newAsyncifiedFunction('__desktopCall', async (method, args) => {
  const id = ++sequence;
  const result = await new Promise(resolve => { replies.set(id, resolve); parentPort.postMessage({ type: 'call', id, method: vm.getString(method), json: vm.getString(args) }); });
  return vm.newString(JSON.stringify(result));
});
vm.setProp(vm.global, '__desktopCall', call); call.dispose();
const bootstrap = vm.evalCode(`
  globalThis.state = Object.create(null);
  (() => {
    const stringify = JSON.stringify, parse = JSON.parse, compile = Function;
    const isArray = Array.isArray, assign = Object.assign, freeze = Object.freeze;
    const strNormalize = Function.prototype.call.bind(String.prototype.normalize);
    const strReplace = Function.prototype.call.bind(String.prototype.replace);
    const strLower = Function.prototype.call.bind(String.prototype.toLowerCase);
    const strTrim = Function.prototype.call.bind(String.prototype.trim);
    const strIncludes = Function.prototype.call.bind(String.prototype.includes);
    const strStartsWith = Function.prototype.call.bind(String.prototype.startsWith);
    const reTest = Function.prototype.call.bind(RegExp.prototype.test);
    const arrFilter = Function.prototype.call.bind(Array.prototype.filter);
    const arrMap = Function.prototype.call.bind(Array.prototype.map);
    const arrSlice = Function.prototype.call.bind(Array.prototype.slice);
    const arrSort = Function.prototype.call.bind(Array.prototype.sort);
    const arrConcat = Function.prototype.call.bind(Array.prototype.concat);

    const DIACRITICS_RE = /[\\u0300-\\u036f]/g;
    const D_STROKE_RE = /[\\u0110\\u0111]/g;
    const WS_RE = /\\s+/g;
    const BROWSER_REF_RE = /^b\\d+$/;
    const DESKTOP_REF_RE = /^@/;
    const WINDOW_ID_RE = /^w-/;

    const fold = value => {
      if (value === undefined || value === null) return '';
      const raw = String(value);
      if (!raw) return '';
      const nfd = strNormalize(raw, 'NFD');
      const stripped = strReplace(strReplace(nfd, DIACRITICS_RE, ''), D_STROKE_RE, 'd');
      return strTrim(strReplace(strLower(stripped), WS_RE, ' '));
    };

    const matchText = (actual, expected, exact = false, caseSensitiveExact = false) => {
      if (expected === undefined || expected === null) return true;
      const a = String(actual ?? ''), e = String(expected);
      if (exact) return caseSensitiveExact ? a === e : strLower(a) === strLower(e);
      if (strIncludes(strLower(a), strLower(e))) return true;
      const fe = fold(e);
      return fe.length === 0 ? true : strIncludes(fold(a), fe);
    };

    const normDesktopRole = role => {
      if (!role) return undefined;
      const r = strTrim(strLower(String(role)));
      if (r === 'textbox' || r === 'textfield' || r === 'textarea' || r === 'searchfield' || r === 'input') return 'edit';
      if (r === 'link') return 'hyperlink';
      if (r === 'check_box') return 'checkbox';
      if (r === 'combo_box' || r === 'dropdown' || r === 'select') return 'combobox';
      if (r === 'list_item') return 'listitem';
      if (r === 'menu_item') return 'menuitem';
      if (r === 'radio_button' || r === 'radio') return 'radiobutton';
      if (r === 'tab_item') return 'tabitem';
      if (r === 'tree_item') return 'treeitem';
      if (r === 'statictext') return 'text';
      if (r === 'img') return 'image';
      return r;
    };

    const normBrowserRole = role => {
      if (!role) return undefined;
      const r = strTrim(strLower(String(role)));
      if (r === 'edit' || r === 'input' || r === 'textarea' || r === 'textfield') return 'textbox';
      if (r === 'hyperlink') return 'link';
      if (r === 'dropdown' || r === 'select' || r === 'combo_box') return 'combobox';
      if (r === 'radiobutton' || r === 'radio_button') return 'radio';
      if (r === 'check_box') return 'checkbox';
      return r;
    };

    const invoke = __desktopCall;
    const call = (method, args = {}) => {
      const response = parse(invoke(method, stringify(args)));
      if (!response.ok) {
        const error = new Error(response.error.message);
        error.code = response.error.code;
        if (response.error.details !== undefined) error.details = response.error.details;
        throw error;
      }
      return response.data;
    };

    const unwrapDesktopItems = source => {
      const obs = source && source.observation ? source.observation : source;
      return obs && isArray(obs.items) ? { obs, items: obs.items } : null;
    };

    const api = Object.create(null);
    for (const method of ['windows','observe','find','act','query','system','capture','read']) api[method] = args => call(method, args);
    api.fold = fold;
    api.matchText = (actual, expected, exact = false) => matchText(actual, expected, exact, false);

    api.all = (source, filter = {}) => {
      const unwrapped = unwrapDesktopItems(source);
      if (!unwrapped) {
        const res = api.find(assign({}, source, filter));
        return res && isArray(res.items) ? res.items : [];
      }
      const exact = filter.exact ?? false;
      const wantRole = normDesktopRole(filter.role);
      const wantName = filter.name;
      const foldedWant = wantName !== undefined ? fold(wantName) : '';
      const matched = arrFilter(unwrapped.items, item => {
        if (wantRole !== undefined && item.role !== wantRole) return false;
        if (wantName !== undefined && !matchText(item.name, wantName, exact, false)) return false;
        if (filter.value !== undefined && !matchText(item.value, filter.value, exact, false)) return false;
        if (filter.context !== undefined && !matchText(item.context, filter.context, false, false)) return false;
        if (filter.enabled !== undefined && Boolean(item.enabled !== false) !== Boolean(filter.enabled)) return false;
        if (filter.offscreen !== undefined && Boolean(item.offscreen === true) !== Boolean(filter.offscreen)) return false;
        return true;
      });
      const scored = arrMap(matched, (item, idx) => {
        let score = (item.offscreen ? 0 : 1000) + (item.enabled === false ? 0 : 500);
        if (wantName !== undefined) {
          const nm = String(item.name ?? '');
          if (strLower(nm) === strLower(String(wantName))) score += 120;
          else if (fold(nm) === foldedWant) score += 90;
          else if (strStartsWith(fold(nm), foldedWant)) score += 50;
        }
        return { item, idx, score };
      });
      arrSort(scored, (a, b) => b.score !== a.score ? b.score - a.score : a.idx - b.idx);
      return arrMap(scored, x => x.item);
    };

    api.one = (source, filter) => {
      if (filter === undefined) {
        const unwrapped = unwrapDesktopItems(source);
        if (!unwrapped && source && typeof source === 'object') {
          const found = api.find(source);
          if (!found || found.complete !== true || found.items?.length !== 1) throw new Error('one() requires exactly one candidate in a complete search. Narrow the scope.');
          return found.items[0];
        }
        if (!source || source.complete !== true || source.items?.length !== 1) throw new Error('one() requires exactly one candidate in a complete search. Narrow the scope.');
        return source.items[0];
      }
      const unwrapped = unwrapDesktopItems(source);
      if (!unwrapped || unwrapped.obs.complete !== true) throw new Error('one(source, filter) requires a complete observation.');
      const matches = api.all(unwrapped.obs, assign({ exact: true }, filter));
      if (matches.length !== 1) {
        const preview = arrMap(arrSlice(matches, 0, 3), m => '[' + m.role + '] "' + (m.name ?? '') + '"').join(', ');
        throw new Error('one() matched ' + matches.length + ' candidates' + (preview ? ': ' + preview : '') + '. Narrow the filter.');
      }
      return matches[0];
    };

    api.best = (source, filter = {}) => {
      const matches = api.all(source, assign({ exact: false, enabled: true, offscreen: false }, filter));
      if (matches.length === 0) throw new Error('best() found no enabled on-screen candidate.');
      return matches[0];
    };

    const toDesktopRef = target => {
      if (typeof target === 'string' && reTest(DESKTOP_REF_RE, target)) return target;
      if (target && typeof target === 'object' && typeof target.ref === 'string') return target.ref;
      throw new Error('Expected a guarded @ref or UI item object.');
    };

    api.click = (target, opts = {}) => api.act(assign({ action: 'click', ref: toDesktopRef(target) }, opts));
    api.doubleClick = (target, opts = {}) => api.act(assign({ action: 'double_click', ref: toDesktopRef(target) }, opts));
    api.rightClick = (target, opts = {}) => api.act(assign({ action: 'right_click', ref: toDesktopRef(target) }, opts));
    api.fill = (target, text, opts = {}) => {
      const ref = toDesktopRef(target);
      const clean = assign({}, opts);
      const verify = clean.verify !== false;
      delete clean.verify;
      const expect = clean.expect ?? (verify ? { property: 'value', equals: String(text) } : undefined);
      return api.act(assign({ action: 'set_value', ref, text: String(text) }, expect ? { expect } : {}, clean));
    };
    api.type = (targetOrWindow, text, opts = {}) => {
      const clean = assign({}, opts);
      const autoFocus = clean.focus === true;
      delete clean.focus;
      if (typeof targetOrWindow === 'string' && reTest(WINDOW_ID_RE, targetOrWindow)) {
        return api.act(assign({ action: 'type_text', window_id: targetOrWindow, text: String(text) }, clean));
      }
      const ref = toDesktopRef(targetOrWindow);
      if (autoFocus) api.act({ action: 'focus', ref });
      return api.act(assign({ action: 'type_text', ref, text: String(text) }, clean));
    };
    api.press = (targetOrWindow, key, opts = {}) => {
      if (typeof targetOrWindow === 'string' && reTest(WINDOW_ID_RE, targetOrWindow)) {
        return api.act(assign({ action: 'press_key', window_id: targetOrWindow, key: String(key) }, opts));
      }
      return api.act(assign({ action: 'press_key', ref: toDesktopRef(targetOrWindow), key: String(key) }, opts));
    };
    api.paste = (targetOrWindow, text, opts = {}) => {
      if (typeof targetOrWindow === 'string' && reTest(WINDOW_ID_RE, targetOrWindow)) {
        return api.act(assign({ action: 'paste', window_id: targetOrWindow, text: String(text) }, opts));
      }
      return api.act(assign({ action: 'paste', ref: toDesktopRef(targetOrWindow), text: String(text) }, opts));
    };
    api.selectText = (target, text, opts = {}) => api.act(assign({ action: 'select_text', ref: toDesktopRef(target), text: String(text) }, opts));
    api.tree = (windowOrOpts, opts = {}) => {
      const base = typeof windowOrOpts === 'string'
        ? (reTest(DESKTOP_REF_RE, windowOrOpts) ? { root_ref: windowOrOpts } : { window_id: windowOrOpts })
        : assign({}, windowOrOpts);
      return api.observe(assign({ format: 'tree' }, base, opts));
    };
    api.waitFor = spec => {
      if (spec && spec.query !== undefined) return api.query(assign({ operation: 'window_wait' }, spec));
      if (spec && spec.text !== undefined && spec.ref === undefined) return api.query(assign({ operation: spec.source === 'ocr' ? 'ocr_wait' : 'text_wait' }, spec));
      return api.query(assign({ operation: 'wait' }, spec));
    };
    api.ocr = (windowOrOpts, opts = {}) => {
      const base = typeof windowOrOpts === 'string'
        ? (reTest(DESKTOP_REF_RE, windowOrOpts) ? { root_ref: windowOrOpts } : { window_id: windowOrOpts })
        : assign({}, windowOrOpts);
      return api.read(assign({ operation: 'ocr' }, base, opts));
    };
    api.clickOcr = (window_id, text, opts = {}) => api.act(assign({ action: 'click_ocr', window_id: String(window_id), text: String(text) }, opts));
    api.clickText = api.clickOcr;
    api.snap = (window_id, side = 'left', opts = {}) => {
      const s = strTrim(strLower(String(side)));
      const operation = s === 'center' ? 'center_window' : s === 'right' ? 'snap_right' : 'snap_left';
      return api.system(assign({ operation, window_id: String(window_id) }, opts));
    };
    api.fillForm = (sourceOrWindowId, fieldsMap, opts = {}) => {
      const snap = typeof sourceOrWindowId === 'string'
        ? api.observe({ window_id: sourceOrWindowId, depth: 8, limit: 80 })
        : sourceOrWindowId;
      const entries = Object.entries(fieldsMap ?? {});
      const filled = [];
      for (let i = 0; i < entries.length; i++) {
        const [label, val] = entries[i];
        const field = api.best(snap, { role: 'edit', name: label });
        api.fill(field, val, opts);
        filled.push({ name: field.name, ref: field.ref });
      }
      return { count: filled.length, fields: filled };
    };
    api.bindApp = (queryOrWindowId, opts = {}) => {
      let winId = null, meta = null;
      if (typeof queryOrWindowId === 'string' && reTest(WINDOW_ID_RE, queryOrWindowId)) {
        winId = queryOrWindowId;
      } else if (queryOrWindowId && typeof queryOrWindowId === 'object' && typeof queryOrWindowId.id === 'string') {
        winId = queryOrWindowId.id;
        meta = queryOrWindowId;
      } else {
        const q = String(queryOrWindowId ?? '');
        if (opts.wait_ms && opts.wait_ms > 0) {
          const waited = api.query({ operation: 'window_wait', query: q, timeout_ms: opts.wait_ms });
          if (waited?.window?.id) { winId = waited.window.id; meta = waited.window; }
        }
        if (!winId) {
          const list = api.windows({ query: q, limit: 20 });
          const wins = list?.windows ?? [];
          if (wins.length === 0) throw new Error('bindApp() found no visible window matching "' + q + '".');
          const fg = arrFilter(wins, w => w.foreground === true);
          meta = fg.length === 1 ? fg[0] : wins[0];
          winId = meta.id;
        }
      }
      if (!globalThis.state.__apps) globalThis.state.__apps = Object.create(null);
      const slot = globalThis.state.__apps[winId] ?? (globalThis.state.__apps[winId] = { id: winId, lastSnapshot: null });
      const resolveAppTarget = (target, defaultRole) => {
        if (typeof target === 'string' && reTest(DESKTOP_REF_RE, target)) return target;
        if (target && typeof target === 'object' && typeof target.ref === 'string') return target.ref;
        const filter = typeof target === 'string'
          ? (defaultRole ? { role: defaultRole, name: target } : { name: target })
          : assign({}, target);
        return api.best(api.observe({ window_id: winId, depth: filter.depth ?? 6, limit: 60 }), filter).ref;
      };
      const handle = Object.create(null);
      handle.id = winId;
      handle.window_id = winId;
      handle.info = meta;
      handle.observe = (o = {}) => {
        const clean = assign({}, o);
        const useDiff = clean.diff === true;
        delete clean.diff;
        const res = api.observe(assign({ window_id: winId }, useDiff && slot.lastSnapshot ? { since: slot.lastSnapshot } : {}, clean));
        if (res?.snapshot) slot.lastSnapshot = res.snapshot;
        return res;
      };
      handle.tree = (o = {}) => handle.observe(assign({ format: 'tree' }, o));
      handle.find = (filter = {}) => api.find(assign({ window_id: winId }, filter));
      handle.one = filter => api.one(assign({ window_id: winId }, filter));
      handle.best = (filter = {}) => api.best(handle.observe({ depth: filter.depth ?? 6, limit: 60 }), filter);
      handle.ocr = (o = {}) => api.ocr(winId, o);
      handle.click = (target, o = {}) => api.click(resolveAppTarget(target), o);
      handle.clickOcr = (text, o = {}) => api.clickOcr(winId, text, o);
      handle.clickText = handle.clickOcr;
      handle.fill = (target, text, o = {}) => api.fill(resolveAppTarget(target, 'edit'), text, o);
      handle.paste = (targetOrNull, text, o = {}) => targetOrNull ? api.paste(resolveAppTarget(targetOrNull, 'edit'), text, o) : api.paste(winId, text, o);
      handle.selectText = (target, text, o = {}) => api.selectText(resolveAppTarget(target), text, o);
      handle.type = (targetOrNull, text, o = {}) => targetOrNull ? api.type(resolveAppTarget(targetOrNull, 'edit'), text, o) : api.type(winId, text, o);
      handle.press = (key, targetOrOpts = null, maybeOpts = {}) => {
        if (!targetOrOpts || (typeof targetOrOpts === 'object' && !targetOrOpts.ref && !targetOrOpts.role && !targetOrOpts.name)) {
          return api.press(winId, key, targetOrOpts ?? {});
        }
        return api.press(resolveAppTarget(targetOrOpts), key, maybeOpts);
      };
      handle.scroll = (target, direction = 'down', o = {}) => api.act(assign({ action: 'scroll', ref: resolveAppTarget(target), direction }, o));
      handle.waitFor = spec => api.waitFor(assign({ window_id: winId }, spec));
      handle.snap = (side = 'left', o = {}) => api.snap(winId, side, o);
      handle.focus = () => api.act({ action: 'focus_window', window_id: winId });
      return freeze(handle);
    };
    api.emit = value => call('emit', { value });
    globalThis.desktop = freeze(api);

    const bApi = Object.create(null);
    for (const method of ['session','tabs','read','act','wait','capture','dialog']) bApi[method] = args => call('browser:' + method, args);
    bApi.fold = fold;
    bApi.matchText = (actual, expected, exact = true) => matchText(actual, expected, exact, true);

    const extractBrowserItems = source => {
      if (typeof source === 'string') {
        const snap = bApi.read({ tab_id: source, operation: 'snapshot', include_text: false });
        return snap?.items ?? [];
      }
      const obs = source && source.observation ? source.observation : source;
      if (!obs) return [];
      if (isArray(obs.items)) return obs.items;
      if (isArray(obs.added) || isArray(obs.changed)) return arrConcat(obs.added ?? [], obs.changed ?? []);
      return [];
    };

    bApi.find = (source, filter = {}) => {
      const items = extractBrowserItems(source);
      const exact = filter.exact ?? true;
      const wantRole = normBrowserRole(filter.role);
      const wantName = filter.name;
      const filterCore = (useFold) => arrFilter(items, item => {
        if (wantRole !== undefined && item.role !== wantRole && item.role !== filter.role) return false;
        if (filter.disabled !== undefined && Boolean(item.disabled === true) !== Boolean(filter.disabled)) return false;
        if (filter.enabled !== undefined && Boolean(item.disabled !== true) !== Boolean(filter.enabled)) return false;
        if (filter.occluded !== undefined && Boolean(item.occluded === true) !== Boolean(filter.occluded)) return false;
        if (filter.checked !== undefined && Boolean(item.checked) !== Boolean(filter.checked)) return false;
        if (filter.value !== undefined && !matchText(item.value, filter.value, exact, exact)) return false;
        if (wantName !== undefined) {
          const nm = String(item.name ?? '');
          if (exact) {
            if (useFold) return fold(nm) === fold(wantName);
            return nm === wantName;
          }
          if (!useFold) return strIncludes(strLower(nm), strLower(String(wantName)));
          return strIncludes(fold(nm), fold(wantName));
        }
        return true;
      });
      const direct = filterCore(false);
      if (direct.length > 0 || wantName === undefined) return direct;
      return filterCore(true);
    };

    bApi.all = (source, filter = {}) => bApi.find(source, assign({ exact: false }, filter));

    bApi.one = (source, filter) => {
      const matches = filter ? bApi.find(source, filter) : extractBrowserItems(source);
      if (matches.length !== 1) {
        const preview = arrMap(arrSlice(matches, 0, 4), m => '[' + m.role + '] "' + (m.name ?? '') + '" (' + m.ref + ')').join(', ');
        throw new Error('browser.one() requires exactly one matching candidate (found ' + matches.length + (preview ? ': ' + preview : '') + ').');
      }
      return matches[0];
    };

    const toBrowserTarget = target => {
      if (typeof target === 'string') {
        if (reTest(BROWSER_REF_RE, target)) return { ref: target };
        const first = target[0];
        if (first === '#' || first === '.' || first === '[') return { locator: { selector: target } };
        return { locator: { text: target, exact: false } };
      }
      if (target && typeof target === 'object') {
        if (typeof target.ref === 'string') return { ref: target.ref };
        return { locator: target };
      }
      throw new Error('Expected a browser ref (b1..), item, selector, text, or locator object.');
    };

    bApi.click = (tab_id, target, opts = {}) => bApi.act(assign({ tab_id, action: 'click' }, toBrowserTarget(target), opts));
    bApi.fill = (tab_id, target, text, opts = {}) => bApi.act(assign({ tab_id, action: 'fill', text: String(text) }, toBrowserTarget(target), opts));
    bApi.paste = (tab_id, target, text, opts = {}) => bApi.act(assign({ tab_id, action: 'paste', text: String(text) }, toBrowserTarget(target), opts));
    bApi.selectText = (tab_id, target, text, opts = {}) => bApi.act(assign({ tab_id, action: 'select_text', text: String(text) }, toBrowserTarget(target), opts));
    bApi.clear = (tab_id, target, opts = {}) => bApi.act(assign({ tab_id, action: 'clear' }, toBrowserTarget(target), opts));
    bApi.type = (tab_id, target, text, opts = {}) => bApi.act(assign({ tab_id, action: 'type', text: String(text) }, toBrowserTarget(target), opts));
    bApi.press = (tab_id, targetOrKey, maybeKey, opts = {}) => {
      if (maybeKey === undefined) return bApi.act({ tab_id, action: 'press', locator: { selector: 'body' }, key: String(targetOrKey) });
      return bApi.act(assign({ tab_id, action: 'press', key: String(maybeKey) }, toBrowserTarget(targetOrKey), opts));
    };
    bApi.select = (tab_id, target, option, opts = {}) => bApi.act(assign({ tab_id, action: 'select_option', option: String(option) }, toBrowserTarget(target), opts));
    bApi.tree = (tab_id, opts = {}) => bApi.read(assign({ tab_id: String(tab_id), operation: 'snapshot', format: 'tree', include_text: false }, opts));
    bApi.ocr = (tab_id, opts = {}) => bApi.read(assign({ tab_id: String(tab_id), operation: 'ocr' }, opts));
    bApi.clickOcr = (tab_id, text, opts = {}) => bApi.act(assign({ tab_id: String(tab_id), action: 'click_ocr', text: String(text) }, opts));
    bApi.clickText = bApi.clickOcr;
    bApi.fillForm = (tab_id, fieldsMap, opts = {}) => {
      const snap = bApi.read({ tab_id: String(tab_id), operation: 'snapshot', include_text: false });
      const entries = Object.entries(fieldsMap ?? {});
      const filled = [];
      for (let i = 0; i < entries.length; i++) {
        const [label, val] = entries[i];
        const matches = bApi.all(snap, { role: 'textbox', name: label, enabled: true });
        if (matches.length === 0) throw new Error('browser.fillForm() found no textbox matching "' + label + '".');
        bApi.fill(tab_id, matches[0], val, opts);
        filled.push({ name: matches[0].name, ref: matches[0].ref });
      }
      return { count: filled.length, fields: filled };
    };
    bApi.bindTab = (tabIdOrObj, meta = null) => {
      const id = typeof tabIdOrObj === 'string' ? tabIdOrObj : tabIdOrObj?.tab_id ?? tabIdOrObj?.id;
      if (!id) throw new Error('bindTab() requires a tab_id string or tab info object.');
      if (!globalThis.state.__tabs) globalThis.state.__tabs = Object.create(null);
      globalThis.state.__tabs[id] = { id };
      const tab = Object.create(null);
      tab.id = id;
      tab.tab_id = id;
      tab.info = meta ?? (typeof tabIdOrObj === 'object' ? tabIdOrObj : null);
      tab.snapshot = (o = {}) => bApi.read(assign({ tab_id: id, operation: 'snapshot', include_text: false }, o));
      tab.tree = (o = {}) => bApi.tree(id, o);
      tab.text = (o = {}) => bApi.read(assign({ tab_id: id, operation: 'text' }, o));
      tab.ocr = (o = {}) => bApi.ocr(id, o);
      tab.all = (filter = {}, snap = null) => bApi.all(snap ?? id, filter);
      tab.one = (filter, snap = null) => bApi.one(snap ?? id, filter);
      tab.click = (target, o = {}) => bApi.click(id, target, o);
      tab.clickOcr = (text, o = {}) => bApi.clickOcr(id, text, o);
      tab.clickText = tab.clickOcr;
      tab.fill = (target, text, o = {}) => bApi.fill(id, target, text, o);
      tab.paste = (target, text, o = {}) => bApi.paste(id, target, text, o);
      tab.selectText = (target, text, o = {}) => bApi.selectText(id, target, text, o);
      tab.clear = (target, o = {}) => bApi.clear(id, target, o);
      tab.type = (target, text, o = {}) => bApi.type(id, target, text, o);
      tab.press = (targetOrKey, maybeKey, o = {}) => bApi.press(id, targetOrKey, maybeKey, o);
      tab.select = (target, option, o = {}) => bApi.select(id, target, option, o);
      tab.scroll = (direction = 'down', pixels = 600, target = null) => bApi.act(assign({ tab_id: id, action: 'scroll', direction, pixels }, target ? toBrowserTarget(target) : {}));
      tab.wait = spec => bApi.wait(assign({ tab_id: id }, spec));
      tab.goto = (url, o = {}) => bApi.tabs(assign({ operation: 'navigate', tab_id: id, url: String(url) }, o));
      tab.markDeliverable = (keepOpen = true) => bApi.tabs({ operation: 'mark_deliverable', tab_id: id, keep_open: Boolean(keepOpen) });
      tab.close = () => bApi.tabs({ operation: 'close', tab_id: id });
      return freeze(tab);
    };
    bApi.openTab = (url = 'about:blank', opts = {}) => {
      const created = bApi.tabs(assign({ operation: 'new', url: String(url) }, opts));
      return bApi.bindTab(created.tab_id, created);
    };
    bApi.emit = api.emit;
    globalThis.browser = freeze(bApi);
    delete globalThis.__desktopCall;
    return code => {
      const fn = compile('"use strict";\\n' + code);
      const value = fn.call(undefined);
      if (value && typeof value.then === 'function') throw new Error('Use synchronous workflow JavaScript; desktop calls already suspend for native I/O.');
      const encoded = stringify(value);
      return encoded === undefined ? 'null' : encoded;
    };
  })()
`);
const runner = vm.unwrapResult(bootstrap);
let running = false;
parentPort.on('message', async message => {
  if (message.type === 'reply') { const resolve = replies.get(message.id); replies.delete(message.id); resolve?.(message.reply); return; }
  if (message.type !== 'run' || running) return;
  running = true; deadline = Date.now() + message.timeout_ms;
  try {
    // The guest has no Node objects, filesystem, network, module loader or host eval.
    // Desktop methods suspend through Asyncify; scripts compile safely via captured Function.
    const runKey = '__agyRun_' + Math.random().toString(36).slice(2);
    const codeKey = '__agyCode_' + Math.random().toString(36).slice(2);
    const codeVal = vm.newString(message.code);
    vm.setProp(vm.global, runKey, runner);
    vm.setProp(vm.global, codeKey, codeVal);
    codeVal.dispose();
    const evaluated = await vm.evalCodeAsync(`(() => { const r = globalThis.${runKey}, c = globalThis.${codeKey}; delete globalThis.${runKey}; delete globalThis.${codeKey}; return r(c); })()`, 'desktop-workflow.js');
    const value = vm.unwrapResult(evaluated);
    try {
      const encoded = vm.typeof(value) === 'undefined' ? 'null' : vm.getString(value);
      if (encoded.length > 16000) throw new Error('Return value exceeds 16000 characters. Select the fields needed for the next decision.');
      parentPort.postMessage({ type: 'done', ok: true, value: JSON.parse(encoded) });
    } finally { value.dispose(); }
  } catch (error) {
    parentPort.postMessage({ type: 'done', ok: false, error: { code: Date.now() >= deadline ? 'RUNTIME_TIMEOUT' : 'SCRIPT_ERROR', message: String(error?.message ?? error).slice(0, 1000) } });
  } finally { deadline = Infinity; running = false; }
});
parentPort.postMessage({ type: 'ready' });
