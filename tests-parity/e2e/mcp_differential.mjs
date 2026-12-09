// Differential MCP stdio E2E: original Node `src/server.mjs` vs Rust `agy-computer-use.exe`.
// Legacy tree from AGY_LEGACY_REPO. Both servers run with AGY_DESKTOP_TEST_SCOPE so neither
// touches HKCU / %LOCALAPPDATA% registration. Usage: node mcp_differential.mjs [--rust-exe <path>]
import { spawn } from 'node:child_process';
import { createServer } from 'node:http';
import { randomUUID } from 'node:crypto';
import { readFileSync, existsSync } from 'node:fs';
import { join, dirname } from 'node:path';
import { fileURLToPath } from 'node:url';
const __repoRoot = new URL('../../', import.meta.url).pathname.replace(/^\/([A-Za-z]:)/, '$1');
const __legacyRepo = process.env.AGY_LEGACY_REPO ?? new URL('../../../computer-use-agy-legacy/', import.meta.url).pathname.replace(/^\/([A-Za-z]:)/, '$1');

const here = dirname(fileURLToPath(import.meta.url));
const argIdx = process.argv.indexOf('--rust-exe');
const RUST_EXE = argIdx > 0 ? process.argv[argIdx + 1] : decodeURIComponent(__repoRoot) + 'target/release/agy-computer-use.exe';
const NODE_SERVER = decodeURIComponent(__legacyRepo).replace(/[\\/]?$/, '/') + 'src/server.mjs';
const goldenTools = JSON.parse(readFileSync(join(here, '..', 'fixtures', 'tools_list.json'), 'utf8'));
const goldenGuides = JSON.parse(readFileSync(join(here, '..', 'fixtures', 'resources_guides.json'), 'utf8'));

const chromeCandidates = [
  join(process.env.PROGRAMFILES ?? '', 'Google', 'Chrome', 'Application', 'chrome.exe'),
  join(process.env['PROGRAMFILES(X86)'] ?? '', 'Google', 'Chrome', 'Application', 'chrome.exe'),
  join(process.env.LOCALAPPDATA ?? '', 'Google', 'Chrome', 'Application', 'chrome.exe')
];
const browserChannel = chromeCandidates.some(p => existsSync(p)) ? 'chrome' : 'msedge';

// Deterministic local page used by both runs
const page = `<!doctype html><meta charset="utf-8"><title>AGY Differential</title>
<label>Message <input id="message" aria-label="Message"></label>
<button id="save" onclick="document.querySelector('#status').textContent='Saved: '+document.querySelector('#message').value">Save</button>
<output id="status" role="status">Idle</output>
<input id="editor" aria-label="Editor">
<script>document.querySelector('#editor').addEventListener('paste',e=>{e.preventDefault();e.target.value='PASTED:'+e.clipboardData.getData('text/plain');});</script>`;
const http = createServer((req, res) => { res.setHeader('Content-Type', 'text/html; charset=utf-8'); res.end(page); });
await new Promise(r => http.listen(0, '127.0.0.1', r));
const pageUrl = `http://127.0.0.1:${http.address().port}/`;

