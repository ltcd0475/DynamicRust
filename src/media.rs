use std::hash::{Hash, Hasher};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::mpsc::{self, Receiver, RecvTimeoutError, Sender};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};
use windows::Foundation::{
    AsyncOperationCompletedHandler, AsyncStatus, EventRegistrationToken, IAsyncOperation,
    TypedEventHandler,
};
use windows::Media::Control::{
    CurrentSessionChangedEventArgs, GlobalSystemMediaTransportControlsSession,
    GlobalSystemMediaTransportControlsSessionManager,
    GlobalSystemMediaTransportControlsSessionMediaProperties,
    GlobalSystemMediaTransportControlsSessionPlaybackStatus, MediaPropertiesChangedEventArgs,
    PlaybackInfoChangedEventArgs, SessionsChangedEventArgs, TimelinePropertiesChangedEventArgs,
};
use windows::Media::MediaPlaybackAutoRepeatMode;
use windows::Storage::Streams::{DataReader, DataReaderLoadOperation};
use windows::Win32::Foundation::{BOOL, HWND, LPARAM, WPARAM};
use windows::Win32::System::Com::{CoInitializeEx, COINIT_MULTITHREADED};
use windows::Win32::UI::Input::KeyboardAndMouse::{
    SendInput, INPUT, INPUT_0, INPUT_KEYBOARD, KEYBDINPUT, KEYEVENTF_KEYUP, VIRTUAL_KEY,
    VK_MEDIA_NEXT_TRACK, VK_MEDIA_PLAY_PAUSE, VK_MEDIA_PREV_TRACK,
};
use windows::Win32::UI::WindowsAndMessaging::{
    EnumWindows, GetWindowTextLengthW, GetWindowTextW, IsWindowVisible, PostMessageW,
};

#[derive(Debug, Clone, Default)]
pub struct MediaInfo {
    pub has_session: bool,
    pub is_playing: bool,
    pub title: String,
    pub artist: String,
    pub album: String,
    pub app_name: String,
    pub raw_app_id: String,
    /// True for Apple Music (Windows app, iTunes, or Apple Music Web in browser) — lyrics disabled.
    pub is_apple_music: bool,
    pub position_secs: f64,
    pub position_updated_at: Option<Instant>,
    /// False when the player (e.g. Apple Music Windows) reports a frozen/missing SMTC timeline
    /// so the UI keeps its smooth monotonic clock instead of snapping backwards!
    pub has_valid_position: bool,
    pub duration_secs: f64,
    /// SMTC playback speed multiplier (1.0 = normal, 1.5 = 1.5x, etc.).
    pub playback_rate: f64,
    /// Raw encoded image bytes (PNG/JPEG/WebP) delivered ONCE on track change and immediately released after GPU decode.
    pub thumbnail_bytes: Option<Arc<Vec<u8>>>,
    pub thumbnail_id: u64,
    pub browser_tab_hint: Option<crate::notifications::BrowserTabHint>,
    pub spotify_liked: Option<bool>,
    pub shuffle_active: bool,
    pub repeat_mode: u8,
    pub can_shuffle: bool,
    pub can_repeat: bool,
    pub can_like: bool,
    pub session_index: usize,
    pub session_count: usize,
}

impl PartialEq for MediaInfo {
    fn eq(&self, other: &Self) -> bool {
        self.has_session == other.has_session
            && self.is_playing == other.is_playing
            && self.title == other.title
            && self.artist == other.artist
            && self.album == other.album
            && self.app_name == other.app_name
            && self.is_apple_music == other.is_apple_music
            && self.position_secs == other.position_secs
            && self.duration_secs == other.duration_secs
            && (self.playback_rate - other.playback_rate).abs() < 0.001
            && self.thumbnail_id == other.thumbnail_id
            && self.spotify_liked == other.spotify_liked
            && self.shuffle_active == other.shuffle_active
            && self.repeat_mode == other.repeat_mode
            && self.can_shuffle == other.can_shuffle
            && self.can_repeat == other.can_repeat
            && self.can_like == other.can_like
            && self.session_index == other.session_index
            && self.session_count == other.session_count
    }
}

impl MediaInfo {
    /// Clamped playback rate (defaults to `1.0` when unset or out of range).
    pub fn effective_rate(&self) -> f64 {
        if self.playback_rate > 0.1 && self.playback_rate <= 4.0 {
            self.playback_rate
        } else {
            1.0
        }
    }
}

#[derive(Debug, Clone)]
pub enum MediaCommand {
    TogglePlay,
    Next,
    Previous,
    Seek(f64),
    SwitchSession(i32),
    ToggleLike,
    ToggleShuffle,
    CycleRepeat,
    PauseSource {
        pause_spotify: bool,
        pause_browsers: bool,
        clear_pin: bool,
    },
}

enum MediaMsg {
    Cmd(MediaCommand),
    PropsChanged,
    SmcEvent,
    TriggerSpotifySync,
    SpotifyLikedResult {
        track_key: String,
        track_id: String,
        liked: bool,
    },
}

pub struct MediaController {
    pub latest: Arc<Mutex<MediaInfo>>,
    tx: Sender<MediaMsg>,
    web_browsing_mode: Arc<AtomicBool>,
    spotify_client_id: Arc<Mutex<String>>,
}

impl MediaController {
    pub fn send(&self, cmd: MediaCommand) {
        let _ = self.tx.send(MediaMsg::Cmd(cmd));
    }

    pub fn set_web_browsing_mode(&self, enabled: bool) {
        let prev = self.web_browsing_mode.swap(enabled, Ordering::Relaxed);
        if prev != enabled {
            let _ = self.tx.send(MediaMsg::PropsChanged);
        }
    }

    pub fn set_spotify_client_id(&self, id: &str) {
        if let Ok(mut g) = self.spotify_client_id.lock() {
            let trimmed = id.trim().to_string();
            if *g != trimmed {
                *g = trimmed;
                let _ = self.tx.send(MediaMsg::TriggerSpotifySync);
            }
        }
    }

    pub fn trigger_spotify_sync(&self) {
        let _ = self.tx.send(MediaMsg::TriggerSpotifySync);
    }
}

fn current_winrt_ticks() -> i64 {
    let dur = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap_or_default();
    (dur.as_secs() as i64 + 11_644_473_600) * 10_000_000 + (dur.subsec_nanos() as i64 / 100)
}

fn contains_ascii_ci(haystack: &str, needle: &str) -> bool {
    let nb = needle.as_bytes();
    let hb = haystack.as_bytes();
    if nb.is_empty() || nb.len() > hb.len() {
        return false;
    }
    hb.windows(nb.len()).any(|w| w.eq_ignore_ascii_case(nb))
}

fn prettify_app_id(raw: &str) -> String {
    if contains_ascii_ci(raw, "spotify") {
        return "Spotify".to_string();
    }
    if contains_ascii_ci(raw, "coccoc") || contains_ascii_ci(raw, "browser.exe") {
        return "Cốc Cốc".to_string();
    }
    if contains_ascii_ci(raw, "chrome") {
        return "Chrome".to_string();
    }
    if contains_ascii_ci(raw, "msedge") || contains_ascii_ci(raw, "edge") {
        return "Edge".to_string();
    }
    if contains_ascii_ci(raw, "firefox") {
        return "Firefox".to_string();
    }
    if contains_ascii_ci(raw, "brave") {
        return "Brave".to_string();
    }
    if contains_ascii_ci(raw, "opera") {
        return "Opera".to_string();
    }
    if contains_ascii_ci(raw, "vivaldi") {
        return "Vivaldi".to_string();
    }
    if contains_ascii_ci(raw, "zen") {
        return "Zen".to_string();
    }
    if contains_ascii_ci(raw, "vlc") {
        return "VLC".to_string();
    }
    if contains_ascii_ci(raw, "applemusic")
        || contains_ascii_ci(raw, "itunes")
        || (contains_ascii_ci(raw, "apple") && contains_ascii_ci(raw, "music"))
    {
        return "Apple Music".to_string();
    }
    if contains_ascii_ci(raw, "youtube") {
        return "YouTube".to_string();
    }
    let cleaned = raw
        .split('!')
        .next()
        .unwrap_or(raw)
        .split('.')
        .next_back()
        .unwrap_or(raw)
        .trim_end_matches(".exe");
    if cleaned.is_empty() {
        "Media".to_string()
    } else {
        cleaned.to_string()
    }
}

fn send_hardware_media_key(vk: VIRTUAL_KEY) {
    let inputs = [
        INPUT {
            r#type: INPUT_KEYBOARD,
            Anonymous: INPUT_0 {
                ki: KEYBDINPUT {
                    wVk: vk,
                    ..Default::default()
                },
            },
        },
        INPUT {
            r#type: INPUT_KEYBOARD,
            Anonymous: INPUT_0 {
                ki: KEYBDINPUT {
                    wVk: vk,
                    dwFlags: KEYEVENTF_KEYUP,
                    ..Default::default()
                },
            },
        },
    ];
    unsafe {
        SendInput(&inputs, std::mem::size_of::<INPUT>() as i32);
    }
}

fn detect_youtube_window_fallback() -> Option<MediaInfo> {
    struct YtSearch {
        buf: [u16; 256],
        found: Option<(String, String)>,
    }
    unsafe extern "system" fn cb(hwnd: HWND, lparam: LPARAM) -> BOOL {
        let ctx = &mut *(lparam.0 as *mut YtSearch);
        if ctx.found.is_some() || !IsWindowVisible(hwnd).as_bool() {
            return BOOL(1);
        }
        let len = GetWindowTextLengthW(hwnd);
        if len <= 8 {
            return BOOL(1);
        }
        let copied = GetWindowTextW(hwnd, &mut ctx.buf);
        if copied <= 0 {
            return BOOL(1);
        }
        let title = String::from_utf16_lossy(&ctx.buf[..copied as usize]);
        if let Some(pos) = title.find(" - YouTube Music") {
            let song = title[..pos].trim().to_string();
            if !song.is_empty() {
                ctx.found = Some((song, "YouTube Music".to_string()));
                return BOOL(0);
            }
        } else if let Some(pos) = title.find(" - YouTube") {
            let song = title[..pos].trim().to_string();
            if !song.is_empty() {
                ctx.found = Some((song, "YouTube".to_string()));
                return BOOL(0);
            }
        }
        BOOL(1)
    }

    let mut search = YtSearch {
        buf: [0u16; 256],
        found: None,
    };
    unsafe {
        let _ = EnumWindows(Some(cb), LPARAM(&mut search as *mut _ as isize));
    }

    search.found.map(|(song, source)| MediaInfo {
        has_session: true,
        is_playing: true,
        title: song,
        artist: "YouTube Browser Tab".to_string(),
        album: String::new(),
        app_name: source,
        raw_app_id: "chrome.exe".to_string(),
        is_apple_music: false,
        position_secs: 0.0,
        position_updated_at: None,
        has_valid_position: false,
        duration_secs: 0.0,
        playback_rate: 1.0,
        thumbnail_bytes: None,
        thumbnail_id: 0,
        browser_tab_hint: None,
        spotify_liked: None,
        shuffle_active: false,
        repeat_mode: 0,
        can_shuffle: false,
        can_repeat: false,
        can_like: false,
        session_index: 0,
        session_count: 1,
    })
}

fn hash_bytes(bytes: &[u8]) -> u64 {
    let mut h = std::collections::hash_map::DefaultHasher::new();
    bytes.len().hash(&mut h);
    bytes.hash(&mut h);
    h.finish()
}

