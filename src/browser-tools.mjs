const str = (maxLength = 500) => ({ type: 'string', minLength: 1, maxLength });
const int = (minimum, maximum) => ({ type: 'integer', minimum, maximum });
const obj = (properties, required = []) => ({ type: 'object', properties, required, additionalProperties: false });
const id = str(120);
const locator = obj({ frame_id: id, role: str(60), name: str(500), exact: { type: 'boolean' }, test_id: str(300), selector: str(1000), text: str(500) });
const target = { ref: id, locator };
const timeout_ms = int(100, 10000);
const definitions = [
  ['browser_session', 'Connect to the running Chrome by default, using its current login (auto-launching Chrome and detecting multi-account Profile Picker if Chrome is closed). Uses the zero-prompt AGY Computer Use Chrome Extension bridge (grouping agent work tabs under the "Antigravity" tab group without touching personal tabs) when installed, or falls back to Chrome user-approved remote debugging. End/stop closes only temporary agent-created tabs while keeping the connection pooled. Pass chrome_profile (dir or email) after user selects an account when CHROME_PROFILE_SELECTION_REQUIRED is returned. connection:isolated explicitly opts into a separate Chrome/Edge profile. handoff supports manual login/2FA.', obj({ operation: { type: 'string', enum: ['start','info','end','handoff','resume_handoff','list_profiles','clear_profile','list_chrome_profiles'] }, connection: {type:'string',enum:['existing','isolated'],default:'existing'}, browser: { type: 'string', enum: ['chrome','edge'] }, headless: { type: 'boolean' }, profile: { type: 'string', minLength: 1, maxLength: 64, pattern: '^[A-Za-z0-9][A-Za-z0-9_-]{0,63}$' }, chrome_profile: str(200), reason: str(300) }, ['operation'])],
  ['browser_tabs', 'Create/list/info/navigate/back/forward/reload/activate/close owned tabs, mark_deliverable to keep result tabs open on end, or fail-closed list_user_tabs + claim_tab (verifies exact candidate_id + expected_url + expected_title and detaches without closing on end). Every existing-tab operation needs its returned tab_id; no active-tab fallback. Popups are quarantined until adopt.', obj({ operation: { type: 'string', enum: ['new','list','list_user_tabs','claim_tab','mark_deliverable','info','navigate','back','forward','reload','activate','close','adopt','reconcile'] }, tab_id: id, candidate_id: id, url: str(4000), expected_url: str(4000), expected_title: { type: 'string', maxLength: 500 }, keep_open: { type: 'boolean' }, recovery_note: str(1000), timeout_ms }, ['operation'])],
  ['browser_read', 'Read DOM text/refs (format="items" or compact indented format="tree", optional include_iframes=true) or zero-image-token Local Windows OCR (operation=ocr for canvas/PDF/image tabs) from one managed tab. Password values excluded. Set include_text:false in snapshot for compact control-only reads.', obj({ tab_id: id, operation: { type: 'string', enum: ['snapshot','text','ocr'] }, ...target, format: { type: 'string', enum: ['items','tree'] }, include_iframes: { type: 'boolean' }, limit: int(1,100), max_marks: int(1,200), max_chars: int(100,50000), include_text: { type: 'boolean' }, language: str(40), timeout_ms }, ['tab_id','operation'])],
  ['browser_act', 'One DOM/page/canvas action inside the specified tab (including zero-OS-clipboard virtual paste with text/html and select_text with prefix/suffix), optionally auto-observing DOM changes via observe_after. Choose a guarded ref, unique locator, capture point, Set-of-Marks mark, or click_ocr text.', obj({
    tab_id: id,
    action: { type: 'string', enum: ['click','right_click','double_click','hover','fill','clear','type','paste','select_text','press','check','uncheck','select_option','scroll','mouse_wheel','drag','click_point','mouse_move','drag_point','click_mark','click_ocr'] },
    ...target,
    to_ref: id,
    text: { type: 'string', maxLength: 10000 },
    html: { type: 'string', maxLength: 20000 },
    prefix: str(500),
    suffix: str(500),
    key: str(60),
    option: str(1000),
    direction: { type: 'string', enum: ['up','down','left','right'] },
    pixels: int(1, 2000),
    delta_x: int(-2000, 2000),
    delta_y: int(-2000, 2000),
    button: { type: 'string', enum: ['left','right','middle'] },
    count: int(1, 3),
    modifiers: { type: 'array', maxItems: 3, items: { type: 'string', enum: ['Control','Shift','Alt'] } },
    capture_id: id,
    x: int(0, 1599),
    y: int(0, 1599),
    to_x: int(0, 1599),
    to_y: int(0, 1599),
    mark: int(1, 200),
    exact: { type: 'boolean' },
    index: int(0, 199),
    language: str(40),
    observe_after: { type: 'string', enum: ['none','diff','snapshot'] },
    settle_ms: int(0, 1500),
    timeout_ms
  }, ['tab_id','action'])],
  ['browser_wait', 'Wait for a tab URL, exact DOM text/value/checked state, canvas/image ocr_text, or target visibility. A timeout is a failed verification, never success.', obj({tab_id:id, condition:{type:'string',enum:['visible','hidden','text','value','checked','url','ocr_text']}, ...target, equals:{type:['string','boolean'],maxLength:10000}, contains:{type:'boolean'}, exact:{type:'boolean'}, language:str(40), timeout_ms}, ['tab_id','condition'])],
  ['browser_capture', 'Return a bounded PNG of this tab viewport in RAM, with a 10s single-use token. Set annotate:true (optional include_ocr:true for canvas/image labels) for numbered Set-of-Marks badges usable with browser_act click_mark.', obj({tab_id:id,annotate:{type:'boolean'},include_ocr:{type:'boolean'},language:str(40),max_marks:int(1,60),timeout_ms}, ['tab_id'])],
  ['browser_dialog', 'Inspect/accept/dismiss a JavaScript dialog belonging to this tab. No automatic acceptance. Page actions pause at a dialog; resolve it explicitly before continuing.', obj({tab_id:id,operation:{type:'string',enum:['inspect','accept','dismiss']},prompt_text:{type:'string',maxLength:2000}}, ['tab_id','operation'])]
];
export const browserTools = definitions.map(([name,description,inputSchema]) => ({name,description,inputSchema,annotations:{readOnlyHint:['browser_read','browser_wait'].includes(name),destructiveHint:name==='browser_act',openWorldHint:true}}));

