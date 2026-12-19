//! Fixed internal DOM inspection and manipulation JS snippets injected over CDP `Runtime.evaluate`
//! and `Runtime.callFunctionOn`. No user-supplied JavaScript is ever evaluated here, and no globals
//! are exported onto page `window` (except `__agyVisInstalled` inside the isolated `__agy_tab_scope` world).

pub const INTERACTIVE_SELECTOR: &str = r#"a[href],button,input:not([type=hidden]),textarea,select,output,[role]:not([role="presentation"]):not([role="none"]),[contenteditable]:not([contenteditable="false"]),summary,[onclick],[tabindex]:not([tabindex="-1"])"#;

pub const VISIBILITY_WORLD_NAME: &str = "__agy_tab_scope";

pub const VISIBILITY_HOOK_SOURCE: &str = r#"(() => { if (globalThis.__agyVisInstalled) return; globalThis.__agyVisInstalled = true; const push = () => { try { globalThis.__agyVis(document.visibilityState); } catch {} }; document.addEventListener('visibilitychange', push, { passive: true, capture: true }); window.addEventListener('pagehide', () => { try { globalThis.__agyVis('hidden'); } catch {} }, { passive: true }); window.addEventListener('pageshow', push, { passive: true }); push(); })()"#;

/// Called via `Runtime.callFunctionOn` with `this` bound to a DOM `Element`.
/// Native protocol helper.
pub const ELEMENT_INFO_FN: &str = r#"function() {
  const element = this;
  if (!element || !element.isConnected) return null;
  const tag = element.tagName.toLowerCase();
  const type = (element.getAttribute('type') ?? '').toLowerCase();
  const isEditable = !!element.isContentEditable && !['input', 'textarea', 'select', 'button', 'a', 'summary'].includes(tag);
  const explicitRole = element.getAttribute('role');
  const roleMap = {
    button: 'button',
    a: 'link',
    textarea: 'textbox',
    select: 'combobox',
    summary: 'button',
    output: 'status',
    input: type === 'checkbox' ? 'checkbox' : type === 'radio' ? 'radio' : ['button', 'submit', 'reset'].includes(type) ? 'button' : 'textbox'
  };
  const role = explicitRole || (isEditable ? 'textbox' : (roleMap[tag] ?? tag));
  const rootNode = element.getRootNode?.();
  const labelled = (element.getAttribute('aria-labelledby') ?? '')
    .split(/\s+/)
    .filter(Boolean)
    .map(id => (rootNode?.getElementById?.(id) ?? element.ownerDocument.getElementById(id))?.textContent ?? '')
    .join(' ')
    .trim();
  const contentNameRoles = ['button', 'link', 'tab', 'menuitem', 'menuitemcheckbox', 'menuitemradio', 'option', 'treeitem', 'switch'];
  const textLabel = !isEditable && (['button', 'a', 'summary'].includes(tag) || contentNameRoles.includes(role))
    ? (element.innerText ?? '').replace(/\s+/g, ' ').trim()
    : '';
  const inputBtnVal = (tag === 'input' && ['button', 'submit', 'reset'].includes(type)) ? String(element.value ?? '').trim() : '';
  const name = element.getAttribute('aria-label')
    || labelled
    || [...(element.labels ?? [])].map(label => label.innerText).join(' ').trim()
    || textLabel
    || inputBtnVal
    || element.getAttribute('placeholder')
    || element.getAttribute('aria-placeholder')
    || element.getAttribute('data-placeholder')
    || element.getAttribute('title')
    || '';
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
  const box = element.getBoundingClientRect();
  const style = getComputedStyle(element);
  const out = {
    tag,
    type,
    role,
    name: name.slice(0, 500),
    password,
    disabled: !!element.disabled || element.getAttribute('aria-disabled') === 'true',
    visible: box.width > 0 && box.height > 0 && style.visibility !== 'hidden' && style.display !== 'none' && Number(style.opacity) !== 0,
    href: element.closest('a[href]')?.href ?? null,
    bounds: {
      x: Math.round(box.x),
      y: Math.round(box.y),
      width: Math.round(box.width),
      height: Math.round(box.height)
    }
  };
  if (value !== undefined) out.value = value;
  if (isEditable) out.contenteditable = true;
  if (typeof element.checked === 'boolean') out.checked = element.checked;
  return out;
}"#;

