(() => {
  if (window.__rustamicBeforeUnloadGuard) return;
  window.__rustamicBeforeUnloadGuard = true;
  window.addEventListener(
    'beforeunload',
    (e) => {
      if ((window.__rustamicSilentNavUntil || 0) > Date.now()) {
        e.stopImmediatePropagation();
      }
    },
    true
  );

  window.addEventListener(
    'ended',
    (e) => {
      if (!window.__rustamicPlaylistMode) return;
      if (e.target && e.target.tagName === 'VIDEO') {
        window.__rustamicPlaylistMode = false;
        try {
          e.target.pause();
        } catch {}
        e.stopImmediatePropagation();
        window.postMessage({ type: 'RUSTAMIC_VIDEO_ENDED' }, '*');
      }
    },
    true
  );
})();
