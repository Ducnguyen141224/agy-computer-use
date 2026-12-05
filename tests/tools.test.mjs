import test from 'node:test';
import assert from 'node:assert/strict';
import { tools, validate, validateCall, toolResult } from '../src/tools.mjs';

const schema = name => tools.find(tool => tool.name === name).inputSchema;
test('reader continuations cannot silently change target/direction and lifecycle calls cannot hide inside a batch', () => {
  const read = tools.find(tool => tool.name === 'desktop_read');
  for (const args of [
    {operation:'snapshot'}, {operation:'snapshot',window_id:'w',reader_id:'r'},
    {operation:'collect'}, {operation:'collect',root_ref:'@a',reader_id:'r'},
    {operation:'collect',reader_id:'r',direction:'up'}, {operation:'collect',root_ref:'@a',budget_ms:12000}
  ]) assert.throws(() => validateCall(read, args));
  validateCall(read, {operation:'collect',reader_id:'r',max_pages:2});
  for (const operation of ['control_resume','control_start','control_end'])
    assert.throws(() => validateCall(tools.find(tool => tool.name === 'desktop_batch'), {commands:[{tool:'desktop_system',arguments:{operation}}]}));
});
test('unknown arguments, oversized observations, and invalid actions fail before native dispatch', () => {
  assert.throws(() => validate(schema('desktop_act'), { action: 'run_shell' }));
  assert.throws(() => validate(schema('desktop_observe'), { window_id: 'w', limit: 10000 }));
  assert.throws(() => validate(schema('desktop_act'), { action: 'click', shell: 'anything' }));
  assert.throws(() => validate(schema('desktop_act'), { action: 'set_value', text: 'a'.repeat(10001) }));
  assert.throws(() => validate(schema('desktop_capture'), { window_id: 'w', region: { x: 0 } }));
});
test('capture bytes occur only once, in the MCP image block', () => {
  const result = toolResult({ ok: true, data: { capture_id: 'c1', image: 'fake-image-bytes' } });
  assert.equal(result.content[1].type, 'image');
  assert.equal(result.content[1].data, 'fake-image-bytes');
  assert.equal(result.content[0].text.includes('fake-image-bytes'), false);
  assert.equal('structuredContent' in result, false);
});
test('failed postcondition is exposed as an MCP error despite successful dispatch', () => {
  const result = toolResult({ ok: true, data: { delivery: 'sent', verification: 'failed' } });
  assert.equal(result.isError, true);
  assert.equal(JSON.parse(result.content[0].text).delivery, 'sent');
});

test('whole-batch preflight rejects missing targets and wrong expectation types before dispatch', () => {
  const batch = tools.find(tool => tool.name === 'desktop_batch');
  assert.throws(() => validateCall(batch, { commands: [
    { tool: 'desktop_act', arguments: { action: 'set_value', ref: '@existing', text: 'valid' } },
    { tool: 'desktop_act', arguments: { action: 'click' } }
  ] }));
  assert.throws(() => validateCall(batch, { commands: [
    { tool: 'desktop_act', arguments: { action: 'check', ref: '@existing', expect: { property: 'checked', equals: 'yes' } } }
  ] }));
});
test('dynamic state maps reject unknown names and non-boolean filters before native dispatch', () => {
  const find = tools.find(tool => tool.name === 'desktop_find');
  assert.throws(() => validateCall(find, { window_id: 'w', states: { unsupported_state: true } }));
  assert.throws(() => validateCall(find, { window_id: 'w', states: { readonly: 'false' } }));
  assert.throws(() => validateCall(find, { window_id: 'w', states: {} }));
  validateCall(find, { window_id: 'w', automation_id: 'field', states: { readonly: false, enabled: true } });
});
test('secure attention cannot be synthesized and desktop shortcuts require an explicit force flag', () => {
  const act = tools.find(tool => tool.name === 'desktop_act');
  assert.throws(() => validateCall(act, { action: 'press_key', ref: '@field', key: 'Ctrl+Alt+Delete', force: true }));
  assert.throws(() => validateCall(act, { action: 'press_key', ref: '@field', key: 'Meta+L' }));
  assert.throws(() => validateCall(act, { action: 'press_key', ref: '@field', key: 'Cmd+Win+A' }));
  validateCall(act, { action: 'press_key', ref: '@field', key: 'Win+L', force: true });
  validateCall(act, { action: 'press_key', ref: '@field', key: 'Ctrl+A' });
});

