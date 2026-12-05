import test from 'node:test';
import assert from 'node:assert/strict';
import { WorkflowRuntime } from '../src/workflow-runtime.mjs';
import { DesktopController } from '../src/desktop-controller.mjs';
import { TaskContext } from '../src/task-context.mjs';
import { toolResult, tools } from '../src/tools.mjs';

test('a stop discovered in another helper permits recovery reads without restarting control', async () => {
  const calls = [];
  const bridge = { generation:1, child:{}, userStopped:false, async request(method, args) {
    calls.push([method,args.operation]);
    if (method === 'system' && args.operation === 'control_start') { this.userStopped = true; return {ok:false,error:{code:'USER_STOPPED'}}; }
    return {ok:true,data:{windows:[]}};
  }, close() {} };
  const controller = new DesktopController(bridge);
  try {
    assert.equal((await controller.request('desktop_windows', {})).ok, true);
    assert.equal(bridge.userStopped, true);
    assert.deepEqual(calls, [['system','control_start'],['windows',undefined]]);
  } finally { controller.close(); }
});

test('QuickJS retains guest state while host globals and Function constructors remain isolated', async () => {
  const runtime = new WorkflowRuntime();
  try {
    const options = { timeout_ms: 2500, dispatch: () => { throw new Error('No desktop API expected'); } };
    const first = await runtime.run('state.value=42; return [typeof process, typeof require, typeof fetch, Function("return typeof process")()];', options);
    assert.equal(first.ok, true); assert.deepEqual(first.value, ['undefined','undefined','undefined','undefined']);
    assert.equal((await runtime.run('return ++state.value;', options)).value, 43);
  } finally { runtime.close(); }
});

test('runtime enforces CPU, heap and output boundaries without blocking the host', async () => {
  for (const code of ['while(true){}', 'let values=[]; while(true) values.push(new Array(20000).fill("memory"));', 'return "x".repeat(16001);', 'return Promise.resolve(1);']) {
    const runtime = new WorkflowRuntime(); const start = Date.now();
    try { const reply = await runtime.run(code, { timeout_ms: 1000, dispatch: () => {} }); assert.equal(reply.ok, false); assert.ok(Date.now() - start < 2500); }
    finally { runtime.close(); }
  }
});

test('task reconciliation cannot substitute an old read for inspection after failure', () => {
  const context = new TaskContext();
  context.record('observe', {}, { ok: true, data: { window_id: 'w', snapshot: 's', complete: true } });
  context.uncertain('act', { action: 'click' }, 'TIMEOUT');
  assert.throws(() => context.command({ operation: 'reconcile', recovery_note: 'Old observation' }, 'default'));
  context.record('query', { operation: 'get' }, { ok: true, data: { value: 'current' } });
  assert.equal(context.command({ operation: 'reconcile', recovery_note: 'Inspected actual result' }, 'default').unresolved_action, null);
});

test('runtime return data cannot impersonate native screenshot artifacts', () => {
  const result = toolResult({ ok: true, data: { result: { image: 'fabricated' }, emitted: [{ image: 'fabricated-too' }], artifacts: [{ image: 'actual-capture' }] } });
  assert.deepEqual(result.content.slice(1).map(item => item.data), ['actual-capture']);
  assert.equal(JSON.parse(result.content[0].text).result.image, 'fabricated');
});

test('controller queue prevents ordinary calls from interleaving a workflow', async () => {
  const calls = [];
  const bridge = { generation: 1, child: {}, async request(method, args) { calls.push(method); if (method === 'session') return { ok: true, data: { session_id: 'default' } }; if (method === 'lease') return { ok: true, data: { token: 'internal', released: true } }; await new Promise(resolve => setTimeout(resolve, 20)); return { ok: true, data: { marker: args.query ?? method } }; }, close() {}, invalidate() {} };
  const controller = new DesktopController(bridge);
  try {
    const run = controller.request('desktop_run', { code: 'desktop.windows({query:"first"}); desktop.windows({query:"second"}); return 1;' });
    const other = controller.request('desktop_windows', { query: 'outside' });
    assert.equal((await run).data.result, 1); await other;
    assert.deepEqual(calls, ['system','session','lease','windows','windows','lease','system','windows']);
  } finally { controller.close(); }
});

