// Differential CLI parity: original `node src/cli.mjs` (+ .NET daemon) vs Rust `agy-computer-use.exe` CLI (+ Rust daemon).
import { spawnSync } from 'node:child_process';
import { randomUUID } from 'node:crypto';
const __repoRoot = new URL('../../', import.meta.url).pathname.replace(/^\/([A-Za-z]:)/, '$1');
const __legacyRepo = process.env.AGY_LEGACY_REPO ?? new URL('../../../computer-use-agy-legacy/', import.meta.url).pathname.replace(/^\/([A-Za-z]:)/, '$1');

const RUST_EXE = process.argv[2] ?? decodeURIComponent(__repoRoot) + 'target/release/agy-computer-use.exe';
const NODE_CLI = decodeURIComponent(__legacyRepo).replace(/[\\/]?$/, '/') + 'src/cli.mjs';
const pipes = { node: `agy-cli-par-n-${randomUUID().slice(0, 8)}`, rust: `agy-cli-par-r-${randomUUID().slice(0, 8)}` };

function run(label, argv, input) {
  const [cmd, base] = label === 'node' ? [process.execPath, [NODE_CLI]] : [RUST_EXE, []];
  const r = spawnSync(cmd, [...base, ...argv], { input, windowsHide: true, timeout: 30000, maxBuffer: 64 * 1024 * 1024 });
  const text = r.stdout.toString('utf8');
  let json = null;
  try { json = JSON.parse(text.trim().split('\n').pop()); } catch { }
  return { code: r.status, text, json, bytes: r.stdout };
}

const cases = [
  ['help', ['help']],
  ['help2', ['--help']],
  ['status1', ['status', '--json', '{}']],
  ['status2', ['status']],
  ['listWindows', ['list-windows', '--json', '{"limit":2}']],
  ['snapshot', ['snapshot', '--window-id', 'w-nope']],
  ['unknown', ['frobnicate']],
  ['runRejected', ['run', '--code', 'return 1']],
  ['contextRejected', ['context', '--operation', 'read']],
  ['badJson', ['status', '--json', '{bad']],
  ['badArg', ['act', '--json', '{"action":"click","ref":"r1","bogus":1}']],
  ['setValueStdin', ['set-value', 'r-missing', '--stdin'], 'literal $(not-a-command) `bt`\nTiếng Việt'],
  ['getMissing', ['get', 'r-missing', '--property', 'value']],
  ['screenshotPng', ['screenshot', '--window-id', 'w-nope', '--png']],
  ['batchBad', ['batch', '--json', '{"commands":[{"tool":"desktop_act","arguments":{"action":"press_key","ref":"r1","key":"NotAKey"}}]}']],
  ['sessionInfo', ['session']],
  ['sessionReset', ['session', 'reset']],
  ['controlStatus', ['control-status']],
  ['typedNumber', ['windows', '--limit', '3']],
  ['typedBool', ['windows', '--limit', 'abc']],
  ['daemonStop', ['daemon-stop']],
  ['daemonStopAgain', ['daemon-stop']]
];

const res = { node: {}, rust: {} };
for (const label of ['node', 'rust']) {
  for (const [name, argv, input] of cases) {
    const withPipe = name.startsWith('help') ? argv : [...argv, '--pipe', pipes[label]];
    res[label][name] = run(label, withPipe, input);
  }
}

let pass = 0, fail = 0;
const out = [];
const j = v => JSON.stringify(v);
const check = (ok, msg, extra = '') => { ok ? pass++ : fail++; out.push(`${ok ? 'PASS' : 'FAIL'} ${msg}${ok || !extra ? '' : ' :: ' + extra}`); };
const N = res.node, R = res.rust;
const strip = v => { if (!v || typeof v !== 'object') return v; const c = Array.isArray(v) ? [] : {}; for (const [k, x] of Object.entries(v)) { if (['process_id', 'elapsed_ms', 'os_build', 'session_id', 'version'].includes(k)) continue; c[k] = strip(x); } return c; };

check(N.help.text === R.help.text && N.help.code === R.help.code, 'help text byte-identical + exit code');
check(N.help2.text === R.help2.text, '--help text byte-identical');
check(R.status1.json?.ok === true && R.status2.json?.data?.process_id === R.status1.json?.data?.process_id, 'Rust: separate CLI invocations share the same live daemon');
check(N.status1.json?.ok === R.status1.json?.ok && j(Object.keys(N.status1.json?.data ?? {}).sort()) === j(Object.keys(R.status1.json?.data ?? {}).sort()), 'status key-set parity', j([Object.keys(N.status1.json?.data ?? {}).sort(), Object.keys(R.status1.json?.data ?? {}).sort()]));
for (const [name] of cases) {
  if (name.startsWith('help') || name.startsWith('status')) continue;
  const n = N[name], r = R[name];
  const nErr = n.json?.error, rErr = r.json?.error;
  check(n.code === r.code && n.json?.ok === r.json?.ok && nErr?.code === rErr?.code && nErr?.message === rErr?.message,
    `${name}: exit/ok/error code+message parity`, j({ node: { exit: n.code, ok: n.json?.ok, err: nErr, raw: n.json ? undefined : n.text.slice(0, 200) }, rust: { exit: r.code, ok: r.json?.ok, err: rErr, raw: r.json ? undefined : r.text.slice(0, 200) } }));
}
check(j(strip(N.sessionInfo.json)) === j(strip(R.sessionInfo.json)), 'session info payload parity (minus volatile ids)', j([N.sessionInfo.json, R.sessionInfo.json]));
check(j(strip(N.controlStatus.json)) === j(strip(R.controlStatus.json)), 'control-status payload parity', j([N.controlStatus.json, R.controlStatus.json]));
check(R.daemonStop.json?.data?.stopped === true, 'Rust daemon-stop acknowledges shutdown', j(R.daemonStop.json));
check(N.daemonStopAgain.json?.error?.code === R.daemonStopAgain.json?.error?.code, 'daemon-stop after shutdown: same PIPE_NOT_READY handling', j([N.daemonStopAgain.json, R.daemonStopAgain.json]));
console.log(out.join('\n'));
console.log(`\nDifferential CLI: ${pass} passed, ${fail} failed.`);
process.exit(fail ? 1 : 0);