test('batch images are mapped once and launch/gesture conflicts fail before dispatch', () => {
  const batch = toolResult({ ok: true, data: { results: [{ ok: true, data: { image: 'first-png' } }, { ok: true, data: { image: 'second-png' } }] } });
  const data = JSON.parse(batch.content[0].text);
  assert.equal(data.results[0].data.image_index, 0);
  assert.equal(data.results[1].data.image_index, 1);
  assert.deepEqual(batch.content.slice(1).map(item => item.data), ['first-png', 'second-png']);
  assert.equal(batch.content[0].text.includes('first-png'), false);
  const system = tools.find(tool => tool.name === 'desktop_system');
  assert.throws(() => validateCall(system, { operation: 'launch', app: 'test\0.exe' }));
  assert.throws(() => validateCall(system, { operation: 'launch', app: 'browser.exe', args: ['--headless'], activate: true }));
  const act = tools.find(tool => tool.name === 'desktop_act');
  assert.throws(() => validateCall(act, { action: 'click', ref: '@r', modifiers: ['ctrl', 'ctrl'] }));
  assert.throws(() => validateCall(act, { action: 'drag', ref: '@r', to_ref: '@other', to_x: 2 }));
});

test('desktop click_mark, auto_scroll, observe_after, and annotate capture contracts validate strictly', () => {
  const act = tools.find(tool => tool.name === 'desktop_act');
  const capture = tools.find(tool => tool.name === 'desktop_capture');
  validateCall(act, { action: 'click_mark', window_id: 'w', capture_id: 'c1', mark: 3, modifiers: ['ctrl'], observe_after: 'diff', settle_ms: 100 });
  validateCall(act, { action: 'click', ref: '@r', auto_scroll: true, observe_after: 'snapshot' });
  assert.throws(() => validateCall(act, { action: 'click_mark', window_id: 'w', capture_id: 'c1' }));
  assert.throws(() => validateCall(act, { action: 'click_mark', window_id: 'w', capture_id: 'c1', mark: 1, ref: '@r' }));
  assert.throws(() => validateCall(act, { action: 'click', ref: '@r', mark: 1 }));
  validateCall(capture, { window_id: 'w', annotate: true, max_marks: 25 });
  assert.throws(() => validateCall(capture, { display_id: '\\\\.\\DISPLAY1', annotate: true }));
});

test('window-scoped keyboard input and desktop_find interactive_only default align with native execution', () => {
  const act = tools.find(tool => tool.name === 'desktop_act');
  const find = tools.find(tool => tool.name === 'desktop_find');
  validateCall(act, { action: 'type_text', window_id: 'w', text: 'hello canvas' });
  validateCall(act, { action: 'press_key', window_id: 'w', key: 'Enter' });
  assert.throws(() => validateCall(act, { action: 'type_text', text: 'missing target' }));
  assert.throws(() => validateCall(act, { action: 'press_key', key: 'Enter' }));
  assert.equal(find.inputSchema.properties.interactive_only.default, false);
});