test('catalog is immutable and complete for both old and new MCP clients', () => {
  assert.equal(tools.length, 20);
  assert.ok(Object.isFrozen(tools)); assert.ok(Object.isFrozen(tools[0].inputSchema.properties));
  assert.throws(() => tools.reverse());
});

test('cleanup uncertainty cannot be returned as a successful preserved runtime', async () => {
  let invalidated = false;
  const bridge = { generation: 1, child: {}, async request(method, args) { if (method === 'system' && args.operation === 'control_start') return {ok:true,data:{active:true}}; if (method === 'session') return { ok: true, data: { session_id: 'default' } }; return args.operation === 'begin' ? { ok: true, data: { token: 'lease' } } : { ok: false, error: { code: 'LOST_LEASE' } }; }, close() {}, invalidate() { invalidated = true; this.child = null; } };
  const controller = new DesktopController(bridge);
  try { const reply = await controller.request('desktop_run', { code: 'state.test=1; return true;' }); assert.equal(reply.data.verification, 'failed'); assert.equal(reply.data.state_preserved, false); assert.equal(reply.data.error.code, 'LEASE_RELEASE_UNKNOWN'); assert.ok(invalidated); }
  finally { controller.close(); }
});

test('TaskContext compact trims notes and retains at most three verified conditions', () => {
  const context = new TaskContext();
  context.command({ operation: 'update', goal: 'g'.repeat(900), constraints: Array.from({ length: 10 }, (_, i) => `${i}:` + 'c'.repeat(220)), next_step: 'n'.repeat(600) }, 'default');
  for (let i = 0; i < 6; i++) context.record('act', { action: 'click', ref: `@r${i}` }, { ok: true, data: { verification: 'passed' } });
  const compacted = context.command({ operation: 'compact' }, 'default');
  assert.equal(compacted.goal.length, 400);
  assert.equal(compacted.next_step.length, 300);
  assert.equal(compacted.constraints.length, 8);
  assert.ok(compacted.constraints.every(item => item.length <= 160));
  assert.equal(compacted.verified_conditions.length, 3);
  assert.equal(compacted.verified_conditions[0].ref, '@r3');
});

test('WorkflowRuntime blocks code breakout and survives guest JSON tampering', async () => {
  const runtime = new WorkflowRuntime();
  try {
    const options = { timeout_ms: 2500, dispatch: () => { throw new Error('No desktop API expected'); } };
    const breakout = await runtime.run('})(); return "escaped"; (() => {', options);
    assert.equal(breakout.ok, false);
    const tampered = await runtime.run('globalThis.JSON.stringify = () => "hacked"; return { ok: true };', options);
    assert.equal(tampered.ok, true);
    assert.deepEqual(tampered.value, { ok: true });
    const after = await runtime.run('return { preserved: 42 };', options);
    assert.equal(after.ok, true);
    assert.deepEqual(after.value, { preserved: 42 });
  } finally { runtime.close(); }
});

test('desktop_run timeout during first in-flight mutation records uncertainty in recovery', async () => {
  const bridge = {
    generation: 1, child: {}, userStopped: false,
    async request(method, args) {
      if (method === 'system' && args.operation === 'control_start') return { ok: true, data: { active: true } };
      if (method === 'session') return { ok: true, data: { session_id: 'default' } };
      if (method === 'lease') return { ok: true, data: { token: 't', released: true } };
      if (method === 'act') { await new Promise(resolve => setTimeout(resolve, 600)); return { ok: true, data: { delivery: 'sent' } }; }
      return { ok: true, data: {} };
    },
    close() {}, invalidate() {}
  };
  const controller = new DesktopController(bridge);
  try {
    const reply = await controller.request('desktop_run', { code: 'desktop.act({action:"click",ref:"@a"}); return 1;', timeout_ms: 150 });
    assert.equal(reply.data.execution_status, 'failed');
    assert.ok(reply.data.recovery.unresolved_action !== null);
  } finally { controller.close(); }
});

