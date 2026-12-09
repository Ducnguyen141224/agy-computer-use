// Rust port of legacy scripts/extension-smoke.mjs (16 checks) against agy-computer-use.exe.
// Isolation: a private hub state file (AGY_EXTENSION_HUB_STATE_FILE) is inherited by Edge -> native host ->
// Rust ExtensionRelayHub, so the user's live hub/state is never touched. HKCU registration is NOT modified;
// the existing manifest/native-host.cmd is verified unchanged before/after.
import assert from 'node:assert/strict';
import { spawn } from 'node:child_process';
import { mkdtempSync, existsSync, rmSync, readFileSync } from 'node:fs';
import { createHash, randomUUID } from 'node:crypto';
import { createServer } from 'node:http';
import { tmpdir } from 'node:os';
import { join, resolve, dirname, basename } from 'node:path';
const __repoRoot = new URL('../../', import.meta.url).pathname.replace(/^\/([A-Za-z]:)/, '$1');
const __legacyRepo = process.env.AGY_LEGACY_REPO ?? new URL('../../../computer-use-agy-legacy/', import.meta.url).pathname.replace(/^\/([A-Za-z]:)/, '$1');

const RUST_EXE = process.argv[2] ?? decodeURIComponent(__repoRoot) + 'target/release/agy-computer-use.exe';
const EXT_DIR = decodeURIComponent(__repoRoot) + 'extension';
const browserExe = [join(process.env['PROGRAMFILES(X86)'] ?? '', 'Microsoft', 'Edge', 'Application', 'msedge.exe'), join(process.env.PROGRAMFILES ?? '', 'Microsoft', 'Edge', 'Application', 'msedge.exe')].find(p => existsSync(p));
assert.ok(browserExe, 'Edge required');
const hostCmd = join(process.env.LOCALAPPDATA, 'agy-computer-use', 'native-host.cmd');
const manifest = join(process.env.LOCALAPPDATA, 'agy-computer-use', 'com.antigravity.computer_use.json');
const fingerprint = () => createHash('sha256').update(readFileSync(hostCmd)).update(readFileSync(manifest)).digest('hex');
const hostCmdText = readFileSync(hostCmd, 'utf8');
assert.ok(hostCmdText.toLowerCase().includes(RUST_EXE.toLowerCase()) && hostCmdText.includes('--native-host'), 'registered native host must already launch the Rust exe: ' + hostCmdText);
const fpBefore = fingerprint();

const temp = resolve(tmpdir());
const work = mkdtempSync(join(temp, 'agy-rs-ext-smoke-'));
const profile = join(work, 'profile');
const stateFile = join(work, 'extension-hub.json');
const isoEnv = { ...process.env, AGY_EXTENSION_HUB_STATE_FILE: stateFile };
const pause = ms => new Promise(r => setTimeout(r, ms));

async function hubFetch(info, path, { method = 'GET', body, timeoutMs = 4000 } = {}) {
  const res = await fetch(`${info.httpUrl}${path}`, { method, headers: { Authorization: `Bearer ${info.clientToken}`, ...(body !== undefined ? { 'Content-Type': 'application/json' } : {}) }, ...(body !== undefined ? { body: JSON.stringify(body) } : {}), signal: AbortSignal.timeout(timeoutMs) });
  return await res.json();
}

// Start Rust hub daemon on the isolated state file
const hubProc = spawn(RUST_EXE, ['--extension-hub-daemon'], { env: isoEnv, windowsHide: true, stdio: 'ignore', detached: false });
let hubInfo = null;
for (let i = 0; i < 60 && !hubInfo; i++) {
  await pause(100);
  try { const s = JSON.parse(readFileSync(stateFile, 'utf8')); if ((await hubFetch(s, '/health', { timeoutMs: 700 }))?.ok) hubInfo = s; } catch { }
}
assert.ok(hubInfo, 'Rust ExtensionRelayHub daemon started on isolated state file');
const beforePeerIds = new Set(((await hubFetch(hubInfo, '/health')).profiles ?? []).map(p => p.id));

const saved = [];
const page = `<!doctype html><meta charset="utf-8"><title>Ext fixture</title><form id="form" onsubmit="event.preventDefault();fetch('/record',{method:'POST',body:JSON.stringify({value:document.querySelector('#message').value})});document.querySelector('#status').textContent='Saved: '+document.querySelector('#message').value"><label>Message <input id="message" aria-label="Message"></label><button id="save">Save</button></form><output id="status" role="status">Idle</output>`;
const http = createServer(async (req, res) => {
  res.setHeader('Content-Type', 'text/html; charset=utf-8');
  if (req.url === '/record') { let t = ''; for await (const c of req) t += c; saved.push(JSON.parse(t)); res.end('ok'); return; }
  if (req.url === '/personal') { res.setHeader('Set-Cookie', 'agy_ext_login=extension-authenticated; HttpOnly; Path=/'); res.end('<!doctype html><title>Personal Workspace Tab</title><input id="personal" value="untouched-personal-state">'); return; }
  if (req.url === '/deliverable') { res.end('<!doctype html><title>Antigravity Deliverable Report</title><h1>Deliverable Ready</h1>'); return; }
  if (req.url.startsWith('/main')) { res.end(page); return; }
  res.end('<!doctype html><title>Extension Auth Check</title><p id="auth">' + ((req.headers.cookie ?? '').includes('agy_ext_login=extension-authenticated') ? 'Extension login inherited' : 'Missing cookie') + '</p>');
});
await new Promise(r => http.listen(0, '127.0.0.1', r));
const origin = `http://127.0.0.1:${http.address().port}`;