class LineClient {
  constructor(label, command, args) {
    this.label = label;
    this.nextId = 1;
    this.pending = new Map();
    this.buf = '';
    this.raw = [];
    const env = { ...process.env, AGY_DESKTOP_TEST_SCOPE: randomUUID().replaceAll('-', '') };
    this.proc = spawn(command, args, { env, stdio: ['pipe', 'pipe', 'pipe'], windowsHide: true });
    this.proc.stdout.setEncoding('utf8');
    this.proc.stdout.on('data', chunk => {
      this.buf += chunk;
      let nl;
      while ((nl = this.buf.indexOf('\n')) >= 0) {
        const line = this.buf.slice(0, nl).replace(/\r$/, '');
        this.buf = this.buf.slice(nl + 1);
        if (!line.trim()) continue;
        this.raw.push(line);
        let msg;
        try { msg = JSON.parse(line); } catch { continue; }
        if (msg.id !== undefined && this.pending.has(msg.id)) {
          const { resolve } = this.pending.get(msg.id);
          this.pending.delete(msg.id);
          resolve(msg);
        }
      }
    });
    this.stderr = '';
    this.proc.stderr.on('data', c => { this.stderr += c; });
  }
  request(method, params, timeoutMs = 60000) {
    const id = this.nextId++;
    const msg = { jsonrpc: '2.0', id, method, ...(params === undefined ? {} : { params }) };
    return new Promise((resolve, reject) => {
      const t = setTimeout(() => { this.pending.delete(id); reject(new Error(`${this.label} timeout on ${method}`)); }, timeoutMs);
      this.pending.set(id, { resolve: v => { clearTimeout(t); resolve(v); } });
      this.proc.stdin.write(JSON.stringify(msg) + '\n');
    });
  }
  notify(method, params) { this.proc.stdin.write(JSON.stringify({ jsonrpc: '2.0', method, ...(params ? { params } : {}) }) + '\n'); }
  async call(name, args, timeoutMs) {
    const r = await this.request('tools/call', { name, arguments: args }, timeoutMs);
    if (r.error) return { rpcError: r.error };
    const res = r.result;
    const types = res.content.map(c => c.type);
    let data = null;
    try { data = JSON.parse(res.content[0].text); } catch { data = res.content[0]?.text; }
    return { isError: res.isError === true, types, data, imageMime: res.content.find(c => c.type === 'image')?.mimeType ?? null };
  }
  async close() {
    try { this.proc.stdin.end(); } catch { }
    await new Promise(r => { const t = setTimeout(() => { try { this.proc.kill(); } catch { } r(); }, 15000); this.proc.once('exit', () => { clearTimeout(t); r(); }); });
  }
}

const errCode = d => d?.error?.code ?? null;

async function scenario(client) {
  const out = {};
  const init = await client.request('initialize', { protocolVersion: '2025-06-18', capabilities: {}, clientInfo: { name: 'parity', version: '1.0.0' } });
  client.notify('notifications/initialized');
  out.init = init.result;
  out.ping = (await client.request('ping')).result;
  out.tools = (await client.request('tools/list', {})).result;
  out.resources = (await client.request('resources/list', {})).result;
  out.guideReads = {};
  for (const r of out.resources.resources) out.guideReads[r.uri] = (await client.request('resources/read', { uri: r.uri })).result;
  const badGuide = await client.request('resources/read', { uri: 'agy://guides/nope' });
  out.badGuide = { hasError: !!badGuide.error, message: badGuide.error?.message ?? null };
  const unknownMethod = await client.request('nonexistent/method', {});
  out.unknownMethod = { code: unknownMethod.error?.code ?? null };

  const c = {};
  c.unknownTool = await client.call('nope_tool', {});
  c.helpCore = await client.call('desktop_help', { topic: 'core' });
  c.helpBad = await client.call('desktop_help', { topic: 'bogus' });
  c.actMissing = await client.call('desktop_act', {});
  c.actBadExtra = await client.call('desktop_act', { action: 'click', ref: 'r1', bogus_field: 1 });
  c.status = await client.call('desktop_system', { operation: 'status' });
  c.controlStatus = await client.call('desktop_system', { operation: 'control_status' });
  c.windows = await client.call('desktop_windows', { limit: 3 });
  c.contextRead = await client.call('desktop_context', { operation: 'read' });
  c.runDesktop = await client.call('desktop_run', { code: 'return 1 + 2;' });
  c.stop = await client.call('desktop_system', { operation: 'control_stop' });
  c.recoveryRead = await client.call('desktop_windows', { limit: 2 });
  c.mutateAfterStop = await client.call('desktop_act', { action: 'click', ref: 'r1' });
  c.resume = await client.call('desktop_system', { operation: 'control_resume' });
  c.resume2 = await client.call('desktop_system', { operation: 'control_resume' });
  c.statusAfterResume = await client.call('desktop_system', { operation: 'control_status' });
  out.calls = c;
  return out;
}

