# Rustamic Media Bridge (Manifest V3)

Optional lightweight browser extension (~12 KB, pure Vanilla JS) that enables real-time **Shuffle**, **Repeat / Loop**, and **Like / Favorite** syncing plus **silent background playback & playlist auto-advance** from Rustamic for:

- **YouTube** (`https://www.youtube.com`)
- **YouTube Music** (`https://music.youtube.com`)
- **SoundCloud** (`https://soundcloud.com`)
- **Spotify Web** (`https://open.spotify.com` — works even with Free accounts!)

## Install (Developer Mode)
1. Open `chrome://extensions` (Chrome) or `edge://extensions` (Edge).
2. Turn on **Developer mode**.
3. Click **Load unpacked** and select this `browser-extension/` folder.
4. Rustamic pairs automatically via `bridge_token.txt` (generated alongside the extension folder), or you can click **Copy Token** in **Rustamic Studio -> Island** and paste it into the popup's **Bridge Token Override** field if loaded from another path.