/// Evaluates a structured locator (`role`+`name`, `test_id`, `text`, `selector`, or `body`)
/// across light DOM and open Shadow DOM, returning an Array of matching DOM `Element`s.
pub const LOCATOR_QUERY_FN: &str = r#"function(spec) {
  if (spec.mode === 'body') {
    const b = document.body || document.documentElement;
    return b ? [b] : [];
  }

  const allRoots = [document];
  const collectShadowRoots = root => {
    const start = root === document ? (document.documentElement || document) : root;
    const tw = document.createTreeWalker(start, 1);
    let cur = tw.nextNode();
    while (cur) {
      if (cur.shadowRoot) {
        allRoots.push(cur.shadowRoot);
        collectShadowRoots(cur.shadowRoot);
      }
      cur = tw.nextNode();
    }
  };
  if (document.documentElement) collectShadowRoots(document);

  if (spec.mode === 'selector') {
    const seen = new Set();
    const out = [];
    for (const r of allRoots) {
      let list;
      try { list = r.querySelectorAll(spec.selector); } catch { throw new Error('Invalid CSS selector: ' + spec.selector); }
      for (const el of list) {
        if (!seen.has(el)) { seen.add(el); out.push(el); }
      }
    }
    return out;
  }

  if (spec.mode === 'test_id') {
    const out = [];
    for (const r of allRoots) {
      const start = r === document ? (document.body || document.documentElement) : r;
      if (!start) continue;
      const tw = document.createTreeWalker(start, 1);
      let cur = r === document ? start : tw.nextNode();
      while (cur) {
        if (cur.nodeType === 1 && cur.getAttribute('data-testid') === spec.test_id) {
          out.push(cur);
        }
        cur = tw.nextNode();
      }
    }
    return out;
  }

  const computeRole = el => {
    const explicit = (el.getAttribute('role') ?? '').trim().split(/\s+/)[0];
    if (explicit && explicit !== 'presentation' && explicit !== 'none') return explicit.toLowerCase();
    const tag = el.tagName.toLowerCase();
    const type = (el.getAttribute('type') ?? '').toLowerCase();
    const isEditable = !!el.isContentEditable && !['input', 'textarea', 'select', 'button', 'a', 'summary'].includes(tag);
    if (isEditable) {
      const p = el.parentElement;
      if (p && (p.isContentEditable || (p.getAttribute('role') ?? '').toLowerCase() === 'textbox')) return '';
      return 'textbox';
    }
    if (tag === 'button' || tag === 'summary') return 'button';
    if (tag === 'a' && el.hasAttribute('href')) return 'link';
    if (tag === 'textarea') return 'textbox';
    if (tag === 'select') return (el.multiple || el.size > 1) ? 'listbox' : 'combobox';
    if (tag === 'output') return 'status';
    if (tag === 'input') {
      if (type === 'hidden') return '';
      if (type === 'checkbox') return 'checkbox';
      if (type === 'radio') return 'radio';
      if (['button', 'submit', 'reset', 'image'].includes(type)) return 'button';
      if (type === 'range') return 'slider';
      if (type === 'number') return 'spinbutton';
      if (type === 'search') return 'searchbox';
      return 'textbox';
    }
    if (/^h[1-6]$/.test(tag)) return 'heading';
    if (tag === 'img') return 'img';
    if (tag === 'nav') return 'navigation';
    if (tag === 'main') return 'main';
    if (tag === 'aside') return 'complementary';
    if (tag === 'dialog') return 'dialog';
    if (tag === 'ul' || tag === 'ol') return 'list';
    if (tag === 'li') return 'listitem';
    if (tag === 'table') return 'table';
    if (tag === 'tr') return 'row';
    if (tag === 'td') return 'cell';
    if (tag === 'th') return 'columnheader';
    if (tag === 'option') return 'option';
    if (tag === 'progress') return 'progressbar';
    if (tag === 'section' && (el.hasAttribute('aria-label') || el.hasAttribute('aria-labelledby'))) return 'region';
    if (tag === 'form' && (el.hasAttribute('aria-label') || el.hasAttribute('aria-labelledby'))) return 'form';
    return '';
  };

  const computeName = (el, role) => {
    const tag = el.tagName.toLowerCase();
    const type = (el.getAttribute('type') ?? '').toLowerCase();
    const isEditable = !!el.isContentEditable && !['input', 'textarea', 'select', 'button', 'a', 'summary'].includes(tag);
    const rootNode = el.getRootNode?.();
    const ariaLabel = (el.getAttribute('aria-label') ?? '').replace(/\s+/g, ' ').trim();
    if (ariaLabel) return ariaLabel;
    const labelled = (el.getAttribute('aria-labelledby') ?? '')
      .split(/\s+/)
      .filter(Boolean)
      .map(id => (rootNode?.getElementById?.(id) ?? el.ownerDocument.getElementById(id))?.textContent ?? '')
      .join(' ')
      .replace(/\s+/g, ' ')
      .trim();
    if (labelled) return labelled;
    const labelsText = [...(el.labels ?? [])].map(l => l.innerText || l.textContent || '').join(' ').replace(/\s+/g, ' ').trim();
    if (labelsText) return labelsText;
    if (tag === 'input' && ['button', 'submit', 'reset'].includes(type)) {
      const v = String(el.value ?? '').replace(/\s+/g, ' ').trim();
      if (v) return v;
    }
    const contentRoles = ['button', 'link', 'tab', 'menuitem', 'menuitemcheckbox', 'menuitemradio', 'option', 'treeitem', 'switch', 'heading', 'cell', 'columnheader', 'row', 'listitem'];
    if (!isEditable && (['button', 'a', 'summary', 'option'].includes(tag) || contentRoles.includes(role))) {
      const t = (el.innerText ?? el.textContent ?? '').replace(/\s+/g, ' ').trim();
      if (t) return t;
    }
    return (
      el.getAttribute('placeholder')
      || el.getAttribute('aria-placeholder')
      || el.getAttribute('data-placeholder')
      || el.getAttribute('title')
      || ''
    ).replace(/\s+/g, ' ').trim();
  };

  const isRenderedAndExposed = (el, checkAriaHidden) => {
    if (el.closest?.('[hidden]')) return false;
    if (checkAriaHidden && el.closest?.('[aria-hidden="true"]')) return false;
    const st = getComputedStyle(el);
    if (st.display === 'none' || st.visibility === 'hidden') return false;
    return true;
  };

  const rx = spec.regex_pattern ? new RegExp(spec.regex_pattern, 'iu') : null;

  if (spec.mode === 'role') {
    const wantRole = String(spec.role ?? '').toLowerCase();
    const hasNameFilter = spec.name !== null && spec.name !== undefined || !!rx;
    const wantNameNorm = String(spec.name ?? '').replace(/\s+/g, ' ').trim();
    const wantNameLower = wantNameNorm.toLowerCase();
    const out = [];
    for (const r of allRoots) {
      const start = r === document ? (document.body || document.documentElement) : r;
      if (!start) continue;
      const visit = el => {
        if (el.nodeType !== 1) return;
        if (!isRenderedAndExposed(el, true)) return;
        const role = computeRole(el);
        if (role !== wantRole) return;
        if (hasNameFilter) {
          const name = computeName(el, role);
          if (rx) {
            if (!rx.test(name)) return;
          } else if (spec.exact) {
            if (name !== wantNameNorm && name !== spec.name) return;
          } else {
            if (!name.toLowerCase().includes(wantNameLower)) return;
          }
        }
        out.push(el);
      };
      if (r === document && start.nodeType === 1) visit(start);
      const tw = document.createTreeWalker(start, 1);
      let cur = tw.nextNode();
      while (cur) {
        visit(cur);
        cur = tw.nextNode();
      }
    }
    return out;
  }

  if (spec.mode === 'text') {
    const skipTags = new Set(['SCRIPT', 'STYLE', 'NOSCRIPT', 'TEMPLATE', 'HEAD', 'HTML']);
    const wantNorm = String(spec.text ?? '').replace(/\s+/g, ' ').trim();
    const wantLower = wantNorm.toLowerCase();
    const rawMatches = [];
    for (const r of allRoots) {
      const start = r === document ? (document.body || document.documentElement) : r;
      if (!start) continue;
      const visit = el => {
        if (el.nodeType !== 1 || skipTags.has(el.tagName)) return;
        if (!isRenderedAndExposed(el, false)) return;
        const tag = el.tagName.toLowerCase();
        const type = (el.getAttribute('type') ?? '').toLowerCase();
        const txt = (tag === 'input' && ['button', 'submit', 'reset'].includes(type))
          ? String(el.value ?? '').replace(/\s+/g, ' ').trim()
          : (el.innerText ?? el.textContent ?? '').replace(/\s+/g, ' ').trim();
        if (!txt) return;
        let ok = false;
        if (rx) ok = rx.test(txt);
        else if (spec.exact) ok = (txt === wantNorm || txt === spec.text);
        else ok = txt.toLowerCase().includes(wantLower);
        if (ok) rawMatches.push(el);
      };
      if (r === document && start.nodeType === 1) visit(start);
      const tw = document.createTreeWalker(start, 1);
      let cur = tw.nextNode();
      while (cur) {
        visit(cur);
        cur = tw.nextNode();
      }
    }
    const nextHostParent = n => n ? (n.parentElement || (n.getRootNode?.() instanceof ShadowRoot ? n.getRootNode().host : null)) : null;
    const matchSet = new Set(rawMatches);
    const hasMatchedDescendant = new Set();
    for (const m of rawMatches) {
      for (let p = nextHostParent(m); p; p = nextHostParent(p)) {
        if (matchSet.has(p)) hasMatchedDescendant.add(p);
      }
    }
    return rawMatches.filter(m => !hasMatchedDescendant.has(m));
  }

  return [];
}"#;