/// Awaits a WinRT `IAsyncOperation<T>` with a strict bounded timeout so a dying browser video tab
/// (Chromium/Edge tearing down a `<video>` mid-scroll) can NEVER permanently deadlock `media-smtc`!
fn await_op<T: windows::core::RuntimeType + 'static>(
    op: &IAsyncOperation<T>,
    timeout: Duration,
) -> Option<T> {
    if op.Status().ok() == Some(AsyncStatus::Completed) {
        return op.GetResults().ok();
    }
    let (tx, rx) = mpsc::sync_channel::<()>(1);
    let handler = AsyncOperationCompletedHandler::<T>::new(move |_, _| {
        let _ = tx.try_send(());
        Ok(())
    });
    if op.SetCompleted(&handler).is_err() {
        return None;
    }
    if op.Status().ok() == Some(AsyncStatus::Completed) || rx.recv_timeout(timeout).is_ok() {
        op.GetResults().ok()
    } else {
        let _ = op.Cancel();
        None
    }
}

/// Awaits a WinRT `DataReaderLoadOperation` directly (without COM interface casting) with a
/// strict bounded timeout so Chromium's async PNG thumbnail encoding can neither deadlock nor
/// fail silently on cast.
fn await_load_op(op: &DataReaderLoadOperation, timeout: Duration) -> Option<u32> {
    if op.Status().ok() == Some(AsyncStatus::Completed) {
        return op.GetResults().ok();
    }
    let (tx, rx) = mpsc::sync_channel::<()>(1);
    let handler = AsyncOperationCompletedHandler::<u32>::new(move |_, _| {
        let _ = tx.try_send(());
        Ok(())
    });
    if op.SetCompleted(&handler).is_err() {
        return None;
    }
    if op.Status().ok() == Some(AsyncStatus::Completed) || rx.recv_timeout(timeout).is_ok() {
        op.GetResults().ok()
    } else {
        let _ = op.Cancel();
        None
    }
}

fn read_thumbnail_from_props(
    props: &GlobalSystemMediaTransportControlsSessionMediaProperties,
) -> Option<Arc<Vec<u8>>> {
    let thumb_ref = props.Thumbnail().ok()?;
    let open_op = thumb_ref.OpenReadAsync().ok()?;
    let stream = await_op(&open_op, Duration::from_millis(1200))?;
    let size = stream.Size().ok()?;
    // Chromium encodes 1280x720 YouTube covers as lossless PNGs which routinely reach 1.5-3 MB;
    // allow up to 8 MB (immediately decoded to a tiny GPU texture and dropped on UI thread).
    if size == 0 || size > 8_000_000 {
        return None;
    }
    let reader = DataReader::CreateDataReader(&stream).ok()?;
    let load_op = reader.LoadAsync(size as u32).ok()?;
    let loaded = await_load_op(&load_op, Duration::from_millis(1200))?;
    if loaded == 0 {
        return None;
    }
    let mut buf = vec![0u8; loaded as usize];
    reader.ReadBytes(&mut buf).ok()?;
    Some(Arc::new(buf))
}

const THUMB_STALE_REJECT_WINDOW: Duration = Duration::from_millis(2200);
const THUMB_RETRY_WINDOW: Duration = Duration::from_millis(4500);

/// Handles Chromium's two-stage async SMTC metadata/artwork pipeline where Event 1 delivers the
/// new track's Title/Artist while `Thumbnail` is still `null` or still holds the PREVIOUS track's
/// encoded bitmap, and Event 2 delivers the new artwork 200ms-1500ms+ later under the same title.
#[derive(Default)]
struct ThumbnailTracker {
    next_id: u64,
    current_id: u64,
    current_hash: u64,
    stale_prev_hash: u64,
    /// When `Some(deadline)` (same artist or same album), identical artwork is rejected until
    /// `deadline` and accepted afterwards; when `None` (different artist & no shared album),
    /// the previous track's exact bytes are always rejected so Track A's cover can never leak
    /// onto an unrelated Track B or thumbnail-less social tab.
    stale_allow_after: Option<Instant>,
    retry_until: Option<Instant>,
}

impl ThumbnailTracker {
    fn on_track_changed(&mut self, now: Instant, allow_same_art_after_grace: bool) {
        if self.current_hash != 0 {
            self.stale_prev_hash = self.current_hash;
            self.stale_allow_after = if allow_same_art_after_grace {
                Some(now + THUMB_STALE_REJECT_WINDOW)
            } else {
                None
            };
        } else {
            self.stale_prev_hash = 0;
            self.stale_allow_after = None;
        }
        self.current_id = 0;
        self.current_hash = 0;
        self.retry_until = Some(now + THUMB_RETRY_WINDOW);
    }

    fn reset(&mut self) {
        self.current_id = 0;
        self.current_hash = 0;
        self.stale_prev_hash = 0;
        self.stale_allow_after = None;
        self.retry_until = None;
    }

    fn is_retrying(&self, now: Instant) -> bool {
        self.retry_until.is_some_and(|u| now < u)
    }

    fn should_read(&self, track_changed: bool, props_changed: bool) -> bool {
        track_changed || props_changed || self.retry_until.is_some()
    }

    fn apply_bytes(&mut self, bytes: Option<Arc<Vec<u8>>>, now: Instant) -> Option<Arc<Vec<u8>>> {
        let retry_expired = self.retry_until.is_some_and(|u| now >= u);
        let Some(b) = bytes else {
            if retry_expired {
                self.retry_until = None;
            }
            return None;
        };

        let h = hash_bytes(&b);
        let rejecting_stale = self.stale_prev_hash != 0
            && h == self.stale_prev_hash
            && self.stale_allow_after.map(|u| now < u).unwrap_or(true);
        if rejecting_stale {
            if retry_expired {
                self.retry_until = None;
            }
            return None;
        }

        self.stale_prev_hash = 0;
        self.stale_allow_after = None;
        if retry_expired {
            self.retry_until = None;
        }

        if h != self.current_hash {
            self.current_hash = h;
            self.next_id = self.next_id.wrapping_add(1).max(1);
            self.current_id = self.next_id;
            self.retry_until = None;
            return Some(b);
        }
        None
    }
}

/// Returns true when two consecutive tracks plausibly share the same album cover (same non-empty
/// album or same non-empty artist).
fn tracks_may_share_artwork(
    prev_artist: &str,
    prev_album: &str,
    next_artist: &str,
    next_album: &str,
) -> bool {
    let pa = prev_album.trim();
    let na = next_album.trim();
    if !pa.is_empty() && pa.eq_ignore_ascii_case(na) {
        return true;
    }
    let par = prev_artist.trim();
    let nar = next_artist.trim();
    !par.is_empty() && par.eq_ignore_ascii_case(nar)
}

/// Returns true for generic desktop web browsers (which mix music tabs with short autoplay social videos).
fn is_browser_app_id(raw_app_id: &str) -> bool {
    contains_ascii_ci(raw_app_id, "chrome")
        || contains_ascii_ci(raw_app_id, "msedge")
        || contains_ascii_ci(raw_app_id, "coccoc")
        || contains_ascii_ci(raw_app_id, "browser.exe")
        || contains_ascii_ci(raw_app_id, "firefox")
        || contains_ascii_ci(raw_app_id, "brave")
        || contains_ascii_ci(raw_app_id, "opera")
        || contains_ascii_ci(raw_app_id, "vivaldi")
        || contains_ascii_ci(raw_app_id, "zen")
        || contains_ascii_ci(raw_app_id, "arc.exe")
}

/// Returns true when the raw app ID belongs to a dedicated music/media player (Spotify, Apple Music,
/// Tidal, VLC, etc.) rather than a general-purpose web browser.
fn is_dedicated_music_app_id(raw_app_id: &str) -> bool {
    !raw_app_id.is_empty() && !is_browser_app_id(raw_app_id)
}

/// Strips leading browser notification badges like `"(1) "`, `"(23) "`, `"[2] "` from tab titles.
fn strip_leading_notif_badge(s: &str) -> &str {
    let mut t = s.trim();
    loop {
        if let Some(rest) = t.strip_prefix('(') {
            if let Some(close) = rest.find(')') {
                let inside = rest[..close].trim();
                if !inside.is_empty() && inside.bytes().all(|b| b.is_ascii_digit() || b == b'+') {
                    t = rest[close + 1..].trim_start();
                    continue;
                }
            }
        }
        if let Some(rest) = t.strip_prefix('[') {
            if let Some(close) = rest.find(']') {
                let inside = rest[..close].trim();
                if !inside.is_empty() && inside.bytes().all(|b| b.is_ascii_digit() || b == b'+') {
                    t = rest[close + 1..].trim_start();
                    continue;
                }
            }
        }
        break;
    }
    t
}

/// Remembers ONLY an actively playing real music track inside a browser so that when
/// `web_browsing_mode` is enabled, scrolling past social/web videos with sound keeps the
/// music card and synced lyrics running smoothly instead of dropping them.
/// Never creates virtual switcher slots, never saves paused music, and expires cleanly at
/// `duration_secs` or whenever the user pauses, changes song, or closes the browser session.
#[derive(Debug, Clone)]
struct PlayingMusicGuard {
    raw_app_id: String,
    app_name: String,
    title: String,
    artist: String,
    album: String,
    is_apple_music: bool,
    playback_rate: f64,
    position_secs: f64,
    duration_secs: f64,
    thumbnail_id: u64,
    tab_hint: Option<crate::notifications::BrowserTabHint>,
    captured_at: Instant,
}

impl PlayingMusicGuard {
    /// Returns extrapolated playback position while the track is still within its real duration,
    /// or `None` once the track has finished naturally (never fakes infinite playback).
    fn extrapolated_position(&self, now: Instant) -> Option<f64> {
        let rate = if self.playback_rate > 0.1 && self.playback_rate <= 4.0 {
            self.playback_rate
        } else {
            1.0
        };
        let elapsed = now.saturating_duration_since(self.captured_at).as_secs_f64();
        let est = self.position_secs + elapsed * rate;
        if self.duration_secs >= 15.0 {
            if est >= self.duration_secs {
                None
            } else {
                Some(est)
            }
        } else if elapsed < 10.0 * 60.0 {
            Some(est)
        } else {
            None
        }
    }
}

