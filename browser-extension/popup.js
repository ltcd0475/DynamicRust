const dotEl = document.getElementById('dot');
const statusEl = document.getElementById('statusText');
const btnEl = document.getElementById('reconnectBtn');

function renderStatus(connected) {
  if (connected) {
    dotEl.classList.add('on');
    statusEl.textContent = 'Connected to Rustamic';
  } else {
    dotEl.classList.remove('on');
    statusEl.textContent = 'Waiting for Rustamic...';
  }
}

async function refreshStatus(forceReconnect) {
  try {
    const okPing = await fetch('http://127.0.0.1:27182/status', {
      cache: 'no-store',
      signal: AbortSignal.timeout(1200),
    });
    const pingConnected = okPing.ok;
    const msgType = forceReconnect ? 'rustamic-reconnect' : 'rustamic-get-status';
    const sw = await chrome.runtime.sendMessage({ type: msgType });
    renderStatus(Boolean(sw?.connected || pingConnected));
  } catch {
    renderStatus(false);
  }
}

btnEl.addEventListener('click', () => {
  void refreshStatus(true);
});

void refreshStatus(false);