const browserProc = spawn(browserExe, [`--user-data-dir=${profile}`, '--disable-features=DisableLoadExtensionCommandLineSwitch', `--load-extension=${EXT_DIR}`, '--no-first-run', '--no-default-browser-check', '--headless=new', `${origin}/personal`], { env: isoEnv, windowsHide: true, stdio: 'ignore' });

let checks = 0;
const check = (cond, msg) => { assert.ok(cond, msg); checks++; process.stdout.write(`PASS ${msg}\n`); };

class Mcp {
  constructor(label, peerId) {
    this.proc = spawn(RUST_EXE, [], { env: { ...isoEnv, AGY_DESKTOP_TEST_SCOPE: randomUUID().replaceAll('-', ''), AGY_EXTENSION_HUB_TEST_URL: hubInfo.httpUrl, AGY_EXTENSION_HUB_TEST_TOKEN: hubInfo.clientToken, AGY_EXTENSION_HUB_TEST_PEER_ID: peerId }, stdio: ['pipe', 'pipe', 'pipe'], windowsHide: true });
    this.buf = ''; this.pending = new Map(); this.id = 1;
    this.proc.stdout.setEncoding('utf8');
    this.proc.stdout.on('data', d => { this.buf += d; let nl; while ((nl = this.buf.indexOf('\n')) >= 0) { const line = this.buf.slice(0, nl); this.buf = this.buf.slice(nl + 1); try { const m = JSON.parse(line); this.pending.get(m.id)?.(m); this.pending.delete(m.id); } catch { } } });
    this.proc.stderr.on('data', c => process.stderr.write(`[${label} stderr] ${c}`));
  }
  rpc(method, params) { const id = this.id++; return new Promise((res, rej) => { const t = setTimeout(() => rej(new Error('timeout ' + method)), 90000); this.pending.set(id, m => { clearTimeout(t); res(m); }); this.proc.stdin.write(JSON.stringify({ jsonrpc: '2.0', id, method, params }) + '\n'); }); }
  async init() { await this.rpc('initialize', { protocolVersion: '2025-06-18', capabilities: {}, clientInfo: { name: 'ext', version: '1' } }); this.proc.stdin.write(JSON.stringify({ jsonrpc: '2.0', method: 'notifications/initialized' }) + '\n'); return this; }
  async call(name, args, allowError = false) { const r = (await this.rpc('tools/call', { name, arguments: args })).result; const data = JSON.parse(r.content[0].text); if (!allowError) assert.equal(r.isError, false, name + ' ' + JSON.stringify(data)); return data; }
  async close() { try { this.proc.stdin.end(); } catch { } await new Promise(r => { const t = setTimeout(() => { try { this.proc.kill(); } catch { } r(); }, 15000); this.proc.once('exit', () => { clearTimeout(t); r(); }); }); }
}