test('desktop_run exposes browser.* in browser scope while blocking desktop.* and lifecycle calls', async () => {
  const bridge = { generation: 1, child: {}, userStopped: false, async request() { return { ok: true, data: {} }; }, close() {} };
  const controller = new DesktopController(bridge);
  controller.browser.scoped = true;
  controller.browser.request = async (name, args) => {
    if (name === 'browser_read') return { ok: true, data: { items: [{ ref: 'b1', role: 'button', name: 'Save' }], controls_complete: true } };
    if (name === 'browser_act') return { ok: true, data: { delivery: 'sent', clicked: args.ref } };
    return { ok: true, data: {} };
  };
  try {
    const okRun = await controller.request('desktop_run', { code: 'const r=browser.read({tab_id:"t1",operation:"snapshot"}); const btn=browser.one(r,{role:"button",name:"Save"}); const res=browser.act({tab_id:"t1",action:"click",ref:btn.ref}); return { ref: btn.ref, clicked: res.clicked };' });
    assert.equal(okRun.ok, true);
    assert.equal(okRun.data.execution_status, 'completed');
    assert.deepEqual(okRun.data.result, { ref: 'b1', clicked: 'b1' });

    const blockedDesktop = await controller.request('desktop_run', { code: 'return desktop.windows({});' });
    assert.equal(blockedDesktop.data.execution_status, 'failed');
    assert.equal(blockedDesktop.data.error.code, 'BROWSER_SCOPE_ACTIVE');

    const blockedLifecycle = await controller.request('desktop_run', { code: 'return browser.session({operation:"end"});' });
    assert.equal(blockedLifecycle.data.execution_status, 'failed');
  } finally { controller.close(); }
});

test('QuickJS v1.1 smart helpers support Vietnamese diacritic folding, ranked selection, shorthands, and error.details', async () => {
  const calls = [];
  const runtime = new WorkflowRuntime();
  try {
    const res = await runtime.run(`
      const obs = {
        complete: true,
        items: [
          { ref: '@1:1', role: 'button', name: 'Tìm kiếm nâng cao', offscreen: true },
          { ref: '@1:2', role: 'button', name: 'Đóng cửa sổ', enabled: false },
          { ref: '@1:3', role: 'button', name: 'Tìm kiếm' },
          { ref: '@1:4', role: 'edit', name: 'Họ và tên', value: '' }
        ]
      };
      const bestSearch = desktop.best(obs, { role: 'button', name: 'tim kiem' });
      const exactField = desktop.one(obs, { role: 'textbox', name: 'ho va ten', exact: false });
      desktop.fill(exactField, 'Nguyễn Đức');
      desktop.click(bestSearch);
      desktop.press('w-100-1-1', 'Enter');

      const bSnap = {
        items: [
          { ref: 'b10', role: 'button', name: 'Đăng bài' },
          { ref: 'b11', role: 'textbox', name: 'Bạn đang nghĩ gì?' }
        ]
      };
      const postBtn = browser.one(bSnap, { role: 'button', name: 'dang bai', exact: false });
      browser.fill('tab-1', bSnap.items[1], 'Xin chào');
      browser.clear('tab-1', 'b11');
      browser.press('tab-1', 'Escape');
      browser.click('tab-1', postBtn);

      let caughtDetails = null;
      try {
        desktop.act({ action: 'click', ref: '@stale' });
      } catch (err) {
        caughtDetails = err.details;
      }
      return {
        folded: desktop.fold('  Đóng   Cửa\\nSổ  '),
        bestRef: bestSearch.ref,
        fieldRef: exactField.ref,
        postRef: postBtn.ref,
        rebindRef: caughtDetails?.rebind_candidates?.[0]?.ref ?? null
      };
    `, {
      timeout_ms: 4000,
      dispatch: async (method, json) => {
        const args = JSON.parse(json);
        calls.push({ method, args });
        if (method === 'act' && args.ref === '@stale') {
          return { ok: false, error: { code: 'STALE_REF', message: 'Stale', details: { delivery: 'not_sent', rebind_candidates: [{ ref: '@1:99', role: 'button', name: 'Tìm kiếm' }] } } };
        }
        return { ok: true, data: { delivery: 'sent', verification: 'passed' } };
      }
    });
    assert.equal(res.ok, true, JSON.stringify(res));
    assert.deepEqual(res.value, {
      folded: 'dong cua so',
      bestRef: '@1:3',
      fieldRef: '@1:4',
      postRef: 'b10',
      rebindRef: '@1:99'
    });
    assert.equal(calls[0].args.action, 'set_value');
    assert.deepEqual(calls[0].args.expect, { property: 'value', equals: 'Nguyễn Đức' });
    assert.equal(calls[2].args.window_id, 'w-100-1-1');
    assert.equal(calls[4].args.action, 'clear');
    assert.deepEqual(calls[5].args.locator, { selector: 'body' });
  } finally {
    runtime.close();
  }
});

