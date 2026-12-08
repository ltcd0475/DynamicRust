const BRIDGE_BASE = 'http://127.0.0.1:27182';
const ALARM_NAME = 'rustamic-poll';

let activeLoopPromise = null;

async function ensureAlarm() {
  try {
    const existing = await chrome.alarms.get(ALARM_NAME);
    if (!existing) {
      await chrome.alarms.create(ALARM_NAME, { periodInMinutes: 0.5 });
    }
  } catch {
    // Ignore alarm registration failures in restricted contexts
  }
}

async function setStatusBadge(connected) {
  try {
    await chrome.storage.session.set({ connected });
    await chrome.action.setBadgeText({ text: connected ? 'ON' : '' });
    if (connected) {
      await chrome.action.setBadgeBackgroundColor({ color: '#10b981' });
    }
  } catch {
    // Ignore transient badge errors
  }
}

async function markSilentNavigationInTab(tabId, playlistMode) {
  try {
    await chrome.scripting.executeScript({
      target: { tabId },
      world: 'MAIN',
      args: [Boolean(playlistMode)],
      func: (isPlaylist) => {
        window.__rustamicSilentNavUntil = Date.now() + 8000;
        window.__rustamicPlaylistMode = isPlaylist;
        window.onbeforeunload = null;
      },
    });
  } catch {
    // Tab may be discarded or reloading; continue navigation anyway
  }
}

async function ensureVideoPlayingInTab(tabId, playlistMode) {
  try {
    await chrome.scripting.executeScript({
      target: { tabId },
      world: 'MAIN',
      args: [Boolean(playlistMode)],
      func: async (isPlaylist) => {
        window.__rustamicPlaylistMode = isPlaylist;
        const video = document.querySelector('video');
        if (video && video.paused) {
          try {
            await video.play();
          } catch {
            // Browser autoplay policy blocked unmuted play or video still buffering
          }
        }
      },
    });
  } catch {
    // Ignore if tab closed before script ran
  }
}

async function pauseBackgroundTabs() {
  await chrome.storage.session.remove('pendingPlay');
  const tabs = await chrome.tabs.query({
    url: ['*://music.youtube.com/*', '*://www.youtube.com/*'],
  });
  for (const tab of tabs) {
    if (typeof tab.id !== 'number') continue;
    try {
      await chrome.scripting.executeScript({
        target: { tabId: tab.id },
        world: 'MAIN',
        func: () => {
          window.__rustamicPlaylistMode = false;
          const v = document.querySelector('video');
          if (v && !v.paused) {
            v.pause();
          }
        },
      });
    } catch {
      // Ignore discarded or closing tabs
    }
  }
}

function scoreMediaTab(tab, preferYtm) {
  const url = (tab.url || '').toLowerCase();
  const isYtm = url.includes('music.youtube.com');
  const isYt = url.includes('youtube.com');
  if (!isYtm && !isYt) return -1;

  let score = preferYtm ? (isYtm ? 120 : 50) : (!isYtm ? 120 : 50);
  if (tab.audible) score += 40;
  if (tab.pinned) score += 10;
  if (tab.active) score += 5;
  return score;
}

async function playInBackgroundTab(url, preferYtm, playlistMode) {
  const tabs = await chrome.tabs.query({
    url: ['*://music.youtube.com/*', '*://www.youtube.com/*'],
  });

  let bestTab = null;
  let bestScore = -1;
  for (const tab of tabs) {
    const sc = scoreMediaTab(tab, preferYtm);
    if (sc > bestScore) {
      bestScore = sc;
      bestTab = tab;
    }
  }

  if (bestTab && typeof bestTab.id === 'number') {
    await markSilentNavigationInTab(bestTab.id, playlistMode);
    await chrome.storage.session.set({
      pendingPlay: { tabId: bestTab.id, playlistMode: Boolean(playlistMode), at: Date.now() },
      lastSwitchAt: Date.now(),
    });
    await chrome.tabs.update(bestTab.id, { url });
  } else {
    const created = await chrome.tabs.create({ url, active: false });
    if (created && typeof created.id === 'number') {
      await chrome.storage.session.set({
        pendingPlay: { tabId: created.id, playlistMode: Boolean(playlistMode), at: Date.now() },
        lastSwitchAt: Date.now(),
      });
    }
  }
}

