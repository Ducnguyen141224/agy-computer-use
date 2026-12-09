#!/usr/bin/env node
import { ensureExtensionHub } from './extension-hub.mjs';

function writeNativeMessage(payload) {
  const body = Buffer.from(JSON.stringify(payload), 'utf8');
  const header = Buffer.alloc(4);
  header.writeUInt32LE(body.length, 0);
  process.stdout.write(Buffer.concat([header, body]));
}

async function readNativeMessage() {
  const chunks = [];
  let total = 0;
  let expectedLength = null;

  for await (const chunk of process.stdin) {
    chunks.push(chunk);
    total += chunk.length;
    if (expectedLength === null && total >= 4) {
      const merged = Buffer.concat(chunks, total);
      expectedLength = merged.readUInt32LE(0);
      if (expectedLength > 1024 * 1024) throw new Error('Native message too large.');
    }
    if (expectedLength !== null && total >= 4 + expectedLength) {
      const merged = Buffer.concat(chunks, total);
      const rawJson = merged.subarray(4, 4 + expectedLength).toString('utf8');
      return JSON.parse(rawJson);
    }
  }
  return null;
}

try {
  const msg = await readNativeMessage();
  if (msg) {
    const hub = await ensureExtensionHub();
    writeNativeMessage({
      ok: true,
      wsUrl: hub.extWsUrl,
      token: hub.extToken,
      hubPid: hub.pid
    });
  }
} catch (err) {
  try {
    writeNativeMessage({ ok: false, error: String(err?.message || err) });
  } catch {}
}
process.exit(0);