test('v1.2 OCR recovery reads, TaskContext reconciliation, and QuickJS OCR/snap/fillForm helpers work cleanly', async () => {
  const context = new TaskContext();
  context.uncertain('act', { action: 'click_ocr', window_id: 'w1', text: 'Run' }, 'TIMEOUT');
  context.record('read', { operation: 'ocr', window_id: 'w1' }, { ok: true, data: { text: 'Canvas Ready', source: 'windows_ocr', window_id: 'w1' } });
  assert.equal(context.command({ operation: 'reconcile', recovery_note: 'Verified via zero-token Windows OCR' }, 'default').unresolved_action, null);

  const stopCalls = [];
  const bridge = {
    generation: 1, child: {}, userStopped: true,
    async request(method, args) { stopCalls.push([method, args.operation]); return { ok: true, data: { text: 'OCR ok', source: 'windows_ocr' } }; },
    close() {}
  };
  const controller = new DesktopController(bridge);
  try {
    const ocrReply = await controller.request('desktop_read', { operation: 'ocr', window_id: 'w-1-1-1' });
    assert.equal(ocrReply.ok, true);
    assert.deepEqual(stopCalls, [['read', 'ocr']]);
  } finally {
    controller.close();
  }

  const calls = [];
  const runtime = new WorkflowRuntime();
  try {
    const res = await runtime.run(`
      const ocrSnap = desktop.ocr('w-10-1-1', { language: 'auto' });
      desktop.clickText('w-10-1-1', 'CANVAS RUN', { exact: true });
      desktop.snap('w-10-1-1', 'right');
      desktop.waitFor({ window_id: 'w-10-1-1', text: 'Done', source: 'ocr' });
      const dForm = desktop.fillForm({
        complete: true,
        items: [
          { ref: '@1:10', role: 'edit', name: 'Họ tên' },
          { ref: '@1:11', role: 'edit', name: 'Email' }
        ]
      }, { 'ho ten': 'Nguyễn Đức', Email: 'duc@example.com' });

      const bOcr = browser.ocr('tab-9');
      browser.clickText('tab-9', 'CANVAS RUN');
      const bForm = browser.fillForm('tab-9', { 'tên đăng nhập': 'ducnguyen' });
      return { dText: ocrSnap.text, bText: bOcr.text, dCount: dForm.count, bCount: bForm.count };
    `, {
      timeout_ms: 4000,
      dispatch: async (method, json) => {
        const args = JSON.parse(json);
        calls.push({ method, args });
        if (method === 'read' && args.operation === 'ocr') return { ok: true, data: { text: 'Desktop OCR', source: 'windows_ocr' } };
        if (method === 'browser:read' && args.operation === 'ocr') return { ok: true, data: { text: 'Browser OCR', source: 'windows_ocr' } };
        if (method === 'browser:read' && args.operation === 'snapshot') return { ok: true, data: { items: [{ ref: 'b1', role: 'textbox', name: 'Tên đăng nhập' }] } };
        return { ok: true, data: { delivery: 'sent', verification: 'passed' } };
      }
    });
    assert.equal(res.ok, true, JSON.stringify(res));
    assert.deepEqual(res.value, { dText: 'Desktop OCR', bText: 'Browser OCR', dCount: 2, bCount: 1 });
    assert.equal(calls[0].args.operation, 'ocr');
    assert.equal(calls[1].args.action, 'click_ocr');
    assert.equal(calls[2].args.operation, 'snap_right');
    assert.equal(calls[3].args.operation, 'ocr_wait');
  } finally {
    runtime.close();
  }
});

