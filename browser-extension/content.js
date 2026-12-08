(() => {
  const sendHeartbeat = async () => {
    try {
      if (!chrome?.runtime?.id) return;
      await chrome.runtime.sendMessage({ type: 'rustamic-heartbeat' });
    } catch {
      // Service worker reloading or extension updated; ignore quietly
    }
  };

  const notifyTrackEnded = async () => {
    try {
      if (!chrome?.runtime?.id) return;
      await chrome.runtime.sendMessage({ type: 'rustamic-video-ended' });
    } catch {
      // Service worker reloading or Rustamic closed
    }
  };

  window.addEventListener('message', (e) => {
    if (e.source === window && e.data?.type === 'RUSTAMIC_VIDEO_ENDED') {
      void notifyTrackEnded();
    }
  });

  void sendHeartbeat();
  setInterval(() => {
    void sendHeartbeat();
  }, 20000);
})();