async function browserScenario(client) {
  const out = {};
  await client.request('initialize', { protocolVersion: '2025-06-18', capabilities: {}, clientInfo: { name: 'parity', version: '1.0.0' } });
  client.notify('notifications/initialized');
  const c = {};

  c.bStart = await client.call('browser_session', { operation: 'start', connection: 'isolated', browser: browserChannel, headless: true }, 90000);
  c.scopeBlocked = await client.call('desktop_windows', { limit: 2 });
  c.statusInScope = await client.call('desktop_system', { operation: 'status' });
  c.tabNew = await client.call('browser_tabs', { operation: 'new', url: pageUrl }, 60000);
  const tab = c.tabNew.data?.tab_id;
  c.snap = await client.call('browser_read', { tab_id: tab, operation: 'snapshot', format: 'tree' });
  c.fill = await client.call('browser_act', { tab_id: tab, action: 'fill', locator: { selector: '#message' }, text: 'Parity Tiếng Việt' });
  c.click = await client.call('browser_act', { tab_id: tab, action: 'click', locator: { role: 'button', name: 'Save' } });
  c.waitOk = await client.call('browser_wait', { tab_id: tab, condition: 'text', locator: { selector: '#status' }, equals: 'Saved: Parity Tiếng Việt', timeout_ms: 3000 });
  c.paste = await client.call('browser_act', { tab_id: tab, action: 'paste', locator: { selector: '#editor' }, text: 'clip' });
  c.waitPaste = await client.call('browser_wait', { tab_id: tab, condition: 'value', locator: { selector: '#editor' }, equals: 'PASTED:clip', timeout_ms: 3000 });
  c.waitFail = await client.call('browser_wait', { tab_id: tab, condition: 'text', locator: { selector: '#status' }, equals: 'NEVER', timeout_ms: 300 });
  c.ambiguous = await client.call('browser_act', { tab_id: tab, action: 'click', locator: { role: 'textbox' } });
  c.badUrl = await client.call('browser_tabs', { operation: 'navigate', tab_id: tab, url: 'file:///C:/Windows/win.ini' });
  c.capture = await client.call('browser_capture', { tab_id: tab, annotate: true });
  c.runCaught = await client.call('desktop_run', { code: `try { browser.wait({ tab_id: '${tab}', condition: 'text', locator: { selector: '#status' }, equals: 'NEVER', timeout_ms: 200 }); } catch (e) {} browser.act({ tab_id: '${tab}', action: 'fill', locator: { selector: '#message' }, text: 'MUST_NOT' }); return 1;` }, 60000);
  c.waitNotMutated = await client.call('browser_wait', { tab_id: tab, condition: 'value', locator: { selector: '#message' }, equals: 'Parity Tiếng Việt', timeout_ms: 2000 });
  c.runOk1 = await client.call('desktop_run', { code: `state.n = (state.n ?? 0) + 5; const r = browser.read({ tab_id: '${tab}', operation: 'text' }); return { n: state.n, has: r.text.includes('Saved') };` }, 60000);
  c.runOk2 = await client.call('desktop_run', { code: 'state.n += 1; return state.n;' }, 60000);
  c.runLifecycle = await client.call('desktop_run', { code: "browser.session({ operation: 'end' }); return 1;" }, 60000);
  c.tabsList = await client.call('browser_tabs', { operation: 'list' });
  c.bEnd = await client.call('browser_session', { operation: 'end' }, 60000);
  c.afterEnd = await client.call('browser_tabs', { operation: 'list' });
  c.controlEnd = await client.call('desktop_system', { operation: 'control_end' });
  out.calls = c;
  return out;
}

const results = {};
for (const [label, cmd, args] of [
  ['node', process.execPath, [NODE_SERVER]],
  ['rust', RUST_EXE, []]
]) {
  const client = new LineClient(label, cmd, args);
  try {
    results[label] = await scenario(client);
    await client.close();
    const client2 = new LineClient(label + '-b', cmd, args);
    try { const b = await browserScenario(client2); Object.assign(results[label].calls, b.calls); } finally { await client2.close(); }
  } catch (e) {
    results[label] = { fatal: String(e?.stack ?? e), stderr: client.stderr.slice(-2000) };
  } finally {
    await client.close();
  }
}
http.close();

