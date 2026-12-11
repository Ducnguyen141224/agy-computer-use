function render(info) {
  const statusEl = document.getElementById('status');
  const countEl = document.getElementById('tabCount');
  const groupEl = document.getElementById('groupName');
  const emailRow = document.getElementById('emailRow');
  const emailVal = document.getElementById('emailVal');
  if (!info) return;
  statusEl.textContent = info.connected ? 'Đã kết nối' : 'Chờ Antigravity';
  statusEl.className = 'badge ' + (info.connected ? 'ok' : 'off');
  countEl.textContent = String(info.attachedCount ?? 0);
  groupEl.textContent = info.tabGroupTitle || 'Antigravity';
  if (info.email) {
    emailRow.style.display = 'flex';
    emailVal.textContent = info.email;
  }
}

function refresh() {
  chrome.runtime.sendMessage({ type: 'agy_status' }, res => {
    if (!chrome.runtime.lastError && res) render(res);
  });
}

const versionEl = document.getElementById('extVersion');
if (versionEl) {
  const ver = chrome.runtime.getManifest?.().version || '';
  versionEl.textContent = ver ? 'v' + ver : '';
}

document.getElementById('reconnectBtn').addEventListener('click', () => {
  chrome.runtime.sendMessage({ type: 'agy_reconnect' }, () => setTimeout(refresh, 250));
});

document.getElementById('reloadBtn').addEventListener('click', () => {
  chrome.runtime.reload();
});

refresh();