/// Native protocol helper.
pub const NOT_FOUND_CANDIDATES_FN: &str = r#"function(args) {
  const { selector, wantRole, hint } = args;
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
    if (scanned >= 260 || !node) return;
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
}"#;

/// Exact port of DOM text + scroll metrics extraction in `#read`.
pub const READ_TEXT_AND_SCROLL_FN: &str = r#"function(args) {
  const element = this;
  const { max, includeText } = args;
  const scroll = (element.tagName === 'BODY' || element.tagName === 'HTML')
    ? (element.ownerDocument.scrollingElement || element)
    : element;
  const scrollBox = {
    x: Math.round(scroll.scrollLeft ?? 0),
    y: Math.round(scroll.scrollTop ?? 0),
    width: Math.round(scroll.clientWidth ?? 0),
    height: Math.round(scroll.clientHeight ?? 0),
    content_width: Math.round(scroll.scrollWidth ?? 0),
    content_height: Math.round(scroll.scrollHeight ?? 0)
  };
  if (!includeText) return { text: '', length: 0, scroll: scrollBox };
  const text = element.innerText ?? element.textContent ?? '';
  return { text: text.slice(0, max + 1), length: text.length, scroll: scrollBox };
}"#;

/// Exact port of `snapshot` interactive DOM walk with 5-point `deepElementFromPoint` occlusion
/// and semantic landmark depth calculation (`0..8`).
pub const SNAPSHOT_WALK_FN: &str = r#"function(args) {
  const rootEl = this;
  const { selector, limit } = args;
  const items = [];
  let scanned = 0, overflow = false;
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
    const inputBtnVal = (tag === 'input' && ['button', 'submit', 'reset'].includes(type)) ? String(el.value ?? '').trim() : '';
    const name = el.getAttribute('aria-label') || labelled || [...(el.labels ?? [])].map(label => label.innerText).join(' ').trim() || textLabel || inputBtnVal || el.getAttribute('placeholder') || el.getAttribute('aria-placeholder') || el.getAttribute('data-placeholder') || el.getAttribute('title') || '';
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
    const info = {
      tag,
      type,
      role,
      name: name.slice(0, 500),
      password,
      disabled: !!el.disabled || el.getAttribute('aria-disabled') === 'true',
      occluded,
      depth,
      visible: true,
      href: el.closest('a[href]')?.href ?? null,
      bounds: {
        x: Math.round(box.x),
        y: Math.round(box.y),
        width: Math.round(box.width),
        height: Math.round(box.height)
      }
    };
    if (value !== undefined) info.value = value;
    if (typeof el.checked === 'boolean') info.checked = el.checked;
    return info;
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
}"#;

