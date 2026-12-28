/// Embedded QuickJS guest bootstrap for QuickJS workflow sessions
/// (`globalThis.state`, `globalThis.desktop`, `globalThis.browser`, stateful `bindApp` &
/// `bindTab`/`openTab` handles, Vietnamese diacritic folding, ranked selection, and
/// tamper-proof intrinsic capture against guest `Object.prototype` / `JSON.stringify` overrides).
pub const BOOTSTRAP_JS: &str = r#"
  globalThis.state = Object.create(null);
  (() => {
    const stringify = JSON.stringify, parse = JSON.parse, compile = Function;
    const isArray = Array.isArray, assign = Object.assign, freeze = Object.freeze;
    const objCreate = Object.create, objEntries = Object.entries, defineProp = Object.defineProperty;
    const hasOwn = Function.prototype.call.bind(Object.prototype.hasOwnProperty);
    const ErrorCtor = Error, StringCtor = String, BooleanCtor = Boolean;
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
    const arrJoin = Function.prototype.call.bind(Array.prototype.join);

    // Shield Object.prototype.toJSON and Array.prototype.toJSON from prototype poisoning
    // while still allowing individual plain objects to define an own `toJSON` property.
    const installToJsonShield = proto => {
      defineProp(proto, 'toJSON', {
        get() { return undefined; },
        set(fn) {
          if (this !== Object.prototype && this !== Array.prototype && this != null && (typeof this === 'object' || typeof this === 'function')) {
            defineProp(this, 'toJSON', { value: fn, writable: true, enumerable: true, configurable: true });
          }
        },
        enumerable: false,
        configurable: false
      });
    };
    installToJsonShield(Object.prototype);
    installToJsonShield(Array.prototype);

    const bag = (...sources) => assign(objCreate(null), ...sources);
    const own = (obj, key) => (obj != null && typeof obj === 'object' && hasOwn(obj, key)) ? obj[key] : undefined;

    const DIACRITICS_RE = /[\u0300-\u036f]/g;
    const D_STROKE_RE = /[\u0110\u0111]/g;
    const WS_RE = /\s+/g;
    const BROWSER_REF_RE = /^b\d+$/;
    const DESKTOP_REF_RE = /^@/;
    const WINDOW_ID_RE = /^w-/;

    const fold = value => {
      if (value === undefined || value === null) return '';
      const raw = StringCtor(value);
      if (!raw) return '';
      const nfd = strNormalize(raw, 'NFD');
      const stripped = strReplace(strReplace(nfd, DIACRITICS_RE, ''), D_STROKE_RE, 'd');
      return strTrim(strReplace(strLower(stripped), WS_RE, ' '));
    };

    const matchText = (actual, expected, exact = false, caseSensitiveExact = false) => {
      if (expected === undefined || expected === null) return true;
      const a = StringCtor(actual ?? ''), e = StringCtor(expected);
      if (exact) return caseSensitiveExact ? a === e : strLower(a) === strLower(e);
      if (strIncludes(strLower(a), strLower(e))) return true;
      const fe = fold(e);
      return fe.length === 0 ? true : strIncludes(fold(a), fe);
    };

    const normDesktopRole = role => {
      if (!role) return undefined;
      const r = strTrim(strLower(StringCtor(role)));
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
      const r = strTrim(strLower(StringCtor(role)));
      if (r === 'edit' || r === 'input' || r === 'textarea' || r === 'textfield') return 'textbox';
      if (r === 'hyperlink') return 'link';
      if (r === 'dropdown' || r === 'select' || r === 'combo_box') return 'combobox';
      if (r === 'radiobutton' || r === 'radio_button') return 'radio';
      if (r === 'check_box') return 'checkbox';
      return r;
    };

    const invoke = __desktopCall;
    const call = (method, args = {}) => {
      const encodedArgs = stringify(args);
      const response = parse(invoke(method, encodedArgs === undefined ? 'null' : encodedArgs));
      if (!response.ok) {
        const error = new ErrorCtor(response.error.message);
        error.code = response.error.code;
        if (response.error.details !== undefined) error.details = response.error.details;
        throw error;
      }
      return response.data;
    };

    const unwrapDesktopItems = source => {
      const obs = source && own(source, 'observation') ? source.observation : source;
      return obs && isArray(own(obs, 'items')) ? { obs, items: obs.items } : null;
    };

    const api = objCreate(null);
    for (const method of ['windows','observe','find','act','query','system','capture','read']) {
      api[method] = args => call(method, args);
    }
    api.fold = fold;
    api.matchText = (actual, expected, exact = false) => matchText(actual, expected, exact, false);

    api.all = (source, filter = {}) => {
      const f = bag(filter);
      const unwrapped = unwrapDesktopItems(source);
      if (!unwrapped) {
        const res = api.find(bag(source, f));
        return res && isArray(res.items) ? res.items : [];
      }
      const exact = f.exact ?? false;
      const wantRole = normDesktopRole(f.role);
      const wantName = f.name;
      const foldedWant = wantName !== undefined ? fold(wantName) : '';
      const matched = arrFilter(unwrapped.items, item => {
        if (wantRole !== undefined && item.role !== wantRole) return false;
        if (wantName !== undefined && !matchText(item.name, wantName, exact, false)) return false;
        if (f.value !== undefined && !matchText(item.value, f.value, exact, false)) return false;
        if (f.context !== undefined && !matchText(item.context, f.context, false, false)) return false;
        if (f.enabled !== undefined && BooleanCtor(item.enabled !== false) !== BooleanCtor(f.enabled)) return false;
        if (f.offscreen !== undefined && BooleanCtor(item.offscreen === true) !== BooleanCtor(f.offscreen)) return false;
        return true;
      });
      const scored = arrMap(matched, (item, idx) => {
        let score = (item.offscreen ? 0 : 1000) + (item.enabled === false ? 0 : 500);
        if (wantName !== undefined) {
          const nm = StringCtor(item.name ?? '');
          if (strLower(nm) === strLower(StringCtor(wantName))) score += 120;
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
          const found = api.find(bag(source));
          if (!found || found.complete !== true || found.items?.length !== 1) throw new ErrorCtor('one() requires exactly one candidate in a complete search. Narrow the scope.');
          return found.items[0];
        }
        if (!source || source.complete !== true || source.items?.length !== 1) throw new ErrorCtor('one() requires exactly one candidate in a complete search. Narrow the scope.');
        return source.items[0];
      }
      const unwrapped = unwrapDesktopItems(source);
      if (!unwrapped || unwrapped.obs.complete !== true) throw new ErrorCtor('one(source, filter) requires a complete observation.');
      const matches = api.all(unwrapped.obs, bag({ exact: true }, filter));
      if (matches.length !== 1) {
        const preview = arrJoin(arrMap(arrSlice(matches, 0, 3), m => '[' + m.role + '] "' + (m.name ?? '') + '"'), ', ');
        throw new ErrorCtor('one() matched ' + matches.length + ' candidates' + (preview ? ': ' + preview : '') + '. Narrow the filter.');
      }
      return matches[0];
    };

    api.best = (source, filter = {}) => {
      const matches = api.all(source, bag({ exact: false, enabled: true, offscreen: false }, filter));
      if (matches.length === 0) throw new ErrorCtor('best() found no enabled on-screen candidate.');
      return matches[0];
    };

    const toDesktopRef = target => {
      if (typeof target === 'string' && reTest(DESKTOP_REF_RE, target)) return target;
      if (target && typeof target === 'object' && typeof own(target, 'ref') === 'string') return target.ref;
      throw new ErrorCtor('Expected a guarded @ref or UI item object.');
    };

    api.click = (target, opts = {}) => api.act(bag({ action: 'click', ref: toDesktopRef(target) }, opts));
    api.doubleClick = (target, opts = {}) => api.act(bag({ action: 'double_click', ref: toDesktopRef(target) }, opts));
    api.rightClick = (target, opts = {}) => api.act(bag({ action: 'right_click', ref: toDesktopRef(target) }, opts));
    api.fill = (target, text, opts = {}) => {
      const ref = toDesktopRef(target);
      const clean = bag(opts);
      const verify = clean.verify !== false;
      delete clean.verify;
      const expect = clean.expect ?? (verify ? { property: 'value', equals: StringCtor(text) } : undefined);
      return api.act(bag({ action: 'set_value', ref, text: StringCtor(text) }, expect ? { expect } : {}, clean));
    };
    api.type = (targetOrWindow, text, opts = {}) => {
      const clean = bag(opts);
      const autoFocus = clean.focus === true;
      delete clean.focus;
      if (typeof targetOrWindow === 'string' && reTest(WINDOW_ID_RE, targetOrWindow)) {
        return api.act(bag({ action: 'type_text', window_id: targetOrWindow, text: StringCtor(text) }, clean));
      }
      const ref = toDesktopRef(targetOrWindow);
      if (autoFocus) api.act({ action: 'focus', ref });
      return api.act(bag({ action: 'type_text', ref, text: StringCtor(text) }, clean));
    };
    api.press = (targetOrWindow, key, opts = {}) => {
      if (typeof targetOrWindow === 'string' && reTest(WINDOW_ID_RE, targetOrWindow)) {
        return api.act(bag({ action: 'press_key', window_id: targetOrWindow, key: StringCtor(key) }, opts));
      }
      return api.act(bag({ action: 'press_key', ref: toDesktopRef(targetOrWindow), key: StringCtor(key) }, opts));
    };
    api.paste = (targetOrWindow, text, opts = {}) => {
      if (typeof targetOrWindow === 'string' && reTest(WINDOW_ID_RE, targetOrWindow)) {
        return api.act(bag({ action: 'paste', window_id: targetOrWindow, text: StringCtor(text) }, opts));
      }
      return api.act(bag({ action: 'paste', ref: toDesktopRef(targetOrWindow), text: StringCtor(text) }, opts));
    };
    api.selectText = (target, text, opts = {}) => api.act(bag({ action: 'select_text', ref: toDesktopRef(target), text: StringCtor(text) }, opts));
    api.tree = (windowOrOpts, opts = {}) => {
      const base = typeof windowOrOpts === 'string'
        ? (reTest(DESKTOP_REF_RE, windowOrOpts) ? { root_ref: windowOrOpts } : { window_id: windowOrOpts })
        : bag(windowOrOpts);
      return api.observe(bag({ format: 'tree' }, base, opts));
    };
    api.waitFor = spec => {
      const s = bag(spec);
      if (s.query !== undefined) return api.query(bag({ operation: 'window_wait' }, s));
      if (s.text !== undefined && s.ref === undefined) return api.query(bag({ operation: s.source === 'ocr' ? 'ocr_wait' : 'text_wait' }, s));
      return api.query(bag({ operation: 'wait' }, s));
    };
    api.ocr = (windowOrOpts, opts = {}) => {
      const base = typeof windowOrOpts === 'string'
        ? (reTest(DESKTOP_REF_RE, windowOrOpts) ? { root_ref: windowOrOpts } : { window_id: windowOrOpts })
        : bag(windowOrOpts);
      return api.read(bag({ operation: 'ocr' }, base, opts));
    };
    api.clickOcr = (window_id, text, opts = {}) => api.act(bag({ action: 'click_ocr', window_id: StringCtor(window_id), text: StringCtor(text) }, opts));
    api.clickText = api.clickOcr;
    api.snap = (window_id, side = 'left', opts = {}) => {
      const s = strTrim(strLower(StringCtor(side)));
      const operation = s === 'center' ? 'center_window' : s === 'right' ? 'snap_right' : 'snap_left';
      return api.system(bag({ operation, window_id: StringCtor(window_id) }, opts));
    };
    api.fillForm = (sourceOrWindowId, fieldsMap, opts = {}) => {
      const snap = typeof sourceOrWindowId === 'string'
        ? api.observe({ window_id: sourceOrWindowId, depth: 8, limit: 80 })
        : sourceOrWindowId;
      const entries = objEntries(fieldsMap ?? objCreate(null));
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
      const o = bag(opts);
      let winId = null, meta = null;
      if (typeof queryOrWindowId === 'string' && reTest(WINDOW_ID_RE, queryOrWindowId)) {
        winId = queryOrWindowId;
      } else if (queryOrWindowId && typeof queryOrWindowId === 'object' && typeof own(queryOrWindowId, 'id') === 'string') {
        winId = queryOrWindowId.id;
        meta = queryOrWindowId;
      } else {
        const q = StringCtor(queryOrWindowId ?? '');
        if (o.wait_ms && o.wait_ms > 0) {
          const waited = api.query({ operation: 'window_wait', query: q, timeout_ms: o.wait_ms });
          if (waited?.window?.id) { winId = waited.window.id; meta = waited.window; }
        }
        if (!winId) {
          const list = api.windows({ query: q, limit: 20 });
          const wins = list?.windows ?? [];
          if (wins.length === 0) throw new ErrorCtor('bindApp() found no visible window matching "' + q + '".');
          const fg = arrFilter(wins, w => w.foreground === true);
          meta = fg.length === 1 ? fg[0] : wins[0];
          winId = meta.id;
        }
      }
      if (!globalThis.state || typeof globalThis.state !== 'object') globalThis.state = objCreate(null);
      if (!globalThis.state.__apps) globalThis.state.__apps = objCreate(null);
      const slot = globalThis.state.__apps[winId] ?? (globalThis.state.__apps[winId] = { id: winId, lastSnapshot: null });
      const resolveAppTarget = (target, defaultRole) => {
        if (typeof target === 'string' && reTest(DESKTOP_REF_RE, target)) return target;
        if (target && typeof target === 'object' && typeof own(target, 'ref') === 'string') return target.ref;
        const filter = typeof target === 'string'
          ? (defaultRole ? { role: defaultRole, name: target } : { name: target })
          : bag(target);
        return api.best(api.observe({ window_id: winId, depth: filter.depth ?? 6, limit: 60 }), filter).ref;
      };
      const handle = objCreate(null);
      handle.id = winId;
      handle.window_id = winId;
      handle.info = meta;
      handle.observe = (obsOpts = {}) => {
        const clean = bag(obsOpts);
        const useDiff = clean.diff === true;
        delete clean.diff;
        const res = api.observe(bag({ window_id: winId }, useDiff && slot.lastSnapshot ? { since: slot.lastSnapshot } : {}, clean));
        if (res?.snapshot) slot.lastSnapshot = res.snapshot;
        return res;
      };
      handle.tree = (obsOpts = {}) => handle.observe(bag({ format: 'tree' }, obsOpts));
      handle.find = (filter = {}) => api.find(bag({ window_id: winId }, filter));
      handle.all = (filter = {}, snap = null) => {
        const f = bag(filter);
        return api.all(snap ?? handle.observe({ depth: f.depth ?? 6, limit: 60 }), f);
      };
      handle.one = filter => api.one(bag({ window_id: winId }, filter));
      handle.best = (filter = {}) => {
        const f = bag(filter);
        return api.best(handle.observe({ depth: f.depth ?? 6, limit: 60 }), f);
      };
      handle.ocr = (ocrOpts = {}) => api.ocr(winId, ocrOpts);
      handle.click = (target, actOpts = {}) => api.click(resolveAppTarget(target), actOpts);
      handle.clickOcr = (text, actOpts = {}) => api.clickOcr(winId, text, actOpts);
      handle.clickText = handle.clickOcr;
      handle.fill = (target, text, actOpts = {}) => api.fill(resolveAppTarget(target, 'edit'), text, actOpts);
      handle.paste = (targetOrNull, text, actOpts = {}) => targetOrNull ? api.paste(resolveAppTarget(targetOrNull, 'edit'), text, actOpts) : api.paste(winId, text, actOpts);
      handle.selectText = (target, text, actOpts = {}) => api.selectText(resolveAppTarget(target), text, actOpts);
      handle.type = (targetOrNull, text, actOpts = {}) => targetOrNull ? api.type(resolveAppTarget(targetOrNull, 'edit'), text, actOpts) : api.type(winId, text, actOpts);
      handle.press = (key, targetOrOpts = null, maybeOpts = {}) => {
        if (!targetOrOpts || (typeof targetOrOpts === 'object' && !own(targetOrOpts, 'ref') && !own(targetOrOpts, 'role') && !own(targetOrOpts, 'name'))) {
          return api.press(winId, key, targetOrOpts ?? {});
        }
        return api.press(resolveAppTarget(targetOrOpts), key, maybeOpts);
      };
      handle.scroll = (target, direction = 'down', actOpts = {}) => api.act(bag({ action: 'scroll', ref: resolveAppTarget(target), direction }, actOpts));
      handle.waitFor = spec => api.waitFor(bag({ window_id: winId }, spec));
      handle.sleep = ms => api.sleep(ms);
      handle.snap = (side = 'left', sysOpts = {}) => api.snap(winId, side, sysOpts);
      handle.focus = () => api.act({ action: 'focus_window', window_id: winId });
      return freeze(handle);
    };
    api.sleep = (ms = 250) => {
      const n = Number(ms);
      if (!Number.isFinite(n) || n < 0) throw new ErrorCtor('sleep(ms) requires a non-negative number (0..15000).');
      return call('sleep', { ms: Math.round(n) });
    };
    api.emit = value => call('emit', { value });
    globalThis.desktop = freeze(api);

    const bApi = objCreate(null);
    for (const method of ['session','tabs','read','act','wait','capture','dialog']) {
      bApi[method] = args => call('browser:' + method, args);
    }
    bApi.fold = fold;
    bApi.matchText = (actual, expected, exact = true) => matchText(actual, expected, exact, true);

    const extractBrowserItems = source => {
      if (typeof source === 'string') {
        const snap = bApi.read({ tab_id: source, operation: 'snapshot', include_text: false });
        return snap?.items ?? [];
      }
      const obs = source && own(source, 'observation') ? source.observation : source;
      if (!obs) return [];
      if (isArray(own(obs, 'items'))) return obs.items;
      if (isArray(own(obs, 'added')) || isArray(own(obs, 'changed'))) return arrConcat(own(obs, 'added') ?? [], own(obs, 'changed') ?? []);
      return [];
    };

    bApi.find = (source, filter = {}) => {
      const f = bag(filter);
      const items = extractBrowserItems(source);
      const exact = f.exact ?? true;
      const wantRole = normBrowserRole(f.role);
      const wantName = f.name;
      const filterCore = useFold => arrFilter(items, item => {
        if (wantRole !== undefined && item.role !== wantRole && item.role !== f.role) return false;
        if (f.disabled !== undefined && BooleanCtor(item.disabled === true) !== BooleanCtor(f.disabled)) return false;
        if (f.enabled !== undefined && BooleanCtor(item.disabled !== true) !== BooleanCtor(f.enabled)) return false;
        if (f.occluded !== undefined && BooleanCtor(item.occluded === true) !== BooleanCtor(f.occluded)) return false;
        if (f.checked !== undefined && BooleanCtor(item.checked) !== BooleanCtor(f.checked)) return false;
        if (f.value !== undefined && !matchText(item.value, f.value, exact, exact)) return false;
        if (wantName !== undefined) {
          const nm = StringCtor(item.name ?? '');
          if (exact) {
            if (useFold) return fold(nm) === fold(wantName);
            return nm === wantName;
          }
          if (!useFold) return strIncludes(strLower(nm), strLower(StringCtor(wantName)));
          return strIncludes(fold(nm), fold(wantName));
        }
        return true;
      });
      const direct = filterCore(false);
      if (direct.length > 0 || wantName === undefined) return direct;
      return filterCore(true);
    };

    bApi.all = (source, filter = {}) => bApi.find(source, bag({ exact: false }, filter));

    bApi.one = (source, filter) => {
      const matches = filter ? bApi.find(source, filter) : extractBrowserItems(source);
      if (matches.length !== 1) {
        const preview = arrJoin(arrMap(arrSlice(matches, 0, 4), m => '[' + m.role + '] "' + (m.name ?? '') + '" (' + m.ref + ')'), ', ');
        throw new ErrorCtor('browser.one() requires exactly one matching candidate (found ' + matches.length + (preview ? ': ' + preview : '') + ').');
      }
      return matches[0];
    };

    bApi.best = (source, filter = {}) => {
      const matches = bApi.all(source, bag({ exact: false, enabled: true, occluded: false }, filter));
      if (matches.length === 0) throw new ErrorCtor('browser.best() found no enabled visible candidate.');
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
        if (typeof own(target, 'ref') === 'string') return { ref: target.ref };
        return { locator: bag(target) };
      }
      throw new ErrorCtor('Expected a browser ref (b1..), item, selector, text, or locator object.');
    };

    bApi.click = (tab_id, target, opts = {}) => bApi.act(bag({ tab_id, action: 'click' }, toBrowserTarget(target), opts));
    bApi.fill = (tab_id, target, text, opts = {}) => bApi.act(bag({ tab_id, action: 'fill', text: StringCtor(text) }, toBrowserTarget(target), opts));
    bApi.paste = (tab_id, target, text, opts = {}) => bApi.act(bag({ tab_id, action: 'paste', text: StringCtor(text) }, toBrowserTarget(target), opts));
    bApi.selectText = (tab_id, target, text, opts = {}) => bApi.act(bag({ tab_id, action: 'select_text', text: StringCtor(text) }, toBrowserTarget(target), opts));
    bApi.clear = (tab_id, target, opts = {}) => bApi.act(bag({ tab_id, action: 'clear' }, toBrowserTarget(target), opts));
    bApi.type = (tab_id, target, text, opts = {}) => bApi.act(bag({ tab_id, action: 'type', text: StringCtor(text) }, toBrowserTarget(target), opts));
    bApi.press = (tab_id, targetOrKey, maybeKey, opts = {}) => {
      if (maybeKey === undefined) return bApi.act({ tab_id, action: 'press', locator: { selector: 'body' }, key: StringCtor(targetOrKey) });
      return bApi.act(bag({ tab_id, action: 'press', key: StringCtor(maybeKey) }, toBrowserTarget(targetOrKey), opts));
    };
    bApi.select = (tab_id, target, option, opts = {}) => bApi.act(bag({ tab_id, action: 'select_option', option: StringCtor(option) }, toBrowserTarget(target), opts));
    bApi.tree = (tab_id, opts = {}) => bApi.read(bag({ tab_id: StringCtor(tab_id), operation: 'snapshot', format: 'tree', include_text: false }, opts));
    bApi.ocr = (tab_id, opts = {}) => bApi.read(bag({ tab_id: StringCtor(tab_id), operation: 'ocr' }, opts));
    bApi.clickOcr = (tab_id, text, opts = {}) => bApi.act(bag({ tab_id: StringCtor(tab_id), action: 'click_ocr', text: StringCtor(text) }, opts));
    bApi.clickText = bApi.clickOcr;
    bApi.fillForm = (tab_id, fieldsMap, opts = {}) => {
      const snap = bApi.read({ tab_id: StringCtor(tab_id), operation: 'snapshot', include_text: false });
      const entries = objEntries(fieldsMap ?? objCreate(null));
      const filled = [];
      for (let i = 0; i < entries.length; i++) {
        const [label, val] = entries[i];
        const matches = bApi.all(snap, { role: 'textbox', name: label, enabled: true });
        if (matches.length === 0) throw new ErrorCtor('browser.fillForm() found no textbox matching "' + label + '".');
        bApi.fill(tab_id, matches[0], val, opts);
        filled.push({ name: matches[0].name, ref: matches[0].ref });
      }
      return { count: filled.length, fields: filled };
    };
    bApi.bindTab = (tabIdOrObj, meta = null) => {
      const id = typeof tabIdOrObj === 'string'
        ? tabIdOrObj
        : (tabIdOrObj && typeof tabIdOrObj === 'object' ? (own(tabIdOrObj, 'tab_id') ?? own(tabIdOrObj, 'id')) : undefined);
      if (!id) throw new ErrorCtor('bindTab() requires a tab_id string or tab info object.');
      if (!globalThis.state || typeof globalThis.state !== 'object') globalThis.state = objCreate(null);
      if (!globalThis.state.__tabs) globalThis.state.__tabs = objCreate(null);
      globalThis.state.__tabs[id] = { id };
      let latestMeta = meta ?? (typeof tabIdOrObj === 'object' ? tabIdOrObj : null);
      const syncMeta = res => {
        if (res && typeof res === 'object') {
          const nextUrl = own(res, 'url');
          const nextTitle = own(res, 'title');
          if (typeof nextUrl === 'string' || typeof nextTitle === 'string') {
            latestMeta = bag(
              latestMeta ?? {},
              typeof nextUrl === 'string' ? { url: nextUrl } : {},
              typeof nextTitle === 'string' ? { title: nextTitle } : {}
            );
          }
        }
        return res;
      };
      const tab = objCreate(null);
      tab.id = id;
      tab.tab_id = id;
      tab.info = latestMeta;
      tab.url = () => (latestMeta && typeof latestMeta.url === 'string' ? latestMeta.url : null);
      tab.title = () => (latestMeta && typeof latestMeta.title === 'string' ? latestMeta.title : null);
      tab.snapshot = (o = {}) => syncMeta(bApi.read(bag({ tab_id: id, operation: 'snapshot', include_text: false }, o)));
      tab.tree = (o = {}) => syncMeta(bApi.tree(id, o));
      tab.live = (o = {}) => bApi.read(bag(o, { tab_id: id, operation: 'live' }));
      tab.text = (o = {}) => syncMeta(bApi.read(bag({ tab_id: id, operation: 'text' }, o)));
      tab.ocr = (o = {}) => bApi.ocr(id, o);
      tab.all = (filter = {}, snap = null) => bApi.all(snap ?? id, filter);
      tab.one = (filter, snap = null) => bApi.one(snap ?? id, filter);
      tab.best = (filter = {}, snap = null) => bApi.best(snap ?? id, filter);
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
      tab.scroll = (direction = 'down', pixels = 600, target = null) => bApi.act(bag({ tab_id: id, action: 'scroll', direction, pixels }, target ? toBrowserTarget(target) : {}));
      // Bound work and output separately. Treat page lines only as data.
      tab.collect = (o = {}) => {
        const scrolls = own(o,'scrolls') ?? 0, cap = own(o,'max_chars') ?? 1800;
        if (!(Number.isInteger(scrolls) && scrolls >= 0 && scrolls <= 6 &&
              Number.isInteger(cap) && cap >= 100 && cap <= 12000))
          throw new ErrorCtor('collect requires scrolls 0..6 and max_chars 100..12000.');
        const query = fold(own(o,'contains') ?? '');
        const seen = objCreate(null), result = [];
        const scope = { max_chars: 12000, tail: scrolls > 0 };
        let sample = tab.live(scope), size = 0, clipped = false, done = 0;
        for (;;) {
          clipped = clipped || sample.truncated === true;
          const lines = sample.kind === 'full' ? sample.text.split('\n') : (sample.lines ?? []);
          for (const line of lines) {
            if (!line || seen[line] || (query && !strIncludes(fold(line),query))) continue;
            seen[line] = true;
            const left = cap-size-(result.length ? 1 : 0);
            if (left < line.length) {
              if (left > 0) result.push(strReplace(line.slice(0,left),/[\uD800-\uDBFF]$/,''));
              return {text:arrJoin(result,'\n'), truncated:true, scrolls:done};
            }
            size = cap-left+line.length;
            result.push(line);
          }
          if (done >= scrolls || size >= cap || sample.reset) break;
          tab.scroll('down',650);
          done++;
          sample = tab.live(bag(scope,{after:sample.revision,wait_ms:own(o,'wait_ms') ?? 280}));
        }
        return {text:arrJoin(result,'\n'), truncated:clipped || size >= cap, scrolls:done};
      };
      tab.wait = spec => bApi.wait(bag({ tab_id: id }, spec));
      tab.sleep = ms => api.sleep(ms);
      tab.goto = (url, o = {}) => syncMeta(bApi.tabs(bag({ operation: 'navigate', tab_id: id, url: StringCtor(url) }, o)));
      tab.markDeliverable = (keepOpen = true) => bApi.tabs({ operation: 'mark_deliverable', tab_id: id, keep_open: BooleanCtor(keepOpen) });
      tab.close = () => bApi.tabs({ operation: 'close', tab_id: id });
      return freeze(tab);
    };
    bApi.openTab = (url = 'about:blank', opts = {}) => {
      const created = bApi.tabs(bag({ operation: 'new', url: StringCtor(url) }, opts));
      return bApi.bindTab(created.tab_id, created);
    };
    bApi.sleep = api.sleep;
    bApi.emit = api.emit;
    globalThis.browser = freeze(bApi);
    delete globalThis.__desktopCall;
    return code => {
      const fn = compile('"use strict";\n' + code);
      const value = fn.call(undefined);
      if (value && typeof value.then === 'function') {
        throw new ErrorCtor('Use synchronous workflow JavaScript; desktop calls already suspend for native I/O.');
      }
      const encoded = stringify(value);
      return encoded === undefined ? 'null' : encoded;
    };
  })()
"#;
