const pill = document.getElementById('pill');
const statusText = document.getElementById('statusText');
const connectBar = document.getElementById('connectBar');
const btn = document.getElementById('reconnectBtn');
const btnLabel = document.getElementById('btnLabel');
const toggleTokenBtn = document.getElementById('toggleTokenBtn');
const tokenWrap = document.getElementById('tokenWrap');
const tokenInput = document.getElementById('tokenInput');
const saveTokenBtn = document.getElementById('saveTokenBtn');

let busy = false;
let confirmTimer = null;

function setVisualState(mode, authRequired = false) {
  pill.classList.remove('is-connecting', 'is-connected');
  if (mode === 'connecting') {
    pill.classList.add('is-connecting');
    statusText.textContent = 'Connecting...';
    connectBar.classList.add('active');
  } else if (mode === 'connected') {
    pill.classList.add('is-connected');
    statusText.textContent = 'Connected';
    connectBar.classList.remove('active');
  } else {
    statusText.textContent = authRequired ? 'Token Required' : 'Offline';
    connectBar.classList.remove('active');
  }
  if (authRequired) {
    tokenWrap.classList.add('visible');
  }
}

async function applyStatusResponse(res, isManual) {
  const connected = Boolean(res?.connected);
  const authRequired = Boolean(res?.authRequired);
  btn.classList.remove('is-busy');
  setVisualState(connected ? 'connected' : 'offline', authRequired);

  if (isManual) {
    btn.classList.add(connected ? 'is-confirmed' : 'is-failed');
    btnLabel.textContent = connected
      ? '\u2713 Connected'
      : authRequired
        ? 'Paste Bridge Token'
        : 'Rustamic not running';
    confirmTimer = setTimeout(() => {
      btn.classList.remove('is-confirmed', 'is-failed');
      btnLabel.textContent = 'Reconnect';
      btn.disabled = false;
      busy = false;
    }, 1800);
  } else {
    btn.disabled = false;
    busy = false;
  }
}

async function checkConnection(isManual) {
  if (busy) return;
  busy = true;
  if (confirmTimer) {
    clearTimeout(confirmTimer);
    confirmTimer = null;
  }

  btn.disabled = true;
  btn.classList.remove('is-confirmed', 'is-failed');
  if (isManual) {
    btn.classList.add('is-busy');
    btnLabel.textContent = 'Connecting...';
  }
  setVisualState('connecting', false);

  let res = null;
  try {
    const [r] = await Promise.all([
      chrome.runtime.sendMessage({
        type: isManual ? 'rustamic-reconnect' : 'rustamic-get-status',
      }),
      isManual ? new Promise((r) => setTimeout(r, 420)) : Promise.resolve(),
    ]);
    res = r;
  } catch {
    res = null;
  }
  await applyStatusResponse(res, isManual);
}

btn.addEventListener('click', () => {
  void checkConnection(true);
});

toggleTokenBtn.addEventListener('click', () => {
  tokenWrap.classList.toggle('visible');
  if (tokenWrap.classList.contains('visible')) {
    tokenInput.focus();
  }
});

saveTokenBtn.addEventListener('click', async () => {
  const token = tokenInput.value.trim();
  const res = await chrome.runtime.sendMessage({
    type: 'rustamic-save-token',
    token,
  }).catch(() => null);
  await applyStatusResponse(res, true);
});

void checkConnection(false);