/// Exact port of child iframe interactive elements query for `include_iframes: true`.
pub const IFRAME_SNAPSHOT_FN: &str = r#"function(args) {
  const { selector, rem } = args;
  const found = [];
  const els = document.querySelectorAll(selector);
  for (let i = 0; i < els.length && found.length < rem && i < 160; i++) {
    const el = els[i];
    const box = el.getBoundingClientRect();
    if (box.width <= 0 || box.height <= 0) continue;
    const style = getComputedStyle(el);
    if (style.visibility === 'hidden' || style.display === 'none' || Number(style.opacity) === 0) continue;
    found.push(el);
  }
  return found;
}"#;

/// Exact port of `#observeAfter` DOM + ShadowRoot `MutationObserver` + `requestAnimationFrame` settle wait.
pub const OBSERVE_SETTLE_FN: &str = r#"function(args) {
  const { maxMs, quietMs, initialWaitMs, alreadyChanged } = args;
  return new Promise(resolve => {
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
      ]).then(() => resolve(true));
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
  });
}"#;

/// Initializes per-tab MutationObserver stamp state (`#stamp`).
pub const STAMP_INIT_FN: &str = r#"(() => {
  const state = { revision: 0, observer: null };
  state.observer = new MutationObserver(() => state.revision++);
  if (document.documentElement) {
    state.observer.observe(document, { subtree: true, attributes: true, childList: true, characterData: true });
  }
  return state;
})()"#;