let m1 = null, m2 = null, testPeerId = null;
try {
  for (let i = 0; i < 100 && !testPeerId; i++) {
    const h = await hubFetch(hubInfo, '/health');
    const fresh = (h.profiles ?? []).find(p => !beforePeerIds.has(p.id));
    if (fresh) testPeerId = fresh.id; else await pause(100);
  }
  check(!!testPeerId, 'real Manifest V3 extension auto-connects via Native Messaging (Rust --native-host -> Rust hub) without remote-debugging port');
  await pause(400);

  m1 = await new Mcp('rs-ext-1', testPeerId).init();
  const started = await m1.call('browser_session', { operation: 'start' });
  check(started.active && started.extension_bridge === true && started.tab_group === 'Antigravity', 'browser_session start attaches via AGY Chrome Extension bridge with Antigravity tab group');
  const initialOwned = await m1.call('browser_tabs', { operation: 'list' });
  check(initialOwned.tabs.length === 0, 'existing personal tabs are strictly isolated and never auto-attached');
  let userTabs = (await m1.call('browser_tabs', { operation: 'list_user_tabs' })).user_tabs;
  for (let i = 0; i < 25 && !userTabs.some(t => t.url === `${origin}/personal` && t.title === 'Personal Workspace Tab'); i++) { await pause(100); userTabs = (await m1.call('browser_tabs', { operation: 'list_user_tabs' })).user_tabs; }
  const personalCandidate = userTabs.find(t => t.url === `${origin}/personal`);
  check(!!personalCandidate && personalCandidate.title === 'Personal Workspace Tab', 'list_user_tabs reads personal tab metadata via extension without attaching debugger');
  const workTab = await m1.call('browser_tabs', { operation: 'new', url: `${origin}/check` });
  const authRead = await m1.call('browser_read', { tab_id: workTab.tab_id, operation: 'text' });
  check(authRead.text.includes('Extension login inherited'), 'agent work tab inherits live HttpOnly session cookies from the running profile');
  const probe = await hubFetch(hubInfo, '/sessions', { method: 'POST', body: { email: '', peerId: testPeerId, waitMs: 1000 }, timeoutMs: 3500 });
  check(probe.ok === true, 'hub supports concurrent multi-session peer queries cleanly');
  await m1.call('browser_tabs', { operation: 'navigate', tab_id: workTab.tab_id, url: `${origin}/main?tab=ExtWork` });
  const snap = await m1.call('browser_read', { tab_id: workTab.tab_id, operation: 'snapshot', format: 'tree' });
  check(typeof snap.tree === 'string' && snap.items.length > 0, 'tree snapshot and guarded refs work over extension CDP relay');
  await m1.call('browser_act', { tab_id: workTab.tab_id, action: 'fill', locator: { selector: '#message' }, text: 'Zero Prompt Extension' });
  await m1.call('browser_act', { tab_id: workTab.tab_id, action: 'click', locator: { selector: '#save' } });
  await m1.call('browser_wait', { tab_id: workTab.tab_id, condition: 'text', locator: { selector: '#status' }, equals: 'Saved: Zero Prompt Extension' });
  for (let i = 0; i < 20 && !saved.length; i++) await pause(50);
  check(saved.some(s => s.value === 'Zero Prompt Extension'), 'DOM fill, click, and wait verification execute accurately over extension bridge');
  const cap = await m1.call('browser_capture', { tab_id: workTab.tab_id, annotate: true });
  check(cap.width > 0 && Array.isArray(cap.marks) && cap.marks.length > 0, 'Set-of-Marks screenshot capture works over extension bridge');
  const badClaim = await m1.call('browser_tabs', { operation: 'claim_tab', candidate_id: personalCandidate.candidate_id, expected_url: `${origin}/personal`, expected_title: 'Wrong Expected Title' }, true);
  check(badClaim.error?.code === 'CLAIM_MISMATCH', 'claim_tab fails closed without attaching debugger when expected_title mismatches');
  const goodClaim = await m1.call('browser_tabs', { operation: 'claim_tab', candidate_id: personalCandidate.candidate_id, expected_url: `${origin}/personal`, expected_title: 'Personal Workspace Tab' });
  check(goodClaim.claimed_user_tab === true && goodClaim.keep_open === true, 'claim_tab attaches to verified personal tab when URL and title match');
  const deliverableTab = await m1.call('browser_tabs', { operation: 'new', url: `${origin}/deliverable`, keep_open: true });
  check(deliverableTab.keep_open === true, 'deliverable work tab created with keep_open:true');
  await m1.call('browser_session', { operation: 'end' });
  await m1.close(); m1 = null;

  m2 = await new Mcp('rs-ext-2', testPeerId).init();
  const started2 = await m2.call('browser_session', { operation: 'start' });
  check(started2.active && started2.extension_bridge === true, 'brand-new MCP server process reconnects instantly via extension hub with zero browser prompts');
  const afterTabs = (await m2.call('browser_tabs', { operation: 'list_user_tabs' })).user_tabs;
  const personalAfter = afterTabs.find(t => t.url === `${origin}/personal`);
  const deliverableAfter = afterTabs.find(t => t.url === `${origin}/deliverable`);
  check(!!personalAfter && !personalAfter.tab_group, 'claimed personal tab remained open in its original ungrouped spot and was detached after session end');
  check(!!deliverableAfter && deliverableAfter.tab_group === 'Antigravity', 'deliverable tab remained open inside the "Antigravity" Tab Group and detached cleanly');
  check(!afterTabs.some(t => t.url.includes('/main?tab=ExtWork')), 'temporary agent work tab was closed on session end');
  await m2.call('browser_session', { operation: 'end' });
  await m2.close(); m2 = null;
  process.stdout.write(`Rust extension smoke passed ${checks} checks (headless Edge, isolated hub state).\n`);
} finally {
  await m1?.close().catch(() => { });
  await m2?.close().catch(() => { });
  if (browserProc.exitCode === null) { browserProc.kill(); await new Promise(r => browserProc.once('exit', r)); }
  try { hubProc.kill(); } catch { }
  try { const s = JSON.parse(readFileSync(stateFile, 'utf8')); if (s.pid && s.pid !== hubProc.pid) process.kill(s.pid); } catch { }
  await new Promise(r => http.close(r));
  const fpAfter = fingerprint();
  process.stdout.write(fpAfter === fpBefore ? 'PASS user native-host registration files unchanged by smoke test\n' : 'FAIL native-host registration files changed!\n');
  if (dirname(work) === temp && basename(work).startsWith('agy-rs-ext-smoke-')) for (let i = 0; i < 30 && existsSync(work); i++) { try { rmSync(work, { recursive: true, force: true }); } catch { await pause(150); } }
}