export function validateBrowserCall(name, args) {
  const require = (...fields) => {for(const field of fields) if(args[field] === undefined) throw new Error(`${field} is required.`);};
  if (name === 'browser_session') {
    if(args.connection !== undefined && args.operation !== 'start') throw new Error('connection applies only to start.');
    if(args.operation === 'start' && args.connection !== 'isolated' && (args.headless === true || args.profile !== undefined || args.browser === 'edge')) throw new Error('Existing mode uses the running Chrome. Choose connection:isolated explicitly for headless, Edge or a named work profile.');
    if (args.chrome_profile !== undefined && (args.operation !== 'start' || args.connection === 'isolated')) throw new Error('chrome_profile applies only to start in existing Chrome mode.');
    if (args.operation !== 'start' && (args.browser !== undefined || args.headless !== undefined)) throw new Error('Browser/headless apply only to start.');
    if (args.profile !== undefined && !['start','clear_profile'].includes(args.operation)) throw new Error('profile applies only to start or clear_profile.');
    if (args.operation === 'clear_profile') require('profile');
    if (args.reason !== undefined && args.operation !== 'handoff') throw new Error('reason applies only to handoff.');
  }
  if (name === 'browser_tabs') {
    if (!['new','list','list_user_tabs','claim_tab'].includes(args.operation)) require('tab_id');
    if (['new','list','list_user_tabs','claim_tab'].includes(args.operation) && args.tab_id !== undefined) throw new Error('new/list/list_user_tabs/claim_tab do not take tab_id.');
    if (args.operation === 'claim_tab') require('candidate_id', 'expected_url', 'expected_title');
    else if (args.candidate_id !== undefined || args.expected_url !== undefined || args.expected_title !== undefined) throw new Error('candidate_id, expected_url and expected_title require claim_tab.');
    if (args.keep_open !== undefined && !['new','mark_deliverable'].includes(args.operation)) throw new Error('keep_open applies only to new or mark_deliverable.');
    if (args.operation === 'navigate') require('url');
    if (args.url !== undefined && !['new','navigate'].includes(args.operation)) throw new Error('url requires new/navigate.');
    if (args.operation === 'reconcile') {require('recovery_note'); if(!args.recovery_note.trim()) throw new Error('A recovery note is required.');}
    else if (args.recovery_note !== undefined) throw new Error('recovery_note requires reconcile.');
  }
  if (args.locator !== undefined) {
    const choices = ['role','test_id','selector','text'].filter(key => args.locator[key] !== undefined);
    if (choices.length !== 1 || args.locator.name !== undefined && !args.locator.role || args.locator.exact !== undefined && !args.locator.role && !args.locator.text) throw new Error('locator needs exactly one role/test_id/selector/text filter; name applies to role.');
  }
  if (args.ref !== undefined && args.locator !== undefined) throw new Error('Choose ref or locator, not both.');
  if (name === 'browser_read') {
    if (args.language !== undefined && args.operation !== 'ocr') throw new Error('language on browser_read applies only to operation=ocr.');
    if (args.max_marks !== undefined && args.operation !== 'ocr') throw new Error('max_marks on browser_read applies only to operation=ocr.');
    if (args.include_text !== undefined && args.operation !== 'snapshot') throw new Error('include_text applies only to operation=snapshot.');
    if (args.format !== undefined && args.operation !== 'snapshot') throw new Error('format on browser_read applies only to operation=snapshot.');
    if (args.include_iframes !== undefined && args.operation !== 'snapshot') throw new Error('include_iframes on browser_read applies only to operation=snapshot.');
    if (args.operation === 'ocr' && (args.ref !== undefined || args.locator !== undefined)) throw new Error('browser_read ocr reads the tab viewport; omit ref/locator.');
  }
  if (name === 'browser_capture') {
    if (args.include_ocr && !args.annotate) throw new Error('include_ocr requires annotate=true.');
    if (args.language !== undefined && !args.include_ocr) throw new Error('language on browser_capture requires include_ocr=true.');
  }
  if (name === 'browser_act') {
    const point = ['click_point','mouse_move','drag_point'].includes(args.action);
    const isWheelPoint = args.action === 'mouse_wheel' && (args.capture_id !== undefined || args.x !== undefined || args.y !== undefined);
    const isMark = args.action === 'click_mark';
    const isOcr = args.action === 'click_ocr';
    if (point || isWheelPoint) {
      require('capture_id','x','y');
      if (args.ref || args.locator || args.mark !== undefined) throw new Error('Points use a capture token, not a DOM target.');
    } else if (isMark) {
      require('capture_id','mark');
      if (args.ref || args.locator || args.x !== undefined || args.y !== undefined) throw new Error('click_mark uses capture_id and mark.');
    } else if (isOcr) {
      require('text');
      if (!args.text.trim()) throw new Error('click_ocr requires non-empty text.');
      if (args.ref || args.locator || args.x !== undefined || args.y !== undefined || args.mark !== undefined) throw new Error('click_ocr uses text (optional capture_id/exact/index/language), not DOM or coordinate fields.');
      if (args.capture_id !== undefined && args.language !== undefined) throw new Error('language does not apply when reusing capture_id.');
    } else if (args.capture_id !== undefined || args.x !== undefined || args.y !== undefined || args.mark !== undefined) {
      throw new Error('Point/mark fields require a point or click_mark action.');
    }
    if (!isOcr && (args.exact !== undefined || args.index !== undefined || args.language !== undefined)) {
      throw new Error('exact, index and language on browser_act apply only to click_ocr.');
    }
    if (args.action === 'drag_point') require('to_x', 'to_y');
    else if (args.to_x !== undefined || args.to_y !== undefined) throw new Error('to_x/to_y require drag_point.');
    if (!point && !isMark && !isOcr && !['scroll','mouse_wheel'].includes(args.action) && !args.ref && !args.locator) throw new Error('A guarded ref or locator is required.');
    if (['fill','type','paste','select_text','click_ocr'].includes(args.action)) require('text'); else if (args.text !== undefined) throw new Error('text requires fill, type, paste, select_text or click_ocr.');
    if (args.action === 'select_text' && !args.text.length) throw new Error('select_text requires non-empty text.');
    if (args.html !== undefined && args.action !== 'paste') throw new Error('html on browser_act applies only to paste.');
    if ((args.prefix !== undefined || args.suffix !== undefined) && args.action !== 'select_text') throw new Error('prefix and suffix on browser_act apply only to select_text.');
    if (args.action === 'press') require('key'); else if (args.key !== undefined) throw new Error('key requires press.');
    if (args.action === 'select_option') require('option'); else if (args.option !== undefined) throw new Error('option requires select_option.');
    if (args.action === 'drag') require('ref','to_ref'); else if (args.to_ref !== undefined) throw new Error('to_ref requires drag.');
    if (args.action === 'scroll') {
      require('direction');
      if (args.delta_x !== undefined || args.delta_y !== undefined) throw new Error('delta_x/delta_y require mouse_wheel.');
    } else if (args.action === 'mouse_wheel') {
      const hasDir = args.direction !== undefined || args.pixels !== undefined;
      const hasDelta = args.delta_x !== undefined || args.delta_y !== undefined;
      if (!hasDir && !hasDelta) throw new Error('mouse_wheel requires direction or delta_x/delta_y.');
      if (hasDir && hasDelta) throw new Error('Choose direction/pixels or delta_x/delta_y, not both.');
      if (args.pixels !== undefined && args.direction === undefined) throw new Error('pixels requires direction.');
    } else if (args.direction !== undefined || args.pixels !== undefined || args.delta_x !== undefined || args.delta_y !== undefined) {
      throw new Error('Scroll fields require scroll or mouse_wheel.');
    }
    if (args.button !== undefined && !['click','click_point','click_mark','click_ocr'].includes(args.action)) throw new Error('button applies to click, click_point, click_mark or click_ocr.');
    if (args.count !== undefined && !['click','click_point','click_mark','click_ocr'].includes(args.action)) throw new Error('count applies to click, click_point, click_mark or click_ocr.');
    if (args.modifiers !== undefined && (new Set(args.modifiers).size !== args.modifiers.length || !['click','right_click','double_click','click_point','click_mark','click_ocr'].includes(args.action))) throw new Error('Unique modifiers apply to click gestures.');
    if (args.key && !/^(?:(?:Control|Ctrl|Shift|Alt|Meta)\+){0,3}(?:[a-zA-Z0-9]|Enter|Tab|Escape|Esc|ArrowUp|ArrowDown|ArrowLeft|ArrowRight|Up|Down|Left|Right|Backspace|Delete|Home|End|PageUp|PageDown|Space|Slash|Backslash|Minus|Equal|BracketLeft|BracketRight|Semicolon|Quote|Backquote|Comma|Period|[\/\\\-=\[\];'`,.]|F(?:[1-9]|1\d|2[0-4]))$/.test(args.key)) throw new Error('Unsupported page key.');
    if (args.key) {
      const parts = args.key.split('+');
      const modifiers = parts.slice(0, -1).map(part => part === 'Ctrl' ? 'Control' : part);
      const finalKey = parts.at(-1).toLowerCase();
      if (new Set(modifiers).size !== modifiers.length) throw new Error('Duplicate modifier keys are unsupported.');
      if (((modifiers.includes('Control') || modifiers.includes('Meta')) && ['c','v','x','l','n','t','w','f4'].includes(finalKey))
        || (modifiers.includes('Alt') && ['tab','f4'].includes(finalKey))) {
        throw new Error('Use tab tools; global clipboard/browser shortcuts are excluded.');
      }
    }
  }
  if (name === 'browser_wait') {
    if(!['url','ocr_text'].includes(args.condition) && !args.ref && !args.locator) throw new Error('This wait needs a target.');
    if(['url','ocr_text'].includes(args.condition) && (args.ref || args.locator)) throw new Error('URL and ocr_text waits do not take an element target.');
    if(args.exact !== undefined && args.condition !== 'ocr_text') throw new Error('exact on browser_wait applies only to condition=ocr_text.');
    if(args.language !== undefined && args.condition !== 'ocr_text') throw new Error('language on browser_wait applies only to ocr_text.');
    if(!['visible','hidden'].includes(args.condition)) require('equals');
    if(args.condition === 'checked' ? typeof args.equals !== 'boolean' : args.equals !== undefined && typeof args.equals !== 'string') throw new Error('equals has the wrong type.');
  }
  if(name === 'browser_dialog' && args.prompt_text !== undefined && args.operation !== 'accept') throw new Error('prompt_text applies only to accept.');
}
