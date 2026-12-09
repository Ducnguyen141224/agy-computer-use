import test from 'node:test';
import assert from 'node:assert/strict';
import { createRequire } from 'node:module';
import { chromium } from 'playwright-core';
import {
  AGY_EXTENSION_ID,
  AGY_EXTENSION_ORIGIN,
  ExtensionHubClient,
  ExtensionRelayHub
} from '../src/extension-hub.mjs';

const require = createRequire(import.meta.url);
const { ws: WebSocket } = require('../node_modules/playwright-core/lib/utilsBundle.js');

test('ExtensionRelayHub enforces strict origin/token security boundaries', async () => {
  const hub = new ExtensionRelayHub();
  const info = await hub.start(0);
  try {
    // 1. Cross-origin browser fetch to HTTP control endpoint must fail 403
    const crossOriginHttp = await fetch(`${info.httpUrl}/health`, {
      headers: {
        Authorization: `Bearer ${info.clientToken}`,
        Origin: 'https://malicious.example'
      }
    });
    assert.equal(crossOriginHttp.status, 403);

    // 2. Missing/wrong clientToken must fail 401
    const unauthHttp = await fetch(`${info.httpUrl}/health`);
    assert.equal(unauthHttp.status, 401);

    // 3. Valid local clientToken succeeds
    const okHttp = await fetch(`${info.httpUrl}/health`, {
      headers: { Authorization: `Bearer ${info.clientToken}` }
    });
    assert.equal(okHttp.status, 200);
    const health = await okHttp.json();
    assert.equal(health.ok, true);
    assert.equal(health.extensionCount, 0);

    // 4. Spoofed web Origin trying to connect to /extension WebSocket is destroyed
    await assert.rejects(
      new Promise((resolve, reject) => {
        const badWs = new WebSocket(info.extWsUrl, { headers: { Origin: 'https://evil.example' } });
        badWs.once('open', () => resolve());
        badWs.once('error', reject);
        badWs.once('close', () => reject(new Error('closed')));
      })
    );

    // 5. Wrong extToken in hello message is closed with 1008
    const closeCode = await new Promise(resolve => {
      const ws = new WebSocket(info.extWsUrl, { headers: { Origin: AGY_EXTENSION_ORIGIN } });
      ws.once('open', () => {
        ws.send(JSON.stringify({ type: 'hello', token: 'wrong-token', extensionId: AGY_EXTENSION_ID }));
      });
      ws.once('close', code => resolve(code));
    });
    assert.equal(closeCode, 1008);
  } finally {
    await hub.stop();
  }
});

test('ExtensionRelayHub bridges Playwright connectOverCDP, newCDPSession, and Tab Group metadata cleanly', async () => {
  const hub = new ExtensionRelayHub();
  const info = await hub.start(0);
  let mockExtWs = null;
  let browser = null;
  try {
    // Connect a mock extension peer speaking our exact background.js protocol
    mockExtWs = new WebSocket(info.extWsUrl, { headers: { Origin: AGY_EXTENSION_ORIGIN } });
    await new Promise((resolve, reject) => {
      mockExtWs.once('open', resolve);
      mockExtWs.once('error', reject);
    });
    mockExtWs.send(JSON.stringify({
      type: 'hello',
      token: info.extToken,
      extensionId: AGY_EXTENSION_ID,
      version: '1.3.0',
      userAgent: 'Mozilla/5.0 (Windows NT 10.0; Win64; x64) Chrome/158.0.0.0',
      profileEmail: 'user@example.com'
    }));

    const detachedTabIds = [];
    mockExtWs.on('message', raw => {
      const msg = JSON.parse(String(raw));
      if (msg.type === 'ping') {
        mockExtWs.send(JSON.stringify({ type: 'pong', ts: msg.ts }));
        return;
      }
      if (typeof msg.id === 'number') {
        if (msg.method === 'agy.listUserTabs') {
          mockExtWs.send(JSON.stringify({
            id: msg.id,
            result: { tabs: [{ tabId: 42, windowId: 1, active: true, url: 'https://ads.example.com/overview', title: 'Ads Overview' }] }
          }));
        } else if (msg.method === 'agy.getTabGroupInfo') {
          mockExtWs.send(JSON.stringify({
            id: msg.id,
            result: { tabId: msg.params.tabId, windowId: 1, groupId: 7, groupTitle: 'Antigravity', groupColor: 'blue', collapsed: false }
          }));
        } else if (msg.method === 'agy.detachTab') {
          detachedTabIds.push(msg.params.tabId);
          mockExtWs.send(JSON.stringify({ id: msg.id, result: { detached: true } }));
        } else {
          mockExtWs.send(JSON.stringify({ id: msg.id, result: {} }));
        }
      }
    });

    const client = await ExtensionHubClient.connect(info);
    const sess = await client.createCdpSession({ email: 'user@example.com', waitMs: 2000 });
    assert.equal(sess.ok, true);

    // Browser origin trying to hijack /cdp/<sessionToken> must be rejected immediately
    await assert.rejects(
      new Promise((resolve, reject) => {
        const hijack = new WebSocket(sess.cdpWsUrl, { headers: { Origin: 'https://evil.example' } });
        hijack.once('open', resolve);
        hijack.once('error', reject);
        hijack.once('close', () => reject(new Error('blocked')));
      })
    );

    // Real Playwright connectOverCDP succeeds with 0 personal tabs attached
    browser = await chromium.connectOverCDP(sess.cdpWsUrl, { noDefaults: true, timeout: 5000 });
    assert.equal(browser.isConnected(), true);
    assert.equal(browser.contexts().length, 1);
    assert.equal(browser.contexts()[0].pages().length, 0);

    // listUserTabs reads personal tabs without attaching debugger
    const listed = await client.listUserTabs(sess.sessionToken);
    assert.equal(listed.ok, true);
    assert.equal(listed.tabs.length, 1);
    assert.equal(listed.tabs[0].title, 'Ads Overview');

    // getTabGroupInfo verifies Antigravity group metadata forwarding
    const grp = await client.getTabGroupInfo(sess.sessionToken, { tabId: 99 });
    assert.equal(grp.ok, true);
    assert.equal(grp.groupInfo.groupTitle, 'Antigravity');
  } finally {
    await browser?.close().catch(() => {});
    mockExtWs?.close();
    await hub.stop();
  }
});