let pass = 0, fail = 0;
const lines = [];
const check = (ok, msg, extra = '') => { if (typeof ok === 'function') { try { ok = ok(); } catch (e) { ok = false; extra = 'threw ' + e.message + ' ' + extra; } } if (typeof extra === 'function') { try { extra = extra(); } catch (e) { extra = 'extra threw ' + e.message; } } if (ok) { pass++; lines.push(`PASS ${msg}`); } else { fail++; lines.push(`FAIL ${msg}${extra ? ' :: ' + extra : ''}`); } };
const N = results.node, R = results.rust;
if (N.fatal || R.fatal) {
  console.log(JSON.stringify({ nodeFatal: N.fatal, rustFatal: R.fatal, rustStderr: R.stderr, nodeStderr: N.stderr }, null, 2));
  process.exit(2);
}
const j = v => JSON.stringify(v);

// Protocol-level golden checks
check(R.init.instructions === goldenTools.server.instructions, 'initialize.instructions byte-identical to golden');
check(N.init.instructions === R.init.instructions, 'initialize.instructions node == rust');
check(R.init.serverInfo?.name === 'agy-computer-use' && R.init.serverInfo?.version === N.init.serverInfo?.version, 'serverInfo name/version match', j([N.init.serverInfo, R.init.serverInfo]));
check(j(R.init.capabilities) === j(N.init.capabilities), 'capabilities match', j([N.init.capabilities, R.init.capabilities]));
check(R.init.protocolVersion === N.init.protocolVersion, 'negotiated protocolVersion match', j([N.init.protocolVersion, R.init.protocolVersion]));
check(j(R.ping) === j(N.ping), 'ping result match');
check(R.tools.tools.length === 20 && j(R.tools.tools) === j(goldenTools.tools), 'tools/list 20 tools byte-identical to golden');
check(j(R.tools) === j(N.tools), 'tools/list node == rust');
check(j(R.resources) === j(N.resources) && R.resources.resources.length === 11, 'resources/list 11 guides node == rust');
check(Object.keys(R.guideReads).every(u => j(R.guideReads[u]) === j(N.guideReads[u])), 'resources/read all 11 guides node == rust');
check(Object.keys(goldenGuides.resources_read).every(u => j(R.guideReads[u]) === j(goldenGuides.resources_read[u])) && j(R.resources.resources) === j(goldenGuides.resources_list.resources ?? goldenGuides.resources_list), 'resources list/read byte-identical to golden fixture');
check(R.badGuide.hasError && N.badGuide.hasError && R.badGuide.message === N.badGuide.message, 'unknown guide error parity', j([N.badGuide, R.badGuide]));
check(R.unknownMethod.code === N.unknownMethod.code, 'unknown JSON-RPC method error code parity', j([N.unknownMethod, R.unknownMethod]));