pub const STAMP_READ_FN: &str = r#"function() {
  return {
    revision: this.revision,
    x: Math.round(window.scrollX),
    y: Math.round(window.scrollY),
    width: Math.round(window.innerWidth),
    height: Math.round(window.innerHeight),
    url: location.href
  };
}"#;

pub const STAMP_DISCONNECT_FN: &str = r#"function() {
  try { this.observer?.disconnect(); } catch {}
}"#;

/// Exact port of `#capture` 5-point Set-of-Marks DOM mark discovery.
pub const CAPTURE_MARKS_FN: &str = r#"function(args) {
  const { maxMarks, selector } = args;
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
    const inputBtnVal = (tag === 'input' && ['button', 'submit', 'reset'].includes(type)) ? String(el.value ?? '').trim() : '';
    const name = (el.getAttribute('aria-label') || labelled || [...(el.labels ?? [])].map(l => l.innerText).join(' ').trim() || textLabel || inputBtnVal || el.getAttribute('placeholder') || el.getAttribute('aria-placeholder') || el.getAttribute('data-placeholder') || el.getAttribute('title') || '').slice(0, 120);
    out.push({
      mark: out.length + 1,
      role,
      name,
      cx,
      cy,
      bounds: {
        x: Math.round(x0),
        y: Math.round(y0),
        width: Math.round(x1 - x0),
        height: Math.round(y1 - y0)
      }
    });
  };
  const walk = node => {
    if (out.length >= maxMarks || scanned >= 600 || !node) return;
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
}"#;

/// Zero-OS-clipboard virtual `ClipboardEvent('paste')` with `text/plain` + optional `text/html`.
pub const PASTE_VIRTUAL_FN: &str = r#"function(args) {
  const el = this;
  const { text, html } = args;
  el.focus?.();
  const dt = new DataTransfer();
  dt.setData('text/plain', text);
  if (html) dt.setData('text/html', html);
  const pasteEv = new ClipboardEvent('paste', { bubbles: true, cancelable: true, clipboardData: dt });
  const notCancelled = el.dispatchEvent(pasteEv);
  if (!notCancelled) return true;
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
  return true;
}"#;

/// Exact port of `#selectTextIn` supporting `prefix` + `text` + `suffix` across inputs and DOM `TreeWalker` text nodes.
pub const SELECT_TEXT_FN: &str = r#"function(args) {
  const el = this;
  const { text, prefix, suffix } = args;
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
  const tw = doc.createTreeWalker(el, 4);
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
}"#;