/// Used ONLY when `web_browsing_mode` is enabled in Settings Studio: detects short social/feed
/// video sounds (TikTok, Facebook, Threads, Instagram, X/Twitter, Reddit, YouTube Shorts, short
/// browser clips, and unattributed HTML5 web videos while music is actively playing) so scrolling
/// the web never disrupts your music or synced lyrics.
fn is_browsing_feed_clip(
    raw_app_id: &str,
    title: &str,
    artist: &str,
    album: &str,
    duration_secs: f64,
    has_playing_music_guard: bool,
) -> bool {
    if !is_browser_app_id(raw_app_id) {
        return false;
    }
    // Short browser clips catch Shorts / Reels / TikTok / Threads automatically
    let short_limit = if has_playing_music_guard { 60.0 } else { 45.0 };
    if duration_secs > 0.0 && duration_secs < short_limit {
        return true;
    }
    let clean = strip_leading_notif_badge(title);
    let low = clean.to_lowercase();
    if low.contains("#shorts") || low.contains("#short") || low.ends_with("youtube shorts") {
        return true;
    }
    if low.ends_with("| tiktok") || low.ends_with("- tiktok") || low == "tiktok" {
        return true;
    }
    // Explicit social-platform titles are feed posts/Reels even when the site populates `artist`
    for suffix in [
        "• threads",
        "- threads",
        "| threads",
        "on threads",
        "• instagram",
        "- instagram",
        "| instagram",
        "on instagram",
        "| facebook",
        "- facebook",
        "• facebook",
        "/ x",
        "/ twitter",
        "on x",
        "| reddit",
        "- reddit",
        ": reddit",
    ] {
        if low.ends_with(suffix) {
            return true;
        }
    }
    if !artist.trim().is_empty() || !album.trim().is_empty() {
        return false;
    }
    // When real music with artist/duration is ALREADY playing in this browser, ANY unattributed
    // HTML5 <video> with empty artist & album (random website/news/shop/social video) is ignored
    // so synced lyrics stay uninterrupted while browsing!
    if has_playing_music_guard {
        return true;
    }
    if matches!(
        low.as_str(),
        "threads"
            | "facebook"
            | "instagram"
            | "x"
            | "twitter"
            | "reddit"
            | "messenger"
            | "zalo"
            | "discord"
            | "telegram"
            | "shopee"
            | "lazada"
            | "pinterest"
            | "linkedin"
            | "home / x"
            | "trang chủ / x"
    ) {
        return true;
    }
    low.starts_with("http://") || low.starts_with("https://")
}

#[derive(Debug, Clone)]
struct SessionCandidate<'a> {
    app_id: &'a str,
    is_playing: bool,
    is_current: bool,
}

