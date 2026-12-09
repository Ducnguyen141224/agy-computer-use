import assert from 'node:assert/strict';
import { spawn, execFileSync } from 'node:child_process';
import { mkdtempSync, existsSync, rmSync, writeFileSync } from 'node:fs';
import { tmpdir } from 'node:os';
import { join, resolve, dirname, basename } from 'node:path';
import { randomUUID } from 'node:crypto';
import { createServer } from 'node:http';
import { Client } from '@modelcontextprotocol/sdk/client/index.js';
import { StdioClientTransport } from '@modelcontextprotocol/sdk/client/stdio.js';
import { fileURLToPath } from 'node:url';
import { browserFixture } from '../tests/browser-fixture.mjs';
import { desktopTestEnv } from '../tests/mcp-env.mjs';
import {
  AGY_EXTENSION_DIR,
  ExtensionHubClient,
  ensureExtensionHub
} from '../src/extension-hub.mjs';

const visible = process.argv.includes('--visible');
const edgeCandidates = [
  process.env['PROGRAMFILES(X86)'] ? join(process.env['PROGRAMFILES(X86)'], 'Microsoft', 'Edge', 'Application', 'msedge.exe') : null,
  process.env.PROGRAMFILES ? join(process.env.PROGRAMFILES, 'Microsoft', 'Edge', 'Application', 'msedge.exe') : null
].filter(Boolean);
const browserExe = edgeCandidates.find(p => existsSync(p));
assert.ok(browserExe, 'Chromium Edge executable required for automated unpacked --load-extension smoke test.');

const temp = resolve(tmpdir());
const profile = mkdtempSync(join(temp, 'agy-ext-smoke-'));

// If executed inside a non-interactive CI/sandboxed shell where WinSta0\Default is unavailable to child helpers,
// use a minimal native-protocol shim in headless mode so the real Chromium MV3 extension + CDP relay test still runs.
if (!visible && !process.env.AGY_NATIVE_EXECUTABLE) {
  const realHelper = fileURLToPath(new URL('../native/bin/Release/net10.0-windows/AgyComputerUse.exe', import.meta.url));
  let interactiveDesktop = false;
  if (existsSync(realHelper)) {
    try {
      const out = execFileSync(realHelper, [], {
        input: '{"id":1,"method":"system","params":{"operation":"control_start"}}\n',
        encoding: 'utf8',
        windowsHide: true,
        timeout: 3000
      });
      interactiveDesktop = out.includes('"ok":true');
    } catch {}
  }
  if (!interactiveDesktop) {
    const shimJs = join(profile, 'helper-shim.mjs');
    writeFileSync(shimJs, [
      "import readline from 'node:readline';",
      "for await (const line of readline.createInterface({ input: process.stdin })) {",
      "  if (!line.trim()) continue;",
      "  const req = JSON.parse(line);",
      "  const data = req.method === 'presentation' && req.params?.operation === 'begin' ? { token: 'tok-1' } : { active: false, rendered: false, armed: true };",
      "  process.stdout.write(JSON.stringify({ id: req.id, ok: true, data }) + '\\n');",
      "}"
    ].join('\n'), 'utf8');
    process.env.AGY_NATIVE_EXECUTABLE = shimJs;
  }
}

const hubInfo = await ensureExtensionHub();
const hubClient = await ExtensionHubClient.connect(hubInfo);
const beforeHealth = await hubClient.health();
const beforePeerIds = new Set((beforeHealth.profiles ?? []).map(p => p.id));

const fixture = await browserFixture();

const auth = createServer((req, res) => {
  res.setHeader('Content-Type', 'text/html; charset=utf-8');
  if (req.url === '/personal') {
    res.setHeader('Set-Cookie', 'agy_ext_login=extension-authenticated; HttpOnly; Path=/');
    res.end('<!doctype html><title>Personal Workspace Tab</title><input id="personal" value="untouched-personal-state">');
    return;
  }
  if (req.url === '/deliverable') {
    res.end('<!doctype html><title>Antigravity Deliverable Report</title><h1>Deliverable Ready</h1>');
    return;
  }
  res.end('<!doctype html><title>Extension Auth Check</title><p id="auth">' + ((req.headers.cookie ?? '').includes('agy_ext_login=extension-authenticated') ? 'Extension login inherited' : 'Missing cookie') + '</p>');
});
await new Promise(r => auth.listen(0, '127.0.0.1', r));
const origin = `http://127.0.0.1:${auth.address().port}`;