/// Checks actionability (`connected`, `visible`, `enabled`, optionally `editable`) and returns bounding rect.
pub const CHECK_ACTIONABLE_FN: &str = r#"function(args) {
  const el = this;
  if (!el || !el.isConnected) return { state: 'detached' };
  const box = el.getBoundingClientRect();
  const style = getComputedStyle(el);
  const visible = box.width > 0 && box.height > 0 && style.visibility !== 'hidden' && style.display !== 'none' && Number(style.opacity) !== 0;
  if (!visible) return { state: 'hidden' };
  const disabled = !!el.disabled || el.getAttribute('aria-disabled') === 'true' || !!el.closest?.('[inert]');
  if (args.requireEnabled && disabled) return { state: 'disabled' };
  if (args.requireEditable) {
    const tag = el.tagName.toLowerCase();
    const ro = !!el.readOnly || el.getAttribute('aria-readonly') === 'true';
    if (ro) return { state: 'readonly' };
    if (!['input', 'textarea', 'select'].includes(tag) && !el.isContentEditable) return { state: 'not_editable' };
  }
  return {
    state: 'ready',
    box: { x: box.x, y: box.y, width: box.width, height: box.height },
    vw: window.innerWidth,
    vh: window.innerHeight
  };
}"#;

pub const SCROLL_INTO_VIEW_FN: &str = r#"function() {
  const el = this;
  if (!el || !el.isConnected) return null;
  const r0 = el.getBoundingClientRect();
  const vw = window.innerWidth, vh = window.innerHeight;
  if (r0.width > 0 && r0.height > 0 && (r0.top < 0 || r0.left < 0 || r0.bottom > vh || r0.right > vw)) {
    el.scrollIntoView({ block: 'center', inline: 'center', behavior: 'instant' });
  }
  const r = el.getBoundingClientRect();
  return { x: r.x, y: r.y, width: r.width, height: r.height };
}"#;

pub const ELEMENT_CUE_METRICS_FN: &str = r#"function() {
  const el = this;
  const r = el.getBoundingClientRect();
  return {
    vis: document.visibilityState === 'visible',
    wx: window.screenX,
    wy: window.screenY,
    ww: window.outerWidth,
    wh: window.outerHeight,
    vw: window.innerWidth,
    vh: window.innerHeight,
    title: document.title,
    box: r.width > 0 && r.height > 0 ? { x: r.x, y: r.y, width: r.width, height: r.height } : null
  };
}"#;

pub const PAGE_CUE_METRICS_FN: &str = r#"(() => ({
  vis: document.visibilityState === 'visible',
  wx: window.screenX,
  wy: window.screenY,
  ww: window.outerWidth,
  wh: window.outerHeight,
  vw: window.innerWidth,
  vh: window.innerHeight,
  title: document.title,
  box: null
}))()"#;

/// Resolves inner `[contenteditable]` when `target` is a wrapper like `<div role="textbox"><div contenteditable="true">`.
pub const RESOLVE_EDITABLE_FN: &str = r#"function() {
  const el = this;
  const tag = el.tagName.toLowerCase();
  if (tag === 'input' || tag === 'textarea' || tag === 'select') return null;
  if (el.isContentEditable) return el;
  return el.querySelector('[contenteditable]:not([contenteditable="false"])') || null;
}"#;

/// Sets `<input>` / `<textarea>` value via native prototype setter and dispatches `input` + `change`.
pub const SET_INPUT_VALUE_FN: &str = r#"function(args) {
  const el = this;
  const val = String(args.value ?? '');
  const tag = el.tagName.toLowerCase();
  el.focus?.();
  const proto = tag === 'textarea' ? HTMLTextAreaElement.prototype : HTMLInputElement.prototype;
  const setter = Object.getOwnPropertyDescriptor(proto, 'value')?.set;
  if (setter) setter.call(el, val);
  else el.value = val;
  el.dispatchEvent(new InputEvent('input', {
    bubbles: true,
    composed: true,
    inputType: val.length ? 'insertText' : 'deleteContentBackward',
    data: val.length ? val : null
  }));
  el.dispatchEvent(new Event('change', { bubbles: true }));
  return String(el.value ?? '');
}"#;