/// Pure, deterministic SMTC session selector:
/// 1. Honors manual user pin (`pinned_app_id`) even if session indices shift.
/// 2. Keeps the currently active playing session sticky so scrolling autoplay videos in a browser
///    tab NEVER hijack an actively playing music player!
/// 3. Prefers dedicated music apps (Spotify/Apple Music/VLC/etc.) over generic browser sessions
///    whenever both are playing simultaneously.
/// 4. When nothing is playing, keeps a previously active dedicated music app sticky instead of
///    jumping to a stale paused browser video tab.
fn select_best_session_idx(
    candidates: &[SessionCandidate<'_>],
    pinned_app_id: Option<&str>,
    active_app_id: Option<&str>,
) -> Option<usize> {
    if candidates.is_empty() {
        return None;
    }

    // 1. User-pinned session (matched by stable app_id, immune to list reordering)
    if let Some(pin) = pinned_app_id {
        if let Some(idx) = candidates.iter().position(|c| c.app_id == pin) {
            return Some(idx);
        }
    }

    // 2. Sticky active playing session: never steal focus from an actively playing dedicated music app
    //    (and keep an actively playing browser session unless a dedicated music app starts playing).
    if let Some(active) = active_app_id {
        if let Some(idx) = candidates
            .iter()
            .position(|c| c.app_id == active && c.is_playing)
        {
            let active_is_music = is_dedicated_music_app_id(active);
            let other_music_playing = !active_is_music
                && candidates
                    .iter()
                    .any(|c| c.is_playing && is_dedicated_music_app_id(c.app_id));
            if !other_music_playing {
                return Some(idx);
            }
        }
    }

    // 3. Any playing dedicated music app (prefer current session if multiple)
    if let Some(idx) = candidates
        .iter()
        .position(|c| c.is_playing && is_dedicated_music_app_id(c.app_id) && c.is_current)
        .or_else(|| {
            candidates
                .iter()
                .position(|c| c.is_playing && is_dedicated_music_app_id(c.app_id))
        })
    {
        return Some(idx);
    }

    // 4. Any playing browser session (prefer current session if multiple)
    if let Some(idx) = candidates
        .iter()
        .position(|c| c.is_playing && c.is_current)
        .or_else(|| candidates.iter().position(|c| c.is_playing))
    {
        return Some(idx);
    }

    // 5. Nothing playing: keep previously active dedicated music app sticky if still open
    if let Some(active) = active_app_id {
        if is_dedicated_music_app_id(active) {
            if let Some(idx) = candidates.iter().position(|c| c.app_id == active) {
                return Some(idx);
            }
        }
    }

    // 6. Fallback to Windows current session, else first available session
    candidates
        .iter()
        .position(|c| c.is_current)
        .or(Some(0))
}

/// Filters out Windows system utility ghost SMTC sessions (like Snipping Tool `ScreenSketch`,
/// Game Bar, ShellExperienceHost, etc.) that expose empty non-media playback slots.
fn is_ignored_ghost_app(raw_app_id: &str) -> bool {
    contains_ascii_ci(raw_app_id, "screensketch")
        || contains_ascii_ci(raw_app_id, "snippingtool")
        || contains_ascii_ci(raw_app_id, "shellexperiencehost")
        || contains_ascii_ci(raw_app_id, "startmenuexperiencehost")
        || contains_ascii_ci(raw_app_id, "searchhost")
        || contains_ascii_ci(raw_app_id, "searchapp")
        || contains_ascii_ci(raw_app_id, "lockapp")
        || contains_ascii_ci(raw_app_id, "xboxgamingoverlay")
        || contains_ascii_ci(raw_app_id, "windows.internal")
}

fn collect_real_sessions(
    manager: &GlobalSystemMediaTransportControlsSessionManager,
) -> Result<Vec<GlobalSystemMediaTransportControlsSession>, ()> {
    let sessions = manager.GetSessions().map_err(|_| ())?;
    let raw_count = sessions.Size().unwrap_or(0) as usize;
    let mut real = Vec::with_capacity(raw_count);
    for i in 0..raw_count {
        if let Ok(s) = sessions.GetAt(i as u32) {
            let id = s
                .SourceAppUserModelId()
                .map(|v| v.to_string())
                .unwrap_or_default();
            if is_ignored_ghost_app(&id) {
                continue;
            }
            real.push(s);
        }
    }
    Ok(real)
}

fn pick_session(
    manager: &GlobalSystemMediaTransportControlsSessionManager,
    pinned_app_id: &mut Option<String>,
    active_app_id: Option<&str>,
    exclude_app_id: Option<&str>,
) -> Result<(Option<GlobalSystemMediaTransportControlsSession>, usize, usize), ()> {
    let sessions = collect_real_sessions(manager)?;
    let count = sessions.len();
    if count == 0 {
        *pinned_app_id = None;
        return Ok((None, 0, 0));
    }

    let current_id = manager
        .GetCurrentSession()
        .ok()
        .and_then(|curr| curr.SourceAppUserModelId().ok().map(|s| s.to_string()))
        .filter(|id| !is_ignored_ghost_app(id));

    let ids: Vec<String> = sessions
        .iter()
        .map(|s| {
            s.SourceAppUserModelId()
                .map(|v| v.to_string())
                .unwrap_or_default()
        })
        .collect();
    let playing_flags: Vec<bool> = sessions
        .iter()
        .map(|s| {
            s.GetPlaybackInfo()
                .ok()
                .and_then(|info| info.PlaybackStatus().ok())
                == Some(GlobalSystemMediaTransportControlsSessionPlaybackStatus::Playing)
        })
        .collect();

    // Clear pin if the pinned app has closed
    if let Some(ref pin) = *pinned_app_id {
        if !ids.iter().any(|id| id == pin) {
            *pinned_app_id = None;
        }
    }

    let mut orig_indices = Vec::with_capacity(count);
    let mut candidates = Vec::with_capacity(count);
    for (i, (id, &is_playing)) in ids.iter().zip(&playing_flags).enumerate() {
        if exclude_app_id == Some(id.as_str()) {
            continue;
        }
        orig_indices.push(i);
        candidates.push(SessionCandidate {
            app_id: id.as_str(),
            is_playing,
            is_current: current_id.as_deref() == Some(id.as_str()),
        });
    }

    let Some(rel_idx) = select_best_session_idx(&candidates, pinned_app_id.as_deref(), active_app_id)
    else {
        return Ok((None, 0, 0));
    };
    let orig_idx = orig_indices[rel_idx];

    Ok((Some(sessions[orig_idx].clone()), orig_idx, count))
}

fn execute_command(
    cmd: MediaCommand,
    manager: &Option<GlobalSystemMediaTransportControlsSessionManager>,
    pinned_app_id: &mut Option<String>,
    active_app_id: Option<&str>,
) {
    let mut handled_by_smtc = false;
    if let Some(ref mgr) = manager {
        match cmd {
            MediaCommand::SwitchSession(delta) => {
                if let Ok(sessions) = collect_real_sessions(mgr) {
                    let app_ids: Vec<String> = sessions
                        .iter()
                        .map(|s| {
                            s.SourceAppUserModelId()
                                .map(|v| v.to_string())
                                .unwrap_or_default()
                        })
                        .collect();
                    let count = app_ids.len();
                    if count > 1 {
                        let cur_id = pinned_app_id.as_deref().or(active_app_id);
                        let cur_idx = cur_id
                            .and_then(|id| app_ids.iter().position(|a| a == id))
                            .unwrap_or(0) as i32;
                        let next_idx = (cur_idx + delta).rem_euclid(count as i32) as usize;
                        *pinned_app_id = Some(app_ids[next_idx].clone());
                    } else {
                        *pinned_app_id = None;
                    }
                }
                handled_by_smtc = true;
            }
            MediaCommand::PauseSource {
                pause_spotify,
                pause_browsers,
                clear_pin,
            } => {
                if clear_pin {
                    *pinned_app_id = None;
                }
                if let Ok(sessions) = collect_real_sessions(mgr) {
                    for s in sessions {
                        let is_playing = s
                            .GetPlaybackInfo()
                            .ok()
                            .and_then(|i| i.PlaybackStatus().ok())
                            == Some(
                                GlobalSystemMediaTransportControlsSessionPlaybackStatus::Playing,
                            );
                        if !is_playing {
                            continue;
                        }
                        let app_id = s
                            .SourceAppUserModelId()
                            .map(|v| v.to_string())
                            .unwrap_or_default();
                        let is_sp = contains_ascii_ci(&app_id, "spotify");
                        if (is_sp && pause_spotify) || (!is_sp && pause_browsers) {
                            if let Ok(op) = s.TryPauseAsync() {
                                let _ = await_op(&op, Duration::from_millis(250));
                            }
                        }
                    }
                }
                handled_by_smtc = true;
            }
            ref other => {
                if let Ok((Some(s), _, _)) = pick_session(mgr, pinned_app_id, active_app_id, None) {
                    handled_by_smtc = true;
                    match other {
                        MediaCommand::TogglePlay => {
                            if let Ok(op) = s.TryTogglePlayPauseAsync() {
                                let _ = await_op(&op, Duration::from_millis(400));
                            }
                        }
                        MediaCommand::Next => {
                            if let Ok(op) = s.TrySkipNextAsync() {
                                let _ = await_op(&op, Duration::from_millis(400));
                            }
                        }
                        MediaCommand::Previous => {
                            if let Ok(op) = s.TrySkipPreviousAsync() {
                                let _ = await_op(&op, Duration::from_millis(400));
                            }
                        }
                        MediaCommand::Seek(secs) => {
                            let tl_opt = s.GetTimelineProperties().ok();
                            let start_ticks = tl_opt
                                .as_ref()
                                .and_then(|t| t.StartTime().ok())
                                .map(|t| t.Duration)
                                .unwrap_or(0);
                            let end_ticks = tl_opt
                                .as_ref()
                                .and_then(|t| t.EndTime().ok())
                                .map(|t| t.Duration)
                                .unwrap_or(0);
                            let dur_hint = ((end_ticks - start_ticks).max(0) as f64) / 10_000_000.0;
                            let target_ticks =
                                start_ticks + (secs.max(0.0) * 10_000_000.0).round() as i64;
                            let smtc_ok = s
                                .TryChangePlaybackPositionAsync(target_ticks)
                                .ok()
                                .and_then(|op| await_op(&op, Duration::from_millis(400)))
                                .unwrap_or(false);
                            if !smtc_ok {
                                let app_id = s
                                    .SourceAppUserModelId()
                                    .map(|v| v.to_string())
                                    .unwrap_or_default();
                                if prettify_app_id(&app_id) == "Apple Music" {
                                    let _ = crate::notifications::seek_apple_music_uia(
                                        *secs, dur_hint,
                                    );
                                }
                            }
                        }
                        MediaCommand::ToggleShuffle => {
                            let app_id = s
                                .SourceAppUserModelId()
                                .map(|v| v.to_string())
                                .unwrap_or_default();
                            if prettify_app_id(&app_id) == "Apple Music" {
                                let _ = crate::notifications::toggle_apple_music_shuffle_uia();
                            } else if is_browser_app_id(&app_id)
                                && crate::browser_bridge::live_state()
                                    .is_some_and(|st| st.can_shuffle)
                            {
                                let _ = crate::browser_bridge::send_command("toggle_shuffle");
                            } else {
                                let cur = s
                                    .GetPlaybackInfo()
                                    .ok()
                                    .and_then(|pb| pb.IsShuffleActive().ok())
                                    .and_then(|v| v.Value().ok())
                                    .unwrap_or(false);
                                if let Ok(op) = s.TryChangeShuffleActiveAsync(!cur) {
                                    let _ = await_op(&op, Duration::from_millis(400));
                                }
                            }
                        }
                        MediaCommand::CycleRepeat => {
                            let app_id = s
                                .SourceAppUserModelId()
                                .map(|v| v.to_string())
                                .unwrap_or_default();
                            if prettify_app_id(&app_id) == "Apple Music" {
                                let _ = crate::notifications::cycle_apple_music_repeat_uia();
                            } else if is_browser_app_id(&app_id)
                                && crate::browser_bridge::live_state()
                                    .is_some_and(|st| st.can_repeat)
                            {
                                let _ = crate::browser_bridge::send_command("cycle_repeat");
                            } else {
                                let cur = s
                                    .GetPlaybackInfo()
                                    .ok()
                                    .and_then(|pb| pb.AutoRepeatMode().ok())
                                    .and_then(|v| v.Value().ok())
                                    .unwrap_or(MediaPlaybackAutoRepeatMode::None);
                                let next = match cur {
                                    MediaPlaybackAutoRepeatMode::None => {
                                        MediaPlaybackAutoRepeatMode::List
                                    }
                                    MediaPlaybackAutoRepeatMode::List => {
                                        MediaPlaybackAutoRepeatMode::Track
                                    }
                                    _ => MediaPlaybackAutoRepeatMode::None,
                                };
                                if let Ok(op) = s.TryChangeAutoRepeatModeAsync(next) {
                                    let _ = await_op(&op, Duration::from_millis(400));
                                }
                            }
                        }
                        MediaCommand::SwitchSession(_)
                        | MediaCommand::ToggleLike
                        | MediaCommand::PauseSource { .. } => {}
                    }
                }
            }
        }
    }

    if !handled_by_smtc {
        match cmd {
            MediaCommand::TogglePlay => send_hardware_media_key(VK_MEDIA_PLAY_PAUSE),
            MediaCommand::Next => send_hardware_media_key(VK_MEDIA_NEXT_TRACK),
            MediaCommand::Previous => send_hardware_media_key(VK_MEDIA_PREV_TRACK),
            _ => {}
        }
    }
}

/// Tracks smooth, anti-jitter timeline anchoring for Windows Apple Music (`AppleMusic.exe`),
/// combining cached UI Automation `CurrentTime`/`Duration`/`LCDScrubber` reads with a monotonic
/// fallback clock when the Apple Music window is minimized.
#[derive(Debug, Clone)]
struct AppleMusicSyncState {
    track_key: String,
    track_started_at: Instant,
    last_uia_pos: Option<f64>,
    prev_poll_at: Option<Instant>,
    anchor_pos: f64,
    anchor_at: Instant,
    duration_secs: f64,
    was_playing: bool,
    last_uia_poll: Option<Instant>,
}

impl AppleMusicSyncState {
    fn new(now: Instant) -> Self {
        Self {
            track_key: String::new(),
            track_started_at: now,
            last_uia_pos: None,
            prev_poll_at: None,
            anchor_pos: 0.0,
            anchor_at: now,
            duration_secs: 0.0,
            was_playing: false,
            last_uia_poll: None,
        }
    }

    fn reset(&mut self, track_key: String, dur_secs: f64, is_playing: bool, now: Instant) {
        self.track_key = track_key;
        self.track_started_at = now;
        self.last_uia_pos = None;
        self.prev_poll_at = None;
        self.anchor_pos = 0.0;
        self.anchor_at = now;
        self.duration_secs = dur_secs.max(0.0);
        self.was_playing = is_playing;
        self.last_uia_poll = None;
    }

    fn update(
        &mut self,
        now: Instant,
        is_playing: bool,
        rate: f64,
        uia_sample: Option<crate::notifications::AppleMusicTimeline>,
    ) -> (f64, Instant, f64) {
        let predicted = if self.was_playing {
            let adv = now.duration_since(self.anchor_at).as_secs_f64() * rate.clamp(0.1, 4.0);
            let p = self.anchor_pos + adv;
            if self.duration_secs > 0.0 {
                p.min(self.duration_secs)
            } else {
                p
            }
        } else {
            self.anchor_pos
        };

        if is_playing != self.was_playing {
            self.anchor_pos = predicted;
            self.anchor_at = now;
            self.was_playing = is_playing;
        }

        if let Some(tl) = uia_sample {
            if tl.duration_secs > 0.0 {
                self.duration_secs = tl.duration_secs;
            }
            let sample_pos = if tl.position_secs > 0.0 || tl.duration_secs > 0.0 {
                Some(tl.position_secs)
            } else if let Some(ratio) = tl.progress_ratio {
                if self.duration_secs > 0.0 {
                    Some((ratio * self.duration_secs).clamp(0.0, self.duration_secs))
                } else {
                    None
                }
            } else {
                None
            };

            if let Some(pos) = sample_pos {
                let is_integer_tick = pos.fract().abs() < 0.01;
                let est_pos = if is_integer_tick && is_playing {
                    if self.last_uia_pos.is_none() {
                        if pos > 0.0 { pos + 0.35 } else { 0.0 }
                    } else {
                        let poll_half_lag = self
                            .prev_poll_at
                            .map(|t| now.duration_since(t).as_secs_f64().min(0.6) * 0.5)
                            .unwrap_or(0.2);
                        pos + poll_half_lag
                    }
                } else {
                    pos
                };
                let est_pos = if self.duration_secs > 0.0 {
                    est_pos.min(self.duration_secs)
                } else {
                    est_pos
                };

                let big_drift = (est_pos - predicted).abs() >= 1.5;
                if self.last_uia_pos.is_none() || big_drift || !is_playing {
                    self.anchor_pos = est_pos;
                    self.anchor_at = now;
                } else if est_pos > predicted + 0.20 {
                    // Blend smoothly forward without ever snapping backwards on integer-second UIA ticks
                    self.anchor_pos = predicted + (est_pos - predicted) * 0.5;
                    self.anchor_at = now;
                }
                self.last_uia_pos = Some(pos);
                self.prev_poll_at = Some(now);
            }
        }

        (self.anchor_pos, self.anchor_at, self.duration_secs)
    }
}

/// Manages WinRT SMTC event subscriptions cleanly (unregisters previous tokens on session switch).
struct WatchedSession {
    app_id: String,
    session: GlobalSystemMediaTransportControlsSession,
    tok_props: Option<EventRegistrationToken>,
    tok_playback: Option<EventRegistrationToken>,
    tok_timeline: Option<EventRegistrationToken>,
}

impl WatchedSession {
    fn attach(
        app_id: String,
        session: GlobalSystemMediaTransportControlsSession,
        tx: &Sender<MediaMsg>,
    ) -> Self {
        let tx1 = tx.clone();
        let tok_props = session
            .MediaPropertiesChanged(&TypedEventHandler::<
                GlobalSystemMediaTransportControlsSession,
                MediaPropertiesChangedEventArgs,
            >::new(move |_, _| {
                let _ = tx1.send(MediaMsg::PropsChanged);
                Ok(())
            }))
            .ok();

        let tx2 = tx.clone();
        let tok_playback = session
            .PlaybackInfoChanged(&TypedEventHandler::<
                GlobalSystemMediaTransportControlsSession,
                PlaybackInfoChangedEventArgs,
            >::new(move |_, _| {
                let _ = tx2.send(MediaMsg::SmcEvent);
                Ok(())
            }))
            .ok();

        let tx3 = tx.clone();
        let tok_timeline = session
            .TimelinePropertiesChanged(&TypedEventHandler::<
                GlobalSystemMediaTransportControlsSession,
                TimelinePropertiesChangedEventArgs,
            >::new(move |_, _| {
                let _ = tx3.send(MediaMsg::SmcEvent);
                Ok(())
            }))
            .ok();

        Self {
            app_id,
            session,
            tok_props,
            tok_playback,
            tok_timeline,
        }
    }
}

impl Drop for WatchedSession {
    fn drop(&mut self) {
        if let Some(tok) = self.tok_props.take() {
            let _ = self.session.RemoveMediaPropertiesChanged(tok);
        }
        if let Some(tok) = self.tok_playback.take() {
            let _ = self.session.RemovePlaybackInfoChanged(tok);
        }
        if let Some(tok) = self.tok_timeline.take() {
            let _ = self.session.RemoveTimelinePropertiesChanged(tok);
        }
    }
}

fn attach_manager_events(
    mgr: &GlobalSystemMediaTransportControlsSessionManager,
    tx: &Sender<MediaMsg>,
) -> bool {
    let tx1 = tx.clone();
    let ok1 = mgr
        .SessionsChanged(&TypedEventHandler::<
            GlobalSystemMediaTransportControlsSessionManager,
            SessionsChangedEventArgs,
        >::new(move |_, _| {
            let _ = tx1.send(MediaMsg::SmcEvent);
            Ok(())
        }))
        .is_ok();

    let tx2 = tx.clone();
    let ok2 = mgr
        .CurrentSessionChanged(&TypedEventHandler::<
            GlobalSystemMediaTransportControlsSessionManager,
            CurrentSessionChangedEventArgs,
        >::new(move |_, _| {
            let _ = tx2.send(MediaMsg::SmcEvent);
            Ok(())
        }))
        .is_ok();

    ok1 || ok2
}

fn spawn_media_thread(
    hwnd_raw: isize,
    msg_id: u32,
    latest: Arc<Mutex<MediaInfo>>,
    tx_events: Sender<MediaMsg>,
    rx: Receiver<MediaMsg>,
    web_browsing_mode: Arc<AtomicBool>,
    spotify_client_id: Arc<Mutex<String>>,
) {
    let _ = std::thread::Builder::new()
        .name("media-smtc".to_string())
        .stack_size(256 * 1024)
        .spawn(move || {
            unsafe {
                let _ = CoInitializeEx(None, COINIT_MULTITHREADED);
            }
            {
                let tx_bridge = tx_events.clone();
                crate::browser_bridge::start(Arc::new(move || {
                    let _ = tx_bridge.send(MediaMsg::SmcEvent);
                }));
            }

            let mut manager: Option<GlobalSystemMediaTransportControlsSessionManager> = None;
            let mut mgr_events_ok = false;
            let mut watched_session: Option<WatchedSession> = None;
            let mut pinned_app_id: Option<String> = None;
            let mut active_app_id: Option<String> = None;
            let mut cached_track_key = String::new();
            let mut cached_artist = String::new();
            let mut cached_album = String::new();
            let mut thumb_tracker = ThumbnailTracker::default();
            let mut playing_music_guard: Option<PlayingMusicGuard> = None;
            let mut session_lost_at: Option<Instant> = None;
            let mut empty_title_since: Option<Instant> = None;
            let mut last_apple_music_uia_check: Option<Instant> = None;
            let mut pending_msg: Option<MediaMsg> = None;
            // Track raw SMTC timeline snapshots `(raw_pos_ticks, end_ticks, last_updated_ticks)`
            // so apps with frozen/stale SMTC timelines (like Apple Music Windows) never snap lyrics backwards!
            let mut last_raw_tl: Option<(i64, i64, i64)> = None;
            let mut prev_track_tl_sig: Option<(i64, i64)> = None;
            let mut prev_was_playing = false;
            let mut cached_is_apple_music = false;
            let mut cached_tab_hint: Option<crate::notifications::BrowserTabHint> = None;
            let mut tab_hint_attempts: u8 = 0;
            let mut am_sync = AppleMusicSyncState::new(Instant::now());
            let mut spotify_liked_override: Option<(String, bool)> = None;
            let mut cached_spotify_track_id: Option<(String, String)> = None;
            let mut spotify_checked_key = String::new();

            loop {
                if manager.is_none() {
                    if let Ok(op) = GlobalSystemMediaTransportControlsSessionManager::RequestAsync()
                    {
                        if let Some(m) = await_op(&op, Duration::from_millis(1500)) {
                            mgr_events_ok = attach_manager_events(&m, &tx_events);
                            manager = Some(m);
                        }
                    }
                }

                let mut had_command = false;
                let mut props_changed = false;
                let mut had_smtc_event = false;
                let mut handle_msg = |msg: MediaMsg,
                                      mgr: &Option<GlobalSystemMediaTransportControlsSessionManager>,
                                      pinned: &mut Option<String>,
                                      active_id: Option<&str>,
                                      track_key: &str,
                                      liked_ov: &mut Option<(String, bool)>,
                                      tid_cache: &mut Option<(String, String)>,
                                      checked_key: &mut String| match msg {
                    MediaMsg::Cmd(MediaCommand::ToggleLike) => {
                        let browser_like = active_id
                            .is_some_and(is_browser_app_id)
                            && crate::browser_bridge::live_state().is_some_and(|st| st.can_like);
                        if browser_like {
                            let _ = crate::browser_bridge::send_command("toggle_like");
                            had_smtc_event = true;
                        } else {
                            let cid = spotify_client_id
                                .lock()
                                .map(|g| g.clone())
                                .unwrap_or_default();
                            if !cid.is_empty() && crate::spotify_auth::is_connected() {
                                let tk = track_key.to_string();
                                let cached_tid = tid_cache.as_ref().and_then(|(k, id)| {
                                    if k == &tk {
                                        Some(id.clone())
                                    } else {
                                        None
                                    }
                                });
                                let cur_liked = liked_ov.as_ref().and_then(|(k, l)| {
                                    if k == &tk {
                                        Some(*l)
                                    } else {
                                        None
                                    }
                                });
                                let tx_done = tx_events.clone();
                                let _ = std::thread::Builder::new()
                                    .name("spotify-like-toggle".to_string())
                                    .stack_size(256 * 1024)
                                    .spawn(move || {
                                        let (tid, now_liked) =
                                            if let (Some(id), Some(cur)) = (cached_tid, cur_liked) {
                                                (id, cur)
                                            } else if let Some((id, cur)) =
                                                crate::spotify_auth::fetch_current_track_liked(&cid)
                                            {
                                                (id, cur)
                                            } else {
                                                return;
                                            };
                                        let target = !now_liked;
                                        let liked = if crate::spotify_auth::set_track_liked(
                                            &cid, &tid, target,
                                        ) {
                                            target
                                        } else {
                                            now_liked
                                        };
                                        let _ = tx_done.send(MediaMsg::SpotifyLikedResult {
                                            track_key: tk,
                                            track_id: tid,
                                            liked,
                                        });
                                    });
                            }
                            had_smtc_event = true;
                        }
                    }
                    MediaMsg::Cmd(cmd) => {
                        execute_command(cmd, mgr, pinned, active_id);
                        had_command = true;
                        props_changed = true;
                        had_smtc_event = true;
                    }
                    MediaMsg::PropsChanged => {
                        props_changed = true;
                        had_smtc_event = true;
                    }
                    MediaMsg::SmcEvent => {
                        had_smtc_event = true;
                    }
                    MediaMsg::TriggerSpotifySync => {
                        checked_key.clear();
                        had_smtc_event = true;
                    }
                    MediaMsg::SpotifyLikedResult {
                        track_key: tk,
                        track_id,
                        liked,
                    } => {
                        *tid_cache = Some((tk.clone(), track_id));
                        *liked_ov = Some((tk, liked));
                        had_smtc_event = true;
                    }
                };

                if let Some(msg) = pending_msg.take() {
                    handle_msg(
                        msg,
                        &manager,
                        &mut pinned_app_id,
                        active_app_id.as_deref(),
                        &cached_track_key,
                        &mut spotify_liked_override,
                        &mut cached_spotify_track_id,
                        &mut spotify_checked_key,
                    );
                }
                while let Ok(msg) = rx.try_recv() {
                    handle_msg(
                        msg,
                        &manager,
                        &mut pinned_app_id,
                        active_app_id.as_deref(),
                        &cached_track_key,
                        &mut spotify_liked_override,
                        &mut cached_spotify_track_id,
                        &mut spotify_checked_key,
                    );
                }
                if had_command {
                    std::thread::sleep(Duration::from_millis(45));
                }

                let mut next_info = MediaInfo::default();
                let mut manager_failed = false;
                let mut hold_previous_ui = false;

                if let Some(ref mgr) = manager {
                    // Drop any playing-music guard whose browser has closed completely
                    if let Some(ref g) = playing_music_guard {
                        if let Ok(live) = collect_real_sessions(mgr) {
                            let still_open = live.iter().any(|s| {
                                s.SourceAppUserModelId()
                                    .map(|v| v == g.raw_app_id)
                                    .unwrap_or(false)
                            });
                            if !still_open {
                                playing_music_guard = None;
                            }
                        }
                    }

                    let mut skip_feed_app: Option<String> = None;
                    for _attempt in 0..2 {
                        next_info = MediaInfo::default();
                        hold_previous_ui = false;
                        match pick_session(
                            mgr,
                            &mut pinned_app_id,
                            active_app_id.as_deref(),
                            skip_feed_app.as_deref(),
                        ) {
                            Ok((Some(session), idx, count)) => {
                                session_lost_at = None;
                                let raw_app_id = session
                                    .SourceAppUserModelId()
                                    .map(|s| s.to_string())
                                    .unwrap_or_default();
                                active_app_id = Some(raw_app_id.clone());

                                // Subscribe to WinRT events for the active session (0 polling!)
                                // Check BOTH app_id AND COM session object identity so a recreated
                                // Chromium session never leaves `WatchedSession` attached to a dead COM handle!
                                let need_rebind = watched_session
                                    .as_ref()
                                    .map(|w| w.app_id != raw_app_id || w.session != session)
                                    .unwrap_or(true);
                                if need_rebind {
                                    drop(watched_session.take());
                                    watched_session = Some(WatchedSession::attach(
                                        raw_app_id.clone(),
                                        session.clone(),
                                        &tx_events,
                                    ));
                                }

                                next_info.has_session = true;
                                next_info.session_index = idx;
                                next_info.session_count = count;
                                next_info.app_name = prettify_app_id(&raw_app_id);
                                next_info.raw_app_id = raw_app_id.clone();

                                let mut playback_rate = 1.0f64;
                                if let Ok(pb) = session.GetPlaybackInfo() {
                                    next_info.is_playing = pb.PlaybackStatus().ok()
                                        == Some(
                                            GlobalSystemMediaTransportControlsSessionPlaybackStatus::Playing,
                                        );
                                    if let Ok(rate_ref) = pb.PlaybackRate() {
                                        if let Ok(r) = rate_ref.Value() {
                                            if r > 0.1 && r <= 4.0 {
                                                playback_rate = r;
                                            }
                                        }
                                    }
                                    if let Ok(ctrls) = pb.Controls() {
                                        next_info.can_shuffle =
                                            ctrls.IsShuffleEnabled().unwrap_or(false);
                                        next_info.can_repeat =
                                            ctrls.IsRepeatEnabled().unwrap_or(false);
                                    }
                                    next_info.shuffle_active = pb
                                        .IsShuffleActive()
                                        .ok()
                                        .and_then(|v| v.Value().ok())
                                        .unwrap_or(false);
                                    next_info.repeat_mode = match pb
                                        .AutoRepeatMode()
                                        .ok()
                                        .and_then(|v| v.Value().ok())
                                    {
                                        Some(MediaPlaybackAutoRepeatMode::List) => 1,
                                        Some(MediaPlaybackAutoRepeatMode::Track) => 2,
                                        _ => 0,
                                    };
                                }
                                if next_info.is_apple_music {
                                    next_info.can_shuffle = true;
                                    next_info.can_repeat = true;
                                    if let Some(am_ctrl) =
                                        crate::notifications::read_apple_music_uia_controls()
                                    {
                                        if let Some(sh) = am_ctrl.shuffle {
                                            next_info.shuffle_active = sh;
                                        }
                                        if let Some(rp) = am_ctrl.repeat_mode {
                                            next_info.repeat_mode = rp;
                                        }
                                    }
                                }
                                next_info.playback_rate = playback_rate;
                                let media_props = session
                                    .TryGetMediaPropertiesAsync()
                                    .ok()
                                    .and_then(|op| await_op(&op, Duration::from_millis(600)));
                                if let Some(ref props) = media_props {
                                    next_info.title =
                                        props.Title().map(|s| s.to_string()).unwrap_or_default();
                                    if next_info.app_name == "Apple Music"
                                        && next_info.title.trim().eq_ignore_ascii_case("not playing")
                                    {
                                        next_info.title.clear();
                                    }
                                    next_info.artist =
                                        props.Artist().map(|s| s.to_string()).unwrap_or_default();
                                    next_info.album = props
                                        .AlbumTitle()
                                        .map(|s| s.to_string())
                                        .unwrap_or_default();
                                    // Apple Music Windows packs "Artist — Album" inside Artist and often leaves AlbumTitle empty!
                                    for dash in [" \u{2014} ", " \u{2013} "] {
                                        if let Some((art_part, alb_part)) =
                                            next_info.artist.split_once(dash)
                                        {
                                            let a = art_part.trim().to_string();
                                            let alb = alb_part.trim().to_string();
                                            if !a.is_empty() {
                                                next_info.artist = a;
                                                if next_info.album.trim().is_empty()
                                                    && !alb.is_empty()
                                                {
                                                    next_info.album = alb;
                                                }
                                                break;
                                            }
                                        }
                                    }
                                }

                                // Chrome/YouTube briefly creates a new SMTC session with empty title
                                // while navigating between tracks — hold previous UI smoothly for up to 2.2s!
                                // Skip grace when the user just clicked a command (e.g. SwitchSession) so switching is instant.
                                if !had_command
                                    && next_info.title.trim().is_empty()
                                    && !cached_track_key.is_empty()
                                {
                                    let started =
                                        *empty_title_since.get_or_insert_with(Instant::now);
                                    if started.elapsed() < Duration::from_millis(2200) {
                                        hold_previous_ui = true;
                                    }
                                } else {
                                    empty_title_since = None;
                                }

                                if !hold_previous_ui {
                                    let now_inst = Instant::now();
                                    let tl_opt = session.GetTimelineProperties().ok();
                                    let raw_dur_secs = tl_opt
                                        .as_ref()
                                        .map(|tl| {
                                            let st =
                                                tl.StartTime().map(|t| t.Duration).unwrap_or(0);
                                            let en = tl.EndTime().map(|t| t.Duration).unwrap_or(0);
                                            ((en - st).max(0) as f64) / 10_000_000.0
                                        })
                                        .unwrap_or(0.0);

                                    // Web Browsing Mode: check BEFORE mutating track/thumbnail state so
                                    // scrolling past social/web videos keeps actively playing music AND
                                    // its synced lyrics + album art running seamlessly with zero flicker!
                                    let web_browse = web_browsing_mode.load(Ordering::Relaxed);
                                    let user_pinned_this = pinned_app_id.as_deref()
                                        == Some(next_info.raw_app_id.as_str());
                                    let has_playing_guard = playing_music_guard
                                        .as_ref()
                                        .is_some_and(|g| g.raw_app_id == next_info.raw_app_id);
                                    let is_feed_clip = web_browse
                                        && is_browsing_feed_clip(
                                            &next_info.raw_app_id,
                                            &next_info.title,
                                            &next_info.artist,
                                            &next_info.album,
                                            raw_dur_secs,
                                            has_playing_guard,
                                        );
                                    let held_music = if is_feed_clip {
                                        playing_music_guard
                                            .as_ref()
                                            .filter(|g| g.raw_app_id == next_info.raw_app_id)
                                            .and_then(|g| {
                                                g.extrapolated_position(now_inst)
                                                    .map(|est| (g.clone(), est))
                                            })
                                    } else {
                                        None
                                    };

                                    // If user explicitly switched (`1/2 <-> 2/2`) to this session and
                                    // there is no active music guard, NEVER blank out the Island or drop
                                    // the `1/2` switcher — show the real session honestly!
                                    let suppress_feed_clip =
                                        is_feed_clip && (held_music.is_some() || !user_pinned_this);

                                    if suppress_feed_clip {
                                        if let Some((guard, est_pos)) = held_music {
                                            // Hold the real playing music track & synced lyrics intact!
                                            // Keep `cached_track_key` and `thumb_tracker` untouched so
                                            // UI sees zero track change, zero art flicker, and zero lyric drop.
                                            next_info.app_name = guard.app_name;
                                            next_info.title = guard.title;
                                            next_info.artist = guard.artist;
                                            next_info.album = guard.album;
                                            next_info.is_apple_music = guard.is_apple_music;
                                            next_info.is_playing = true;
                                            next_info.playback_rate = guard.playback_rate;
                                            next_info.position_secs =
                                                (est_pos * 100.0).round() / 100.0;
                                            next_info.duration_secs = guard.duration_secs;
                                            next_info.has_valid_position = true;
                                            next_info.position_updated_at = Some(now_inst);
                                            next_info.thumbnail_id = guard.thumbnail_id;
                                            next_info.thumbnail_bytes = None;
                                            next_info.browser_tab_hint = guard.tab_hint;
                                        } else if count > 1 && skip_feed_app.is_none() {
                                            // Another real SMTC session (e.g. Edge / Spotify) is open:
                                            // fall back to it instead of wiping out the Island and hiding `1/2`!
                                            if playing_music_guard
                                                .as_ref()
                                                .is_some_and(|g| g.raw_app_id == raw_app_id)
                                            {
                                                playing_music_guard = None;
                                            }
                                            skip_feed_app = Some(raw_app_id);
                                            continue;
                                        } else {
                                            // Only session open is a noisy feed clip with no music playing:
                                            // keep Island calm.
                                            if playing_music_guard
                                                .as_ref()
                                                .is_some_and(|g| g.raw_app_id == raw_app_id)
                                            {
                                                playing_music_guard = None;
                                            }
                                            thumb_tracker.reset();
                                            cached_track_key.clear();
                                            cached_artist.clear();
                                            cached_album.clear();
                                            cached_is_apple_music = false;
                                            cached_tab_hint = None;
                                            next_info = MediaInfo::default();
                                        }
                                    } else {
                                        let key = format!(
                                            "{}|{}|{}",
                                            next_info.app_name, next_info.title, next_info.artist
                                        );
                                        let track_changed = key != cached_track_key;
                                        if track_changed {
                                            let allow_same_art = tracks_may_share_artwork(
                                                &cached_artist,
                                                &cached_album,
                                                &next_info.artist,
                                                &next_info.album,
                                            );
                                            prev_track_tl_sig =
                                                last_raw_tl.map(|(p, e, _)| (p, e));
                                            last_raw_tl = None;
                                            cached_track_key = key;
                                            cached_artist = next_info.artist.clone();
                                            cached_album = next_info.album.clone();
                                            thumb_tracker
                                                .on_track_changed(now_inst, allow_same_art);
                                        }

                                        if let Some(ref tl) = tl_opt {
                                            let start_ticks =
                                                tl.StartTime().map(|t| t.Duration).unwrap_or(0);
                                            let end_ticks =
                                                tl.EndTime().map(|t| t.Duration).unwrap_or(0);
                                            let raw_pos_ticks =
                                                tl.Position().map(|t| t.Duration).unwrap_or(0);
                                            let last_upd_ticks = tl
                                                .LastUpdatedTime()
                                                .map(|t| t.UniversalTime)
                                                .unwrap_or(0);

                                            let dur_secs = raw_dur_secs;
                                            let mut pos_secs =
                                                ((raw_pos_ticks - start_ticks).max(0) as f64)
                                                    / 10_000_000.0;

                                            // Guard 1: Right after switching tracks, Apple Music Windows can still report
                                            // the PREVIOUS track's old Position/EndTime for ~300-800ms. Ignore stale data!
                                            let stale_prev_track = prev_track_tl_sig
                                                .map(|(pp, pe)| {
                                                    pp == raw_pos_ticks
                                                        && pe == end_ticks
                                                        && raw_pos_ticks > 20_000_000
                                                })
                                                .unwrap_or(false);
                                            if !stale_prev_track {
                                                prev_track_tl_sig = None;
                                            }

                                            // Compute elapsed since SMTC LastUpdatedTime (works even if EndTime == 0!)
                                            let mut live_extrapolated = false;
                                            if next_info.is_playing && last_upd_ticks > 0 {
                                                let elapsed = (current_winrt_ticks()
                                                    - last_upd_ticks)
                                                    as f64
                                                    / 10_000_000.0;
                                                let max_elapsed = if dur_secs > 0.0 {
                                                    dur_secs + 5.0
                                                } else {
                                                    3600.0
                                                };
                                                if elapsed >= -0.25 && elapsed < max_elapsed {
                                                    let adv = elapsed.max(0.0) * playback_rate;
                                                    pos_secs = if dur_secs > 0.0 {
                                                        (pos_secs + adv).min(dur_secs)
                                                    } else {
                                                        pos_secs + adv
                                                    };
                                                    live_extrapolated = true;
                                                }
                                            }

                                            let cur_raw = (raw_pos_ticks, end_ticks, last_upd_ticks);
                                            let raw_unchanged = last_raw_tl
                                                .map(|(p, _, u)| {
                                                    p == raw_pos_ticks && u == last_upd_ticks
                                                })
                                                .unwrap_or(false);
                                            let playing_state_changed =
                                                next_info.is_playing != prev_was_playing;

                                            // Guard 2: Apps like Apple Music Windows often leave Position=0 (or last seek)
                                            // with LastUpdatedTime=0 (or stale/local) without advancing between polls.
                                            // Detect frozen timeline so we NEVER snap the UI progress/lyrics backwards!
                                            let timeline_frozen = next_info.is_playing
                                                && !track_changed
                                                && !playing_state_changed
                                                && !live_extrapolated
                                                && (raw_unchanged
                                                    || (raw_pos_ticks == 0 && last_upd_ticks <= 0));

                                            let has_any_tl = dur_secs > 0.0 || pos_secs > 0.0;
                                            if stale_prev_track {
                                                next_info.duration_secs = 0.0;
                                                next_info.position_secs = 0.0;
                                                next_info.has_valid_position = false;
                                            } else {
                                                next_info.duration_secs = dur_secs.round();
                                                next_info.position_secs =
                                                    (pos_secs * 100.0).round() / 100.0;
                                                next_info.position_updated_at = Some(now_inst);
                                                next_info.has_valid_position = has_any_tl
                                                    && !timeline_frozen
                                                    && (live_extrapolated
                                                        || raw_pos_ticks > 0
                                                        || track_changed
                                                        || !next_info.is_playing);
                                                last_raw_tl = Some(cur_raw);
                                            }
                                            prev_was_playing = next_info.is_playing;
                                        }

                                        // Hybrid Apple Music Windows timeline: Apple Music's WinRT SMTC
                                        // often reports frozen/0:00 position & duration. Use cached Win32
                                        // UI Automation (`CurrentTime`/`Duration`/`LCDScrubber`) when visible,
                                        // falling back smoothly to a monotonic track clock when minimized.
                                        if next_info.app_name == "Apple Music"
                                            && !next_info.title.trim().is_empty()
                                        {
                                            let am_key = format!(
                                                "{}|{}",
                                                next_info.title.trim(),
                                                next_info.artist.trim()
                                            );
                                            if am_sync.track_key != am_key {
                                                am_sync.reset(
                                                    am_key,
                                                    next_info.duration_secs,
                                                    next_info.is_playing,
                                                    now_inst,
                                                );
                                            }
                                            if !next_info.has_valid_position
                                                || next_info.duration_secs <= 0.0
                                            {
                                                let poll_interval = if am_sync
                                                    .track_started_at
                                                    .elapsed()
                                                    < Duration::from_millis(2500)
                                                {
                                                    Duration::from_millis(250)
                                                } else {
                                                    Duration::from_millis(850)
                                                };
                                                let poll_due = track_changed
                                                    || props_changed
                                                    || had_command
                                                    || (next_info.is_playing
                                                        && am_sync
                                                            .last_uia_poll
                                                            .map(|t| t.elapsed() >= poll_interval)
                                                            .unwrap_or(true));
                                                let uia_sample = if poll_due {
                                                    am_sync.last_uia_poll = Some(now_inst);
                                                    crate::notifications::read_apple_music_uia_timeline()
                                                } else {
                                                    None
                                                };
                                                let (pos, at, dur) = am_sync.update(
                                                    now_inst,
                                                    next_info.is_playing,
                                                    playback_rate,
                                                    uia_sample,
                                                );
                                                if !next_info.has_valid_position {
                                                    next_info.position_secs =
                                                        (pos * 100.0).round() / 100.0;
                                                    next_info.position_updated_at = Some(at);
                                                    next_info.has_valid_position = true;
                                                }
                                                if next_info.duration_secs <= 0.0 && dur > 0.0 {
                                                    next_info.duration_secs = dur.round();
                                                }
                                            }
                                        }

                                        // Capture browser tab hint in ONE throttled UIA pass so
                                        // clicking the source badge or double-clicking jumps straight
                                        // back to the playing browser tab (including Apple Music Web).
                                        if next_info.app_name == "Apple Music" {
                                            cached_is_apple_music = true;
                                            cached_tab_hint = None;
                                            tab_hint_attempts = 0;
                                        } else if !is_browser_app_id(&next_info.raw_app_id)
                                            || next_info.title.trim().is_empty()
                                        {
                                            cached_is_apple_music = false;
                                            cached_tab_hint = None;
                                            tab_hint_attempts = 0;
                                        } else if track_changed
                                            || (cached_tab_hint.is_none() && tab_hint_attempts < 2)
                                        {
                                            let cooldown_ok = last_apple_music_uia_check
                                                .map(|t| t.elapsed() >= Duration::from_millis(1200))
                                                .unwrap_or(true);
                                            if track_changed {
                                                cached_tab_hint = None;
                                                tab_hint_attempts = 0;
                                            }
                                            if cooldown_ok {
                                                last_apple_music_uia_check = Some(Instant::now());
                                                tab_hint_attempts = tab_hint_attempts.saturating_add(1);
                                                let (is_am, hint) =
                                                    crate::notifications::inspect_browser_media_tab(
                                                        &next_info.raw_app_id,
                                                        &next_info.app_name,
                                                        &next_info.title,
                                                        &next_info.artist,
                                                        &next_info.album,
                                                        next_info.is_playing,
                                                    );
                                                cached_is_apple_music = is_am;
                                                if hint.is_some() {
                                                    cached_tab_hint = hint;
                                                }
                                            } else if track_changed {
                                                cached_is_apple_music = false;
                                            }
                                        }
                                        next_info.is_apple_music = cached_is_apple_music;
                                        next_info.browser_tab_hint = cached_tab_hint.clone();

                                        // Re-check & hash thumbnail on track change, every MediaPropertiesChanged
                                        // (Chromium Event 2 sends updated art under the SAME title/artist!), and
                                        // during the 4.5s post-track-change retry window.
                                        let mut fresh_thumb: Option<Arc<Vec<u8>>> = None;
                                        if thumb_tracker.should_read(track_changed, props_changed) {
                                            let bytes = media_props
                                                .as_ref()
                                                .and_then(read_thumbnail_from_props);
                                            fresh_thumb = thumb_tracker.apply_bytes(bytes, now_inst);
                                        }
                                        next_info.thumbnail_bytes = fresh_thumb;
                                        next_info.thumbnail_id = thumb_tracker.current_id;
                                        if track_changed {
                                            spotify_liked_override = None;
                                            cached_spotify_track_id = None;
                                            spotify_checked_key.clear();
                                        }
                                        let is_spotify_session = next_info
                                            .app_name
                                            .eq_ignore_ascii_case("Spotify")
                                            || cached_tab_hint
                                                .as_ref()
                                                .is_some_and(|h| h.is_spotify_web);
                                        if is_spotify_session
                                            && !cached_track_key.is_empty()
                                            && spotify_checked_key != cached_track_key
                                            && crate::spotify_auth::is_connected()
                                        {
                                            let cid = spotify_client_id
                                                .lock()
                                                .map(|g| g.clone())
                                                .unwrap_or_default();
                                            if !cid.is_empty() {
                                                spotify_checked_key = cached_track_key.clone();
                                                let tk = cached_track_key.clone();
                                                let tx_done = tx_events.clone();
                                                let _ = std::thread::Builder::new()
                                                    .name("spotify-like-sync".to_string())
                                                    .stack_size(256 * 1024)
                                                    .spawn(move || {
                                                        std::thread::sleep(Duration::from_millis(250));
                                                        let res = crate::spotify_auth::fetch_current_track_liked(&cid)
                                                            .or_else(|| {
                                                                std::thread::sleep(Duration::from_millis(900));
                                                                crate::spotify_auth::fetch_current_track_liked(&cid)
                                                            });
                                                        if let Some((tid, liked)) = res {
                                                            let _ = tx_done.send(
                                                                MediaMsg::SpotifyLikedResult {
                                                                    track_key: tk,
                                                                    track_id: tid,
                                                                    liked,
                                                                },
                                                            );
                                                        }
                                                    });
                                            }
                                        }
                                        next_info.spotify_liked = spotify_liked_override
                                            .as_ref()
                                            .and_then(|(k, liked)| {
                                                if k == &cached_track_key {
                                                    Some(*liked)
                                                } else {
                                                    None
                                                }
                                            });
                                        if is_browser_app_id(&next_info.raw_app_id) {
                                            if let Some(bs) = crate::browser_bridge::live_state() {
                                                next_info.can_shuffle = bs.can_shuffle;
                                                next_info.can_repeat = bs.can_repeat;
                                                next_info.can_like = bs.can_like;
                                                if let Some(sh) = bs.shuffle {
                                                    next_info.shuffle_active = sh;
                                                }
                                                if let Some(rp) = bs.repeat {
                                                    next_info.repeat_mode = rp;
                                                }
                                                if let Some(lk) = bs.liked {
                                                    next_info.spotify_liked = Some(lk);
                                                }
                                            }
                                        }

                                        // Maintain the single-track PlayingMusicGuard ONLY for actively
                                        // playing real browser music; only clear THIS browser's guard
                                        // when THIS SAME browser pauses (never clear Chrome's guard just
                                        // because the user clicked `1/2` to view Edge!).
                                        let is_real_browser_music = is_browser_app_id(
                                            &next_info.raw_app_id,
                                        ) && next_info.is_playing
                                            && !next_info.title.trim().is_empty()
                                            && (!next_info.artist.trim().is_empty()
                                                || next_info.duration_secs >= 60.0)
                                            && !is_browsing_feed_clip(
                                                &next_info.raw_app_id,
                                                &next_info.title,
                                                &next_info.artist,
                                                &next_info.album,
                                                next_info.duration_secs,
                                                false,
                                            );
                                        if is_real_browser_music {
                                            let (guard_pos, guard_at) =
                                                if next_info.has_valid_position {
                                                    (next_info.position_secs, now_inst)
                                                } else if let Some(ref prev) = playing_music_guard {
                                                    if prev.raw_app_id == next_info.raw_app_id
                                                        && prev.title == next_info.title
                                                        && prev.artist == next_info.artist
                                                    {
                                                        (prev.position_secs, prev.captured_at)
                                                    } else {
                                                        (next_info.position_secs, now_inst)
                                                    }
                                                } else {
                                                    (next_info.position_secs, now_inst)
                                                };
                                            playing_music_guard = Some(PlayingMusicGuard {
                                                raw_app_id: next_info.raw_app_id.clone(),
                                                app_name: next_info.app_name.clone(),
                                                title: next_info.title.clone(),
                                                artist: next_info.artist.clone(),
                                                album: next_info.album.clone(),
                                                is_apple_music: next_info.is_apple_music,
                                                playback_rate: next_info.effective_rate(),
                                                position_secs: guard_pos,
                                                duration_secs: next_info.duration_secs,
                                                thumbnail_id: next_info.thumbnail_id,
                                                tab_hint: next_info.browser_tab_hint.clone(),
                                                captured_at: guard_at,
                                            });
                                        } else if playing_music_guard
                                            .as_ref()
                                            .is_some_and(|g| g.raw_app_id == next_info.raw_app_id)
                                        {
                                            playing_music_guard = None;
                                        }
                                    }
                                }
                            }
                            Ok((None, _, _)) => {
                                watched_session = None;
                                empty_title_since = None;
                                // Grace period (2.2s): Chrome tears down the old SMTC session briefly while
                                // navigating YouTube Video 1 -> Video 2. Hold previous track smoothly so
                                // "Ready for Music" NEVER flashes between songs!
                                if !cached_track_key.is_empty() {
                                    let lost = *session_lost_at.get_or_insert_with(Instant::now);
                                    if lost.elapsed() < Duration::from_millis(2200) {
                                        hold_previous_ui = true;
                                    }
                                }
                                if !hold_previous_ui {
                                    session_lost_at = None;
                                    active_app_id = None;
                                    playing_music_guard = None;
                                    cached_track_key.clear();
                                    cached_artist.clear();
                                    cached_album.clear();
                                    cached_is_apple_music = false;
                                    cached_tab_hint = None;
                                    thumb_tracker.reset();
                                    if let Some(yt) = detect_youtube_window_fallback() {
                                        next_info = yt;
                                    }
                                }
                            }
                            Err(_) => {
                                manager_failed = true;
                            }
                        }
                        break;
                    }
                }

                if manager_failed {
                    watched_session = None;
                    manager = None;
                    mgr_events_ok = false;
                }

                let mut changed = false;
                if !hold_previous_ui {
                    if let Ok(mut guard) = latest.lock() {
                        // Preserve unread fresh thumbnail bytes if UI hasn't picked up the previous frame yet
                        let had_pending_bytes = guard.thumbnail_id == next_info.thumbnail_id
                            && next_info.thumbnail_bytes.is_none()
                            && guard.thumbnail_bytes.is_some();
                        let metadata_changed = guard.has_session != next_info.has_session
                            || guard.is_playing != next_info.is_playing
                            || guard.title != next_info.title
                            || guard.artist != next_info.artist
                            || guard.album != next_info.album
                            || guard.app_name != next_info.app_name
                            || guard.is_apple_music != next_info.is_apple_music
                            || guard.duration_secs != next_info.duration_secs
                            || (guard.effective_rate() - next_info.effective_rate()).abs() > 0.005
                            || guard.thumbnail_id != next_info.thumbnail_id
                            || guard.spotify_liked != next_info.spotify_liked
                            || guard.shuffle_active != next_info.shuffle_active
                            || guard.repeat_mode != next_info.repeat_mode
                            || guard.can_shuffle != next_info.can_shuffle
                            || guard.can_repeat != next_info.can_repeat
                            || guard.can_like != next_info.can_like
                            || guard.browser_tab_hint != next_info.browser_tab_hint
                            || guard.session_index != next_info.session_index
                            || guard.session_count != next_info.session_count;

                        let pos_drifted = if !next_info.has_valid_position {
                            false
                        } else if had_smtc_event {
                            (guard.position_secs - next_info.position_secs).abs() >= 0.05
                        } else if guard.is_playing {
                            let expected = guard.position_secs
                                + guard
                                    .position_updated_at
                                    .map(|t| t.elapsed().as_secs_f64())
                                    .unwrap_or(0.0)
                                    * guard.effective_rate();
                            (expected - next_info.position_secs).abs() >= 0.25
                        } else {
                            (guard.position_secs - next_info.position_secs).abs() >= 0.10
                        };

                        if metadata_changed || pos_drifted || next_info.thumbnail_bytes.is_some() {
                            if had_pending_bytes {
                                next_info.thumbnail_bytes = guard.thumbnail_bytes.take();
                            }
                            // Preserve running position if this update was metadata/art-only with frozen timeline
                            if !next_info.has_valid_position
                                && guard.title == next_info.title
                                && guard.artist == next_info.artist
                            {
                                next_info.position_secs = guard.position_secs;
                                next_info.position_updated_at = guard.position_updated_at;
                            }
                            *guard = next_info;
                            changed = true;
                        }
                    }
                }
                if changed {
                    unsafe {
                        let _ = PostMessageW(
                            HWND(hwnd_raw as *mut _),
                            msg_id,
                            WPARAM(0),
                            LPARAM(0),
                        );
                    }
                }

                // Event-driven wait: SMTC events & user commands wake us instantaneously (<2ms)!
                // Fast check only during 2s track-transition / session-grace window.
                let (playing, has_sess, is_browser, is_am_desktop) = latest
                    .lock()
                    .map(|g| {
                        (
                            g.is_playing,
                            g.has_session,
                            is_browser_app_id(&g.raw_app_id),
                            g.app_name == "Apple Music",
                        )
                    })
                    .unwrap_or((false, false, false, false));

                let wait_ms = if hold_previous_ui
                    || (has_sess && thumb_tracker.is_retrying(Instant::now()))
                {
                    250
                } else if playing && is_am_desktop {
                    450 // Fast cached UIA second-boundary tracking while Apple Music plays (<0.1% CPU)
                } else if !mgr_events_ok {
                    if playing { 1500 } else { 4000 }
                } else if playing {
                    2_000 // Tight 2s Spotify/Chrome drift resync (only notifies UI if drift >= 250ms!)
                } else if has_sess && is_browser {
                    4_000 // Paused browser tab: quick recovery when switching back from scrolling videos
                } else if has_sess {
                    30_000 // Paused dedicated music app: 100% event-driven wake on resume/track change
                } else {
                    8_000 // Deep idle (only for YouTube window title fallback)
                };

                match rx.recv_timeout(Duration::from_millis(wait_ms)) {
                    Ok(msg) => pending_msg = Some(msg),
                    Err(RecvTimeoutError::Timeout) => {}
                    Err(RecvTimeoutError::Disconnected) => break,
                }
            }
        });
}

pub fn start_media_service(
    hwnd_raw: isize,
    msg_id: u32,
    initial_web_browsing_mode: bool,
) -> MediaController {
    let latest = Arc::new(Mutex::new(MediaInfo::default()));
    let (tx, rx) = mpsc::channel();
    let web_browsing_mode = Arc::new(AtomicBool::new(initial_web_browsing_mode));
    let spotify_client_id = Arc::new(Mutex::new(String::new()));
    spawn_media_thread(
        hwnd_raw,
        msg_id,
        latest.clone(),
        tx.clone(),
        rx,
        web_browsing_mode.clone(),
        spotify_client_id.clone(),
    );
    MediaController {
        latest,
        tx,
        web_browsing_mode,
        spotify_client_id,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn browser_video_scroll_does_not_hijack_playing_music_app() {
        let sessions = vec![
            SessionCandidate {
                app_id: "chrome.exe",
                is_playing: true,
                is_current: true,
            },
            SessionCandidate {
                app_id: "Spotify.exe",
                is_playing: true,
                is_current: false,
            },
        ];
        // Even when Chrome is at index 0 & marked current, active playing Spotify stays sticky!
        assert_eq!(
            select_best_session_idx(&sessions, None, Some("Spotify.exe")),
            Some(1)
        );
        // Even on cold start (no active session), dedicated music app outranks browser video!
        assert_eq!(select_best_session_idx(&sessions, None, None), Some(1));
    }

    #[test]
    fn paused_music_app_stays_sticky_over_paused_browser_video() {
        let sessions = vec![
            SessionCandidate {
                app_id: "msedge.exe",
                is_playing: false,
                is_current: true,
            },
            SessionCandidate {
                app_id: "Spotify.exe",
                is_playing: false,
                is_current: false,
            },
        ];
        assert_eq!(
            select_best_session_idx(&sessions, None, Some("Spotify.exe")),
            Some(1)
        );
    }

    #[test]
    fn thumbnail_tracker_rejects_stale_prev_track_art_and_accepts_event2() {
        let mut tracker = ThumbnailTracker::default();
        let t0 = Instant::now();
        let art_a = Arc::new(vec![1u8; 64]);
        let art_b = Arc::new(vec![2u8; 96]);

        // Track A loads its artwork cleanly
        tracker.on_track_changed(t0, false);
        assert!(tracker.apply_bytes(Some(art_a.clone()), t0).is_some());
        assert_eq!(tracker.current_id, 1);

        // Track B (different artist, e.g. "Về Đi Em" -> "Nắng Lên" or "Threads"):
        // Event 1 still carries Track A's stale bytes -> MUST be rejected (id stays 0!)
        let t1 = t0 + Duration::from_secs(10);
        tracker.on_track_changed(
            t1,
            tracks_may_share_artwork("Trúc Nhân, Rhymastic", "Về Đi Em", "Vietsub Mỗi Ngày", ""),
        );
        assert_eq!(tracker.current_id, 0);
        assert!(tracker.apply_bytes(Some(art_a.clone()), t1).is_none());
        assert_eq!(tracker.current_id, 0);

        // Even 3 seconds later, Track A's art must NEVER leak onto unrelated Track B / Threads!
        let t2 = t1 + Duration::from_secs(3);
        assert!(tracker.apply_bytes(Some(art_a.clone()), t2).is_none());
        assert_eq!(tracker.current_id, 0);

        // Event 2 arrives with Track B's real artwork -> accepted immediately!
        let t3 = t1 + Duration::from_millis(450);
        let accepted = tracker.apply_bytes(Some(art_b.clone()), t3);
        assert!(accepted.is_some());
        assert_eq!(tracker.current_id, 2);

        // Same-album Track C -> Track D shares identical album art: held during 2.2s race window,
        // then accepted cleanly once grace expires!
        let t4 = t1 + Duration::from_secs(20);
        tracker.on_track_changed(
            t4,
            tracks_may_share_artwork("Artist", "Same Album", "Artist", "Same Album"),
        );
        assert!(tracker.apply_bytes(Some(art_b.clone()), t4).is_none());
        assert_eq!(tracker.current_id, 0);
        let t5 = t4 + THUMB_STALE_REJECT_WINDOW + Duration::from_millis(50);
        assert!(tracker.apply_bytes(Some(art_b), t5).is_some());
        assert_eq!(tracker.current_id, 3);
    }

    #[test]
    fn web_browsing_mode_filters_short_clips_and_social_feeds_only() {
        assert!(is_browsing_feed_clip(
            "chrome.exe",
            "(1) Trang chủ • Threads",
            "",
            "",
            0.0,
            false
        ));
        assert!(is_browsing_feed_clip(
            "chrome.exe",
            "Funny cat video #shorts",
            "Random Channel",
            "",
            25.0,
            false
        ));
        assert!(is_browsing_feed_clip(
            "msedge.exe",
            "Watch | TikTok",
            "Creator",
            "",
            60.0,
            false
        ));
        // Social feeds with populated artist (e.g. Facebook Reels) are still caught
        assert!(is_browsing_feed_clip(
            "chrome.exe",
            "Funny clip | Facebook",
            "Some Page",
            "",
            75.0,
            false
        ));
        // While real music is actively playing, ANY unattributed HTML5 video on any website is caught
        assert!(is_browsing_feed_clip(
            "chrome.exe",
            "Tin tức mới nhất hôm nay",
            "",
            "",
            120.0,
            true
        ));
        // Full-length music videos & songs with artist metadata are NEVER filtered
        assert!(!is_browsing_feed_clip(
            "chrome.exe",
            "NGƯỜI NHƯ ANH | MAI TIẾN DŨNG | OFFICIAL MV",
            "MAI TIẾN DŨNG [OFFICIAL CHANNEL]",
            "",
            301.0,
            true
        ));
        assert!(!is_browsing_feed_clip(
            "Spotify.exe",
            "Short Interlude",
            "Artist",
            "Album",
            30.0,
            true
        ));

        // PlayingMusicGuard extrapolates honestly and expires once the song finishes
        let t0 = Instant::now();
        let guard = PlayingMusicGuard {
            raw_app_id: "chrome.exe".into(),
            app_name: "Chrome".into(),
            title: "NGƯỜI NHƯ ANH".into(),
            artist: "MAI TIẾN DŨNG".into(),
            album: String::new(),
            is_apple_music: false,
            playback_rate: 1.0,
            position_secs: 290.0,
            duration_secs: 301.0,
            thumbnail_id: 7,
            tab_hint: None,
            captured_at: t0,
        };
        let mid = guard
            .extrapolated_position(t0 + Duration::from_secs(5))
            .expect("should keep running mid-song");
        assert!((mid - 295.0).abs() < 0.05);
        assert!(guard
            .extrapolated_position(t0 + Duration::from_secs(12))
            .is_none());
    }

    #[test]
    fn manual_pin_survives_session_reordering() {
        let sessions = vec![
            SessionCandidate {
                app_id: "Spotify.exe",
                is_playing: true,
                is_current: true,
            },
            SessionCandidate {
                app_id: "chrome.exe",
                is_playing: false,
                is_current: false,
            },
        ];
        assert_eq!(
            select_best_session_idx(&sessions, Some("chrome.exe"), Some("Spotify.exe")),
            Some(1)
        );
    }

    #[test]
    fn apple_music_sync_anchors_second_boundaries_and_survives_minimize() {
        use crate::notifications::AppleMusicTimeline;

        let t0 = Instant::now();
        let mut st = AppleMusicSyncState::new(t0);
        st.reset("Song|Artist".to_string(), 0.0, true, t0);

        // First UIA sample at 12s / 210s applies +0.35s midpoint offset to eliminate integer-truncation lag
        let (p1, at1, d1) = st.update(
            t0 + Duration::from_millis(200),
            true,
            1.0,
            Some(AppleMusicTimeline {
                position_secs: 12.0,
                duration_secs: 210.0,
                progress_ratio: None,
            }),
        );
        assert!((p1 - 12.35).abs() < 0.01);
        assert_eq!(at1, t0 + Duration::from_millis(200));
        assert_eq!(d1, 210.0);

        // Same UIA integer second 450ms later must NEVER snap anchor backwards!
        let (p2, at2, _) = st.update(
            t0 + Duration::from_millis(650),
            true,
            1.0,
            Some(AppleMusicTimeline {
                position_secs: 12.0,
                duration_secs: 210.0,
                progress_ratio: None,
            }),
        );
        assert_eq!(p2, p1);
        assert_eq!(at2, at1);

        // Next integer second (13s) stays monotonic (no backward jump)
        let (p3, _, _) = st.update(
            t0 + Duration::from_millis(1200),
            true,
            1.0,
            Some(AppleMusicTimeline {
                position_secs: 13.0,
                duration_secs: 210.0,
                progress_ratio: None,
            }),
        );
        assert!(p3 >= p2);

        // User seek (>= 1.5s jump) snaps immediately
        let (p_seek, at_seek, _) = st.update(
            t0 + Duration::from_millis(2000),
            true,
            1.0,
            Some(AppleMusicTimeline {
                position_secs: 45.0,
                duration_secs: 210.0,
                progress_ratio: None,
            }),
        );
        assert!((45.0..=45.5).contains(&p_seek));
        assert_eq!(at_seek, t0 + Duration::from_millis(2000));

        // Window minimized (UIA = None) + paused after 1.5s freezes at ~46.5s cleanly
        let (p4, _, _) = st.update(t0 + Duration::from_millis(3500), false, 1.0, None);
        assert!((p4 - (p_seek + 1.5)).abs() < 0.05);
    }
}