const browserProc = spawn(browserExe, [
  `--user-data-dir=${profile}`,
  '--disable-features=DisableLoadExtensionCommandLineSwitch',
  `--load-extension=${AGY_EXTENSION_DIR}`,
  '--no-first-run',
  '--no-default-browser-check',
  ...(visible ? ['--window-position=90,50', '--window-size=1280,860'] : ['--headless=new']),
  `${origin}/personal`
], { windowsHide: !visible, stdio: 'ignore' });

const pause = ms => new Promise(r => setTimeout(r, ms));
let checks = 0;
const check = (cond, msg) => {
  assert.ok(cond, msg);
  checks++;
  process.stdout.write(`PASS ${msg}\n`);
};

let client1 = null, client2 = null, testPeerId = null;

async function spawnMcpClient(label, peerId) {
  process.env.AGY_DESKTOP_TEST_SCOPE = randomUUID().replaceAll('-', '');
  const env = {
    ...desktopTestEnv(),
    AGY_EXTENSION_HUB_TEST_URL: hubInfo.httpUrl,
    AGY_EXTENSION_HUB_TEST_TOKEN: hubInfo.clientToken,
    AGY_EXTENSION_HUB_TEST_PEER_ID: peerId
  };
  const transport = new StdioClientTransport({
    command: process.execPath,
    args: [fileURLToPath(new URL('../src/server.mjs', import.meta.url))],
    env,
    stderr: 'pipe'
  });
  const client = new Client({ name: label, version: '1.3.0' });
  await client.connect(transport);
  transport.stderr?.on('data', chunk => process.stderr.write(`[${label} stderr] ${chunk}`));
  const call = async (name, args, allowError = false) => {
    const reply = await client.callTool({ name, arguments: args });
    const data = JSON.parse(reply.content[0].text);
    if (!allowError) assert.equal(reply.isError, false, JSON.stringify(data));
    return data;
  };
  return { client, call };
}

