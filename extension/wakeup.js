chrome.runtime.sendMessage(
  {
    type: 'agy_reconnect',
    closeSenderTab: true
  },
  () => {
    try { window.close(); } catch {}
  }
);