pub const SELECT_OPTION_FN: &str = r#"function(args) {
  const el = this;
  if (el.tagName.toLowerCase() !== 'select') return { ok: false, reason: 'Target is not a <select> element.' };
  const want = String(args.label ?? '');
  const wantTrim = want.trim();
  const opts = Array.from(el.options ?? []);
  const match = opts.find(o => !o.disabled && (o.label === want || o.text === want || (o.textContent ?? '').trim() === wantTrim || o.label.trim() === wantTrim));
  if (!match) return { ok: false, reason: 'Option not found' };
  if (!el.multiple) {
    for (const o of opts) o.selected = false;
  }
  match.selected = true;
  el.value = match.value;
  el.dispatchEvent(new InputEvent('input', { bubbles: true, composed: true }));
  el.dispatchEvent(new Event('change', { bubbles: true }));
  return { ok: true, value: el.value };
}"#;

/// Checks Shadow-DOM-piercing hittability of an element's center, centering it if covered by a sticky bar,
/// and reports whether a blocking modal dialog vs lightweight overlay is obstructing pointer input.
pub const CLICK_HITTABILITY_OR_FALLBACK_FN: &str = r#"function(args) {
  const el = this;
  if (!el || !el.isConnected) return { state: 'detached' };
  const deepPoint = (x, y) => {
    if (x < 0 || y < 0 || x >= window.innerWidth || y >= window.innerHeight) return null;
    let hit = document.elementFromPoint(x, y);
    const seen = new Set();
    while (hit && hit.shadowRoot && !seen.has(hit)) {
      seen.add(hit);
      const inner = hit.shadowRoot.elementFromPoint(x, y);
      if (!inner || inner === hit) break;
      hit = inner;
    }
    return hit;
  };
  const nextParent = n => n ? (n.parentElement || (n.getRootNode?.() instanceof ShadowRoot ? n.getRootNode().host : null)) : null;
  const checkHit = () => {
    const r = el.getBoundingClientRect();
    if (r.width <= 0 || r.height <= 0) return { hit: false, modalBlocked: false, box: null };
    const cx = r.left + r.width / 2, cy = r.top + r.height / 2;
    const hit = deepPoint(cx, cy);
    if (!hit) return { hit: false, modalBlocked: false, box: { x: r.x, y: r.y, width: r.width, height: r.height } };
    for (let cur = hit; cur; cur = nextParent(cur)) {
      if (cur === el) return { hit: true, modalBlocked: false, box: { x: r.x, y: r.y, width: r.width, height: r.height } };
    }
    const lbl = hit.closest?.('label');
    if (lbl && (lbl.control === el || lbl.contains(el))) {
      return { hit: true, modalBlocked: false, box: { x: r.x, y: r.y, width: r.width, height: r.height } };
    }
    const modal = hit.closest?.('[role="dialog"], [aria-modal="true"]');
    const modalBlocked = !!(modal && !modal.contains(el));
    return { hit: false, modalBlocked, box: { x: r.x, y: r.y, width: r.width, height: r.height } };
  };
  let res = checkHit();
  if (!res.hit && !res.modalBlocked && args?.centerScroll !== false) {
    try { el.scrollIntoView({ block: 'center', inline: 'center', behavior: 'instant' }); } catch {}
    res = checkHit();
  }
  return res;
}"#;

/// Programmatic click fallback used when a non-modal sticky header/banner obscures pointer hit-testing.
pub const PROGRAMMATIC_CLICK_FN: &str = r#"function() {
  const el = this;
  if (!el || !el.isConnected) return { ok: false, state: 'detached' };
  try { el.focus?.({ preventScroll: true }); } catch {}
  try {
    if (typeof el.click === 'function') el.click();
    else el.dispatchEvent(new MouseEvent('click', { bubbles: true, cancelable: true, view: window }));
    return { ok: true };
  } catch (e) {
    return { ok: false, error: String(e?.message || e) };
  }
}"#;
