const BRIDGE_BASE = 'http://127.0.0.1:27184';
const ALARM_NAME = 'rustamic-media-keepalive';

let pollPromise = null;
let cachedIconBitmap = null;
let lastDotState = null;
let cachedBridgeToken = null;

async function ensureAlarm() {
  const existing = await chrome.alarms.get(ALARM_NAME);
  if (!existing) {
    chrome.alarms.create(ALARM_NAME, { periodInMinutes: 1 });
  }
}

async function resolveBridgeToken(forceRefresh = false) {
  if (!forceRefresh && cachedBridgeToken) return cachedBridgeToken;
  try {
    const { bridgeTokenOverride = '' } = await chrome.storage.local.get({
      bridgeTokenOverride: '',
    });
    const ov = String(bridgeTokenOverride || '').trim();
    if (ov) {
      cachedBridgeToken = ov;
      return ov;
    }
  } catch {
    // Ignore storage read failure
  }
  try {
    const res = await fetch(chrome.runtime.getURL('bridge_token.txt'), {
      cache: 'no-store',
    });
    if (res.ok) {
      const txt = (await res.text()).trim();
      if (txt) {
        cachedBridgeToken = txt;
        return txt;
      }
    }
  } catch {
    // bridge_token.txt not yet written by Rustamic
  }
  cachedBridgeToken = null;
  return null;
}

function isAllowedYoutubeUrl(rawUrl) {
  try {
    const u = new URL(rawUrl);
    if (u.protocol !== 'https:') return false;
    const h = u.hostname.toLowerCase();
    if (h !== 'music.youtube.com' && h !== 'www.youtube.com') return false;
    return (
      u.pathname === '/watch' ||
      u.pathname === '/search' ||
      u.pathname === '/results'
    );
  } catch {
    return false;
  }
}

async function getBaseIconBitmap() {
  if (cachedIconBitmap) return cachedIconBitmap;
  const res = await fetch(chrome.runtime.getURL('icons/icon-32.png'));
  const blob = await res.blob();
  cachedIconBitmap = await createImageBitmap(blob);
  return cachedIconBitmap;
}

async function updateActionIcon(connected) {
  await chrome.action.setBadgeText({ text: '' });
  if (lastDotState === connected) return;
  lastDotState = connected;

  try {
    const bmp = await getBaseIconBitmap();
    const canvas = new OffscreenCanvas(32, 32);
    const ctx = canvas.getContext('2d');
    ctx.clearRect(0, 0, 32, 32);
    ctx.drawImage(bmp, 0, 0, 32, 32);

    ctx.beginPath();
    ctx.arc(25, 25, 6.2, 0, Math.PI * 2);
    ctx.fillStyle = '#0b1220';
    ctx.fill();

    ctx.beginPath();
    ctx.arc(25, 25, 4.6, 0, Math.PI * 2);
    ctx.fillStyle = connected ? '#22c55e' : '#64748b';
    ctx.fill();

    const imageData = ctx.getImageData(0, 0, 32, 32);
    await chrome.action.setIcon({ imageData: { 32: imageData } });
  } catch {
    // Fallback to static manifest icon
  }
}

async function setConnected(ok, authRequired = false) {
  await chrome.storage.session.set({
    connected: ok,
    authRequired: Boolean(authRequired),
    updatedAt: Date.now(),
  });
  await updateActionIcon(ok);
}

async function fetchBridge(path, init = {}, retryOnUnauth = true) {
  let token = await resolveBridgeToken(false);
  const makeHeaders = (tok) => {
    const h = { ...(init.headers || {}) };
    if (tok) h.Authorization = `Bearer ${tok}`;
    return h;
  };
  let res = await fetch(`${BRIDGE_BASE}${path}`, {
    ...init,
    headers: makeHeaders(token),
    cache: 'no-store',
  });
  if (res.status === 401 && retryOnUnauth) {
    cachedBridgeToken = null;
    token = await resolveBridgeToken(true);
    if (token) {
      res = await fetch(`${BRIDGE_BASE}${path}`, {
        ...init,
        headers: makeHeaders(token),
        cache: 'no-store',
      });
    }
  }
  return res;
}