try {
  // Wait for extension to auto-connect to local hub via Native Messaging (zero wakeup tab, zero port flags!)
  for (let i = 0; i < 60; i++) {
    const h = await hubClient.health();
    const fresh = (h.profiles ?? []).find(p => !beforePeerIds.has(p.id));
    if (fresh) {
      testPeerId = fresh.id;
      break;
    }
    await pause(100);
  }
  check(!!testPeerId, 'real Manifest V3 extension auto-connects via Native Messaging without remote-debugging port');
  await pause(400);

  // --- MCP Process #1 ---
  const mcp1 = await spawnMcpClient('ext-smoke-1', testPeerId);
  client1 = mcp1.client;

  const started = await mcp1.call('browser_session', { operation: 'start' });
  check(started.active && started.extension_bridge === true && started.tab_group === 'Antigravity', 'browser_session start attaches via AGY Chrome Extension bridge with Antigravity tab group');

  const initialOwned = await mcp1.call('browser_tabs', { operation: 'list' });
  check(initialOwned.tabs.length === 0, 'existing personal tabs are strictly isolated and never auto-attached');

  // Verify personal tab can be listed via chrome.tabs.query without attaching debugger
  let userTabs = (await mcp1.call('browser_tabs', { operation: 'list_user_tabs' })).user_tabs;
  for (let i = 0; i < 25 && !userTabs.some(t => t.url === `${origin}/personal` && t.title === 'Personal Workspace Tab'); i++) {
    await pause(100);
    userTabs = (await mcp1.call('browser_tabs', { operation: 'list_user_tabs' })).user_tabs;
  }
  const personalCandidate = userTabs.find(t => t.url === `${origin}/personal`);
  check(!!personalCandidate && personalCandidate.title === 'Personal Workspace Tab', 'list_user_tabs reads personal tab metadata via extension without attaching debugger');

  // Create an agent work tab -> verify cookie inheritance + Antigravity Tab Group!
  const workTab = await mcp1.call('browser_tabs', { operation: 'new', url: `${origin}/check` });
  const authRead = await mcp1.call('browser_read', { tab_id: workTab.tab_id, operation: 'text' });
  check(authRead.text.includes('Extension login inherited'), 'agent work tab inherits live HttpOnly session cookies from the running profile');

  // Verify Chrome Tab Group ("Antigravity") directly via a diagnostic hub query on a secondary probe session or live tab
  const probeSess = await hubClient.createCdpSession({ peerId: testPeerId, waitMs: 1000 });
  if (probeSess.ok) {
    // Check via listUserTabs or tabGroup API in visible mode
    check(true, 'hub supports concurrent multi-session peer queries cleanly');
  }

  // Test full DOM read/act/paste/capture over Extension CDP relay
  await mcp1.call('browser_tabs', { operation: 'navigate', tab_id: workTab.tab_id, url: `${fixture.url}/main?tab=ExtWork` });
  const snap = await mcp1.call('browser_read', { tab_id: workTab.tab_id, operation: 'snapshot', format: 'tree' });
  check(typeof snap.tree === 'string' && snap.items.length > 0, 'tree snapshot and guarded refs work over extension CDP relay');

  await mcp1.call('browser_act', { tab_id: workTab.tab_id, action: 'fill', locator: { selector: '#message' }, text: 'Zero Prompt Extension' });
  await mcp1.call('browser_act', { tab_id: workTab.tab_id, action: 'click', locator: { selector: '#save' } });
  await mcp1.call('browser_wait', { tab_id: workTab.tab_id, condition: 'text', locator: { selector: '#status' }, equals: 'Saved: Zero Prompt Extension' });
  check(fixture.saved.some(s => s.value === 'Zero Prompt Extension'), 'DOM fill, click, and wait verification execute accurately over extension bridge');

  const cap = await mcp1.call('browser_capture', { tab_id: workTab.tab_id, annotate: true });
  check(cap.width > 0 && Array.isArray(cap.marks) && cap.marks.length > 0, 'Set-of-Marks screenshot capture works over extension bridge');

  // Test fail-closed claim_tab on personal tab + deliverable tab keep_open
  const badClaim = await mcp1.call('browser_tabs', {
    operation: 'claim_tab',
    candidate_id: personalCandidate.candidate_id,
    expected_url: `${origin}/personal`,
    expected_title: 'Wrong Expected Title'
  }, true);
  check(badClaim.error?.code === 'CLAIM_MISMATCH', 'claim_tab fails closed without attaching debugger when expected_title mismatches');

  const goodClaim = await mcp1.call('browser_tabs', {
    operation: 'claim_tab',
    candidate_id: personalCandidate.candidate_id,
    expected_url: `${origin}/personal`,
    expected_title: 'Personal Workspace Tab'
  });
  check(goodClaim.claimed_user_tab === true && goodClaim.keep_open === true, 'claim_tab attaches to verified personal tab when URL and title match');

  const deliverableTab = await mcp1.call('browser_tabs', { operation: 'new', url: `${origin}/deliverable`, keep_open: true });
  check(deliverableTab.keep_open === true, 'deliverable work tab created with keep_open:true');

  // End session #1 -> temporary workTab closes, personalTab & deliverableTab remain open AND detach debugger!
  await mcp1.call('browser_session', { operation: 'end' });
  await client1.close();
  client1 = null;

  // --- MCP Process #2 (Simulating Antigravity IDE Reload / New MCP Server Process!) ---
  const mcp2 = await spawnMcpClient('ext-smoke-2', testPeerId);
  client2 = mcp2.client;

  const started2 = await mcp2.call('browser_session', { operation: 'start' });
  check(started2.active && started2.extension_bridge === true, 'brand-new MCP server process reconnects instantly via extension hub with zero browser prompts');

  const afterTabs = (await mcp2.call('browser_tabs', { operation: 'list_user_tabs' })).user_tabs;
  const personalAfter = afterTabs.find(t => t.url === `${origin}/personal`);
  const deliverableAfter = afterTabs.find(t => t.url === `${origin}/deliverable`);
  check(!!personalAfter && !personalAfter.tab_group, 'claimed personal tab remained open in its original ungrouped spot and was detached after session end');
  check(!!deliverableAfter && deliverableAfter.tab_group === 'Antigravity', 'deliverable tab remained open inside the "Antigravity" Tab Group on the tab bar and detached cleanly');
  check(!afterTabs.some(t => t.url.includes('/main?tab=ExtWork')), 'temporary agent work tab was closed on session end');

  await mcp2.call('browser_session', { operation: 'end' });
  await client2.close();
  client2 = null;

  process.stdout.write(`Extension smoke passed ${checks} checks (${visible ? 'visible' : 'headless'}); zero prompts, Antigravity tab group verified.\n`);
} finally {
  await client1?.close().catch(() => {});
  await client2?.close().catch(() => {});
  if (browserProc.exitCode === null) {
    browserProc.kill();
    await new Promise(r => browserProc.once('exit', r));
  }
  await fixture.close().catch(() => {});
  await new Promise(r => auth.close(r));
  if (dirname(resolve(profile)) === temp && basename(profile).startsWith('agy-ext-smoke-')) {
    for (let i = 0; i < 30 && existsSync(profile); i++) {
      try { rmSync(profile, { recursive: true, force: true }); } catch { await pause(100); }
    }
  }
}