async function reportTrackEndedToBridge() {
  try {
    await fetch(`${BRIDGE_BASE}/ended`, {
      method: 'POST',
      cache: 'no-store',
      signal: AbortSignal.timeout(2000),
    });
  } catch {
    // Rustamic not running; ignore quietly
  }
}

async function runPollLoop() {
  await ensureAlarm();
  let consecutiveErrors = 0;

  while (consecutiveErrors < 2) {
    try {
      const { lastSeq = 0 } = await chrome.storage.session.get({ lastSeq: 0 });
      const res = await fetch(`${BRIDGE_BASE}/poll?after=${lastSeq}`, {
        method: 'GET',
        cache: 'no-store',
        signal: AbortSignal.timeout(22000),
      });
      if (!res.ok) {
        throw new Error(`HTTP ${res.status}`);
      }
      consecutiveErrors = 0;
      const data = await res.json();
      await setStatusBadge(true);

      if (typeof data?.seq === 'number') {
        await chrome.storage.session.set({ lastSeq: data.seq });
      }
      if (data?.cmd === 'pause') {
        await pauseBackgroundTabs();
      } else if (
        data?.cmd === 'play' &&
        typeof data.url === 'string' &&
        data.url.startsWith('https://')
      ) {
        await playInBackgroundTab(data.url, Boolean(data.preferYtm), Boolean(data.playlistMode));
      }
    } catch {
      consecutiveErrors += 1;
      if (consecutiveErrors < 2) {
        await new Promise((r) => setTimeout(r, 1200));
      }
    }
  }

  await setStatusBadge(false);
}

function ensurePollLoop() {
  if (!activeLoopPromise) {
    activeLoopPromise = (async () => {
      try {
        await runPollLoop();
      } finally {
        activeLoopPromise = null;
      }
    })();
  }
  return activeLoopPromise;
}

chrome.runtime.onInstalled.addListener(async () => {
  await ensureAlarm();
  void ensurePollLoop();
});

chrome.runtime.onStartup.addListener(async () => {
  await ensureAlarm();
  void ensurePollLoop();
});

chrome.alarms.onAlarm.addListener(async (alarm) => {
  if (alarm.name === ALARM_NAME) {
    void ensurePollLoop();
  }
});

chrome.tabs.onUpdated.addListener(async (tabId, changeInfo) => {
  if (changeInfo.status !== 'complete') return;
  const { pendingPlay = null } = await chrome.storage.session.get({ pendingPlay: null });
  if (!pendingPlay || pendingPlay.tabId !== tabId) return;
  if (Date.now() - pendingPlay.at > 20000) {
    await chrome.storage.session.remove('pendingPlay');
    return;
  }
  await chrome.storage.session.remove('pendingPlay');
  await ensureVideoPlayingInTab(tabId, Boolean(pendingPlay.playlistMode));
});

chrome.runtime.onMessage.addListener((message, _sender, sendResponse) => {
  (async () => {
    if (message?.type === 'rustamic-video-ended') {
      await reportTrackEndedToBridge();
      void ensurePollLoop();
      sendResponse({ ok: true });
      return;
    }
    if (message?.type === 'rustamic-heartbeat' || message?.type === 'rustamic-reconnect') {
      void ensurePollLoop();
      const st = await chrome.storage.session.get({ connected: false, lastSwitchAt: 0 });
      sendResponse({ ok: true, ...st });
      return;
    }
    if (message?.type === 'rustamic-get-status') {
      void ensurePollLoop();
      const st = await chrome.storage.session.get({ connected: false, lastSwitchAt: 0 });
      sendResponse(st);
      return;
    }
    sendResponse({ ok: false });
  })();
  return true;
});

void ensureAlarm();
void ensurePollLoop();