test('v1.2 local Windows OCR, click_ocr, hybrid capture, ocr_wait, and window tiling contracts validate strictly', () => {
  assert.equal(tools.length, 20);
  const read = tools.find(tool => tool.name === 'desktop_read');
  const act = tools.find(tool => tool.name === 'desktop_act');
  const capture = tools.find(tool => tool.name === 'desktop_capture');
  const query = tools.find(tool => tool.name === 'desktop_query');
  const system = tools.find(tool => tool.name === 'desktop_system');

  validateCall(read, { operation: 'ocr', window_id: 'w', granularity: 'word', language: 'auto', max_marks: 80, region: { x: 0, y: 0, width: 200, height: 100 } });
  validateCall(read, { operation: 'ocr', root_ref: '@canvas' });
  for (const bad of [
    { operation: 'ocr' },
    { operation: 'ocr', window_id: 'w', reader_id: 'r' },
    { operation: 'snapshot', window_id: 'w', granularity: 'word' },
    { operation: 'snapshot', window_id: 'w', max_marks: 20 }
  ]) assert.throws(() => validateCall(read, bad));

  validateCall(act, { action: 'click_ocr', window_id: 'w', text: 'Save Changes', exact: false, index: 1, observe_after: 'diff' });
  validateCall(act, { action: 'click_ocr', window_id: 'w', capture_id: 'c1', text: 'OK' });
  for (const bad of [
    { action: 'click_ocr', window_id: 'w' },
    { action: 'click_ocr', ref: '@r', text: 'OK' },
    { action: 'click', ref: '@r', index: 0 },
    { action: 'click', ref: '@r', language: 'en-US' }
  ]) assert.throws(() => validateCall(act, bad));

  validateCall(capture, { window_id: 'w', annotate: true, include_ocr: true, language: 'auto', max_marks: 40 });
  assert.throws(() => validateCall(capture, { window_id: 'w', include_ocr: true }));
  assert.throws(() => validateCall(capture, { window_id: 'w', language: 'en-US' }));

  validateCall(query, { operation: 'ocr_wait', window_id: 'w', text: 'Ready', exact: false, language: 'auto' });
  validateCall(query, { operation: 'text_wait', window_id: 'w', text: 'Ready', source: 'ocr' });
  assert.throws(() => validateCall(query, { operation: 'ocr_wait', text: 'Ready' }));
  assert.throws(() => validateCall(query, { operation: 'get', ref: '@r', source: 'ocr' }));

  validateCall(system, { operation: 'snap_left', window_id: 'w' });
  validateCall(system, { operation: 'snap_right', window_id: 'w', display_id: '\\\\.\\DISPLAY1' });
  validateCall(system, { operation: 'center_window', window_id: 'w', width: 900, height: 650 });
  validateCall(system, { operation: 'set_topmost', window_id: 'w', topmost: true });
  assert.throws(() => validateCall(system, { operation: 'set_topmost', window_id: 'w' }));
  assert.throws(() => validateCall(system, { operation: 'snap_left', window_id: 'w', topmost: true }));
});

test('v1.3 non-destructive paste, select_text, background UIA, and compact tree contracts validate strictly', () => {
  const observe = tools.find(tool => tool.name === 'desktop_observe');
  const act = tools.find(tool => tool.name === 'desktop_act');

  validateCall(observe, { window_id: 'w', format: 'tree', depth: 4 });
  validateCall(observe, { window_id: 'w', format: 'items' });
  assert.throws(() => validateCall(observe, { window_id: 'w', format: 'xml' }));

  validateCall(act, { action: 'paste', ref: '@edit1', text: 'Hello World', html: '<b>Hello</b> World' });
  validateCall(act, { action: 'paste', window_id: 'w', text: 'Canvas paste' });
  for (const badPaste of [
    { action: 'paste', text: 'no target' },
    { action: 'paste', ref: '@edit1' },
    { action: 'paste', ref: '@edit1', text: 'bad\0null' },
    { action: 'paste', ref: '@edit1', text: 'ok', html: 'bad\0html' },
    { action: 'type_text', ref: '@edit1', text: 'hi', html: '<b>nope</b>' }
  ]) assert.throws(() => validateCall(act, badPaste));

  validateCall(act, { action: 'select_text', ref: '@doc1', text: 'target phrase', prefix: 'before ', suffix: ' after' });
  for (const badSel of [
    { action: 'select_text', window_id: 'w', text: 'needs ref' },
    { action: 'select_text', ref: '@doc1', text: '' },
    { action: 'click', ref: '@doc1', prefix: 'nope' },
    { action: 'paste', ref: '@doc1', text: 'ok', suffix: 'nope' }
  ]) assert.throws(() => validateCall(act, badSel));

  for (const okBg of [
    { action: 'click', ref: '@btn', background: true },
    { action: 'set_value', ref: '@inp', text: 'silent', background: true },
    { action: 'toggle', ref: '@chk', background: true },
    { action: 'scroll', ref: '@list', direction: 'down', background: true }
  ]) validateCall(act, okBg);

  for (const badBg of [
    { action: 'right_click', ref: '@btn', background: true },
    { action: 'type_text', ref: '@inp', text: 'hi', background: true },
    { action: 'click', ref: '@btn', button: 'right', background: true },
    { action: 'click', ref: '@btn', modifiers: ['ctrl'], background: true },
    { action: 'click', ref: '@btn', count: 2, background: true }
  ]) assert.throws(() => validateCall(act, badBg));
});