async function pingBridgeStatus() {
  try {
    const res = await fetchBridge('/status', {
      method: 'GET',
      signal: AbortSignal.timeout(2500),
    });
    if (res.status === 401) {
      await setConnected(false, true);
      return { connected: false, authRequired: true };
    }
    const ok = res.ok;
    if (ok) {
      const data = await res.json().catch(() => null);
      if (typeof data?.sessionId === 'string' && data.sessionId) {
        const prev = await chrome.storage.session.get({ sessionId: '' });
        if (prev.sessionId !== data.sessionId) {
          await chrome.storage.session.set({
            sessionId: data.sessionId,
            lastSeq: 0,
          });
        }
      }
    }
    await setConnected(ok, false);
    return { connected: ok, authRequired: false };
  } catch {
    await setConnected(false, false);
    return { connected: false, authRequired: false };
  }
}

async function pickTargetMediaTab() {
  const tabs = await chrome.tabs.query({
    url: [
      'https://open.spotify.com/*',
      'https://music.youtube.com/*',
      'https://www.youtube.com/*',
      'https://soundcloud.com/*',
    ],
  });
  if (!tabs.length) return null;
  tabs.sort((a, b) => {
    const score = (t) => (t.audible ? 100 : 0) + (t.active ? 20 : 0) + (t.pinned ? 5 : 0);
    return score(b) - score(a);
  });
  return tabs[0];
}

async function pauseOtherMediaTabs(keepTabId) {
  const tabs = await chrome.tabs.query({
    url: [
      'https://open.spotify.com/*',
      'https://music.youtube.com/*',
      'https://www.youtube.com/*',
      'https://soundcloud.com/*',
    ],
  });
  for (const t of tabs) {
    if (typeof t.id !== 'number') continue;
    if (keepTabId != null && t.id === keepTabId) continue;
    if (!t.audible && keepTabId != null) continue;
    try {
      await chrome.tabs.sendMessage(t.id, { type: 'rustamic-cmd', cmd: 'pause' });
    } catch {
      // Tab content script not ready
    }
  }
}

async function playInBackgroundTab(url, source) {
  if (!isAllowedYoutubeUrl(url)) return;
  const preferYtm = source === 'ytm';
  const primaryPattern = preferYtm
    ? ['https://music.youtube.com/*']
    : ['https://www.youtube.com/*'];
  const fallbackPattern = preferYtm
    ? ['https://www.youtube.com/*']
    : ['https://music.youtube.com/*'];

  let candidates = await chrome.tabs.query({ url: primaryPattern });
  if (!candidates.length) {
    candidates = await chrome.tabs.query({ url: fallbackPattern });
  }
  candidates.sort((a, b) => {
    const score = (t) => (t.audible ? 100 : 0) + (t.pinned ? 20 : 0) + (t.active ? 10 : 0);
    return score(b) - score(a);
  });

  if (candidates.length > 0 && typeof candidates[0].id === 'number') {
    const tabId = candidates[0].id;
    await pauseOtherMediaTabs(tabId);
    try {
      await chrome.tabs.update(tabId, { url });
      return;
    } catch {
      // Fall through to creating a background tab
    }
  }
  await pauseOtherMediaTabs(null);
  try {
    await chrome.tabs.create({ url, active: false });
  } catch {
    // Ignore tab creation error
  }
}

async function dispatchCommandToTab(cmd) {
  if (cmd === 'pause') {
    await pauseOtherMediaTabs(null);
    return;
  }
  const tab = await pickTargetMediaTab();
  if (!tab || typeof tab.id !== 'number') return;
  try {
    await chrome.tabs.sendMessage(tab.id, { type: 'rustamic-cmd', cmd });
  } catch {
    // Tab content script not ready
  }
}

async function forwardState(payload) {
  try {
    const res = await fetchBridge('/state', {
      method: 'POST',
      headers: { 'Content-Type': 'application/json' },
      body: JSON.stringify(payload),
      signal: AbortSignal.timeout(2000),
    });
    if (res.status === 401) {
      await setConnected(false, true);
      return;
    }
    if (res.ok) {
      await setConnected(true, false);
    }
  } catch {
    await setConnected(false, false);
  }
}