// Tool-call parity
const fieldSet = d => (d && typeof d === 'object') ? Object.keys(d).sort().join(',') : typeof d;
for (const key of Object.keys(N.calls)) {
  const n = N.calls[key], r = R.calls[key];
  const sameErr = (n.isError === r.isError) && errCode(n.data) === errCode(r.data);
  const sameTypes = j(n.types) === j(r.types);
  check(sameErr && sameTypes, `call ${key}: isError/code/content-types parity`, j({ node: { isError: n.isError, code: errCode(n.data), types: n.types, msg: n.data?.error?.message }, rust: { isError: r.isError, code: errCode(r.data), types: r.types, msg: r.data?.error?.message } }));
}
// Exact message parity for validation failures
for (const key of ['unknownTool', 'helpBad', 'actMissing', 'actBadExtra', 'badUrl', 'mutateAfterStop', 'scopeBlocked']) {
  const n = N.calls[key].data?.error, r = R.calls[key].data?.error;
  check(n?.message === r?.message, `call ${key}: exact error message parity`, j([n?.message, r?.message]));
}
// Semantic checks on Rust
const rc = R.calls, nc = N.calls;
check(() => j(rc.helpCore.data) === j(nc.helpCore.data), 'desktop_help core payload identical');
check(() => fieldSet(rc.status.data) === fieldSet(nc.status.data), 'desktop_system status key-set identical', () => j([fieldSet(nc.status.data), fieldSet(rc.status.data)]));
check(() => rc.status.data.accessibility === nc.status.data.accessibility && rc.status.data.ocr_available === nc.status.data.ocr_available, 'status accessibility/ocr parity', () => j([nc.status.data.accessibility, rc.status.data.accessibility, nc.status.data.ocr_languages, rc.status.data.ocr_languages]));
check(() => j(rc.contextRead.data) === j(nc.contextRead.data), 'desktop_context read identical', () => j([nc.contextRead.data, rc.contextRead.data]));
check(() => rc.bStart.data?.active === true && fieldSet(rc.bStart.data) === fieldSet(nc.bStart.data), 'browser_session start summary key-set parity', () => j([fieldSet(nc.bStart.data), fieldSet(rc.bStart.data)]));
check(() => typeof rc.snap.data?.tree === 'string' && rc.snap.data.items.length === nc.snap.data.items.length, 'snapshot tree + same item count', () => j([nc.snap.data?.items?.length, rc.snap.data?.items?.length]));
check(() => j(rc.snap.data.items.map(i => [i.role, i.name])) === j(nc.snap.data.items.map(i => [i.role, i.name])), 'snapshot items role/name identical', () => j([nc.snap.data.items.map(i => [i.role, i.name]), rc.snap.data.items.map(i => [i.role, i.name])]));
check(() => rc.snap.data.tree.replace(/\[b\d+\]/g, '[b]') === nc.snap.data.tree.replace(/\[b\d+\]/g, '[b]'), 'snapshot tree text identical modulo ref ids', () => j([nc.snap.data.tree, rc.snap.data.tree]));
check(() => rc.waitOk.data?.verification === 'passed' && rc.waitPaste.data?.verification === 'passed', 'fill/click/paste verified via browser_wait');
check(() => rc.waitFail.isError === true && rc.waitFail.data?.verification === 'failed', 'verification:"failed" maps to isError:true');
check(() => rc.capture.types.length === 2 && rc.capture.types[1] === 'image' && rc.capture.imageMime === 'image/png' && rc.capture.data.image === undefined, 'capture: base64 stripped from JSON text + single image block');
check(() => fieldSet(rc.capture.data) === fieldSet(nc.capture.data), 'capture JSON key-set parity', () => j([fieldSet(nc.capture.data), fieldSet(rc.capture.data)]));
check(() => rc.runCaught.isError === true && rc.runCaught.data?.execution_status === 'failed' && rc.runCaught.data?.steps === nc.runCaught.data?.steps, 'caught workflow failure halts (isError, same steps)', () => j([nc.runCaught.data, rc.runCaught.data]));
check(() => rc.waitNotMutated.data?.verification === 'passed', 'post-catch mutation never executed');
check(() => j(rc.runOk1.data?.result) === j(nc.runOk1.data?.result) && rc.runOk2.data?.result === nc.runOk2.data?.result, 'browser workflow state persistence parity', () => j([nc.runOk1.data?.result, rc.runOk1.data?.result, nc.runOk2.data?.result, rc.runOk2.data?.result]));
check(() => fieldSet(rc.runOk1.data) === fieldSet(nc.runOk1.data), 'workflow completed payload key-set parity', () => j([fieldSet(nc.runOk1.data), fieldSet(rc.runOk1.data)]));
check(() => rc.runLifecycle.data?.error?.message === nc.runLifecycle.data?.error?.message, 'workflow lifecycle guard message parity', () => j([nc.runLifecycle.data?.error, rc.runLifecycle.data?.error]));

console.log(lines.join('\n'));
console.log(`\nDifferential MCP E2E: ${pass} passed, ${fail} failed (browser channel: ${browserChannel}).`);
process.exit(fail ? 1 : 0);