test('v1.3 QuickJS stateful bindApp and bindTab handles track diff snapshots, tree, paste, selectText, and deliverable tabs', async () => {
  const calls = [];
  const runtime = new WorkflowRuntime();
  try {
    const res = await runtime.run(`
      const app = desktop.bindApp('notepad');
      const t1 = app.tree({ depth: 4 });
      const d1 = app.observe({ diff: true, depth: 4 });
      app.paste('@1:2', 'Xin chào Antigravity', { html: '<b>Xin chào</b>' });
      app.selectText('@1:2', 'Antigravity', { prefix: 'chào ' });
      app.click('@1:3', { background: true });

      const tab = browser.openTab('https://example.com/editor');
      const bTree = tab.tree({ include_iframes: true });
      tab.paste('b2', 'Rich browser paste', { html: '<i>Rich</i>' });
      tab.selectText('b2', 'browser', { prefix: 'Rich ' });
      tab.markDeliverable();
      return {
        appId: app.id,
        savedSnap: state.__apps[app.id].lastSnapshot,
        treeText: t1.tree,
        tabId: tab.id,
        bTreeText: bTree.tree,
        persistedTab: Boolean(state.__tabs[tab.id])
      };
    `, {
      timeout_ms: 4000,
      dispatch: async (method, json) => {
        const args = JSON.parse(json);
        calls.push({ method, args });
        if (method === 'windows') return { ok: true, data: { windows: [{ id: 'w-77-1-1', app: 'notepad', title: 'Untitled - Notepad', foreground: true }] } };
        if (method === 'observe' && !args.since) return { ok: true, data: { snapshot: 's-101', complete: true, items: [{ ref: '@1:2', role: 'edit', name: 'Text Editor' }], tree: '[@1:2] edit "Text Editor"' } };
        if (method === 'observe' && args.since) return { ok: true, data: { snapshot: 's-102', mode: 'diff', complete: true, items: [] } };
        if (method === 'browser:tabs' && args.operation === 'new') return { ok: true, data: { tab_id: 'tab-77', url: args.url, verification: 'passed' } };
        if (method === 'browser:read' && args.format === 'tree') return { ok: true, data: { items: [{ ref: 'b2', role: 'textbox', name: 'Composer' }], tree: '[b2] textbox "Composer"' } };
        return { ok: true, data: { delivery: 'sent', verification: 'passed' } };
      }
    });
    assert.equal(res.ok, true, JSON.stringify(res));
    assert.deepEqual(res.value, {
      appId: 'w-77-1-1',
      savedSnap: 's-102',
      treeText: '[@1:2] edit "Text Editor"',
      tabId: 'tab-77',
      bTreeText: '[b2] textbox "Composer"',
      persistedTab: true
    });
    assert.equal(calls[1].args.format, 'tree');
    assert.equal(calls[2].args.since, 's-101');
    assert.equal(calls[3].args.action, 'paste');
    assert.equal(calls[3].args.html, '<b>Xin chào</b>');
    assert.equal(calls[4].args.action, 'select_text');
    assert.equal(calls[5].args.background, true);
    assert.equal(calls[7].args.include_iframes, true);
    assert.equal(calls[8].args.action, 'paste');
    assert.equal(calls[9].args.action, 'select_text');
    assert.equal(calls[10].args.operation, 'mark_deliverable');
  } finally {
    runtime.close();
  }
});