async function notifyTrackEnded(videoId) {
  try {
    const payload = typeof videoId === 'string' && videoId ? { videoId } : {};
    const res = await fetchBridge('/ended', {
      method: 'POST',
      headers: { 'Content-Type': 'application/json' },
      body: JSON.stringify(payload),
      signal: AbortSignal.timeout(2000),
    });
    if (res.status === 401) {
      await setConnected(false, true);
    }
  } catch {
    // Ignore when Rustamic offline
  }
}

async function runPollLoop() {
  await ensureAlarm();
  let errs = 0;

  while (errs < 2) {
    try {
      const st = await chrome.storage.session.get({ lastSeq: 0, sessionId: '' });
      const res = await fetchBridge(`/poll?after=${st.lastSeq || 0}`, {
        method: 'GET',
        signal: AbortSignal.timeout(22000),
      });
      if (res.status === 401) {
        await setConnected(false, true);
        return;
      }
      if (!res.ok) throw new Error(`HTTP ${res.status}`);
      errs = 0;
      await setConnected(true, false);
      const data = await res.json();
      let nextSeq = typeof data?.seq === 'number' ? data.seq : st.lastSeq || 0;
      const updates = {};
      if (typeof data?.sessionId === 'string' && data.sessionId) {
        if (st.sessionId && st.sessionId !== data.sessionId) {
          nextSeq = typeof data?.seq === 'number' ? data.seq : 0;
        }
        updates.sessionId = data.sessionId;
      }
      updates.lastSeq = nextSeq;
      await chrome.storage.session.set(updates);

      if (data?.cmd === 'play_url' && typeof data?.url === 'string') {
        await playInBackgroundTab(data.url, data.source);
      } else if (typeof data?.cmd === 'string' && data.cmd) {
        await dispatchCommandToTab(data.cmd);
      }
    } catch {
      errs += 1;
      if (errs < 2) {
        await new Promise((r) => setTimeout(r, 1200));
      }
    }
  }
  await setConnected(false, false);
}

function ensurePollLoop() {
  if (!pollPromise) {
    pollPromise = (async () => {
      try {
        await runPollLoop();
      } finally {
        pollPromise = null;
      }
    })();
  }
  return pollPromise;
}

chrome.runtime.onInstalled.addListener(() => {
  void updateActionIcon(false);
  void ensureAlarm();
  void ensurePollLoop();
});

chrome.runtime.onStartup.addListener(() => {
  void updateActionIcon(false);
  void ensureAlarm();
  void ensurePollLoop();
});

chrome.alarms.onAlarm.addListener((alarm) => {
  if (alarm.name === ALARM_NAME) {
    void ensurePollLoop();
  }
});

chrome.runtime.onMessage.addListener((msg, _sender, sendResponse) => {
  (async () => {
    if (msg?.type === 'rustamic-state' && msg.payload) {
      await forwardState(msg.payload);
      void ensurePollLoop();
      sendResponse({ ok: true });
      return;
    }
    if (msg?.type === 'rustamic-ended') {
      await notifyTrackEnded(msg.videoId);
      sendResponse({ ok: true });
      return;
    }
    if (msg?.type === 'rustamic-save-token') {
      const tok = String(msg.token || '').trim();
      await chrome.storage.local.set({ bridgeTokenOverride: tok });
      cachedBridgeToken = null;
      const st = await pingBridgeStatus();
      void ensurePollLoop();
      sendResponse({ ...st, checkedAt: Date.now() });
      return;
    }
    if (msg?.type === 'rustamic-reconnect' || msg?.type === 'rustamic-get-status') {
      if (msg.type === 'rustamic-reconnect') {
        cachedBridgeToken = null;
      }
      const st = await pingBridgeStatus();
      void ensurePollLoop();
      sendResponse({ ...st, checkedAt: Date.now() });
      return;
    }
    sendResponse({ ok: false });
  })();
  return true;
});

void updateActionIcon(false);
void ensureAlarm();
void ensurePollLoop();
