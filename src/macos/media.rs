use std::collections::HashMap;
use std::hash::{Hash, Hasher};
use std::path::Path;
use std::process::Command;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::mpsc::{self, Receiver, RecvTimeoutError, Sender};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

#[derive(Debug, Clone, Default)]
pub struct MediaInfo {
    pub has_session: bool,
    pub is_playing: bool,
    pub title: String,
    pub artist: String,
    pub album: String,
    pub app_name: String,
    pub raw_app_id: String,
    pub is_apple_music: bool,
    pub position_secs: f64,
    pub position_updated_at: Option<Instant>,
    pub has_valid_position: bool,
    pub duration_secs: f64,
    pub playback_rate: f64,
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
    #[allow(dead_code)]
    PauseSource {
        pause_spotify: bool,
        pause_browsers: bool,
        clear_pin: bool,
    },
}

enum MediaMsg {
    Cmd(MediaCommand),
    Refresh,
}

pub struct MediaController {
    pub latest: Arc<Mutex<MediaInfo>>,
    tx: Sender<MediaMsg>,
    web_browsing_mode: Arc<AtomicBool>,
}

impl MediaController {
    pub fn send(&self, cmd: MediaCommand) {
        let _ = self.tx.send(MediaMsg::Cmd(cmd));
    }

    pub fn set_web_browsing_mode(&self, enabled: bool) {
        self.web_browsing_mode.store(enabled, Ordering::Relaxed);
        let _ = self.tx.send(MediaMsg::Refresh);
    }
}

#[derive(Clone, Debug)]
struct SessionSnapshot {
    id: String,
    app_name: String,
    bundle_id: String,
    is_apple_music: bool,
    is_playing: bool,
    title: String,
    artist: String,
    album: String,
    position_secs: f64,
    duration_secs: f64,
    playback_rate: f64,
    art_url: String,
    art_base64: String,
    tab_title: String,
    via_media_control: bool,
}

fn find_media_control_bin() -> Option<String> {
    for path in [
        "/opt/homebrew/bin/media-control",
        "/usr/local/bin/media-control",
    ] {
        if Path::new(path).is_file() {
            return Some(path.to_string());
        }
    }
    if let Ok(out) = Command::new("/usr/bin/which").arg("media-control").output() {
        if out.status.success() {
            let p = String::from_utf8_lossy(&out.stdout).trim().to_string();
            if !p.is_empty() && Path::new(&p).is_file() {
                return Some(p);
            }
        }
    }
    None
}

fn hash_bytes(bytes: &[u8]) -> u64 {
    let mut h = std::collections::hash_map::DefaultHasher::new();
    bytes.hash(&mut h);
    h.finish()
}

fn friendly_bundle_name(bundle_id: &str) -> String {
    let low = bundle_id.to_lowercase();
    if low.contains("spotify") {
        "Spotify".to_string()
    } else if low.contains("com.apple.music") {
        "Apple Music".to_string()
    } else if low.contains("chrome") {
        "Chrome".to_string()
    } else if low.contains("brave") {
        "Brave".to_string()
    } else if low.contains("edgemac") || low.contains("edge") {
        "Edge".to_string()
    } else if low.contains("arc") || low.contains("company.thebrowser") {
        "Arc".to_string()
    } else if low.contains("safari") || low.contains("webkit") {
        "Safari".to_string()
    } else if low.contains("firefox") {
        "Firefox".to_string()
    } else if low.contains("vlc") {
        "VLC".to_string()
    } else if low.contains("iina") {
        "IINA".to_string()
    } else {
        bundle_id
            .rsplit('.')
            .next()
            .filter(|s| !s.is_empty())
            .unwrap_or("Media")
            .to_string()
    }
}

fn decode_base64(input: &str) -> Option<Vec<u8>> {
    let mut out = Vec::with_capacity((input.len() * 3) / 4);
    let mut buf: u32 = 0;
    let mut bits: u32 = 0;
    for b in input.bytes() {
        let val = match b {
            b'A'..=b'Z' => (b - b'A') as u32,
            b'a'..=b'z' => (b - b'a' + 26) as u32,
            b'0'..=b'9' => (b - b'0' + 52) as u32,
            b'+' => 62,
            b'/' => 63,
            b'=' | b'\n' | b'\r' | b' ' | b'\t' => continue,
            _ => return None,
        };
        buf = (buf << 6) | val;
        bits += 6;
        if bits >= 8 {
            bits -= 8;
            out.push(((buf >> bits) & 0xFF) as u8);
        }
    }
    if out.is_empty() {
        None
    } else {
        Some(out)
    }
}

fn query_media_control(bin: &str) -> Option<SessionSnapshot> {
    let out = Command::new(bin).arg("get").output().ok()?;
    if !out.status.success() {
        return None;
    }
    let val: serde_json::Value = serde_json::from_slice(&out.stdout).ok()?;
    if val.is_null() {
        return None;
    }
    let title = val
        .get("title")
        .and_then(|v| v.as_str())
        .unwrap_or("")
        .trim()
        .to_string();
    if title.is_empty() {
        return None;
    }
    let artist = val
        .get("artist")
        .and_then(|v| v.as_str())
        .unwrap_or("")
        .trim()
        .to_string();
    let album = val
        .get("album")
        .and_then(|v| v.as_str())
        .unwrap_or("")
        .trim()
        .to_string();
    let bundle_id = val
        .get("bundleIdentifier")
        .and_then(|v| v.as_str())
        .unwrap_or("")
        .trim()
        .to_string();
    let is_playing = val
        .get("playing")
        .and_then(|v| v.as_bool())
        .unwrap_or(false);
    let duration_secs = val
        .get("duration")
        .and_then(|v| v.as_f64())
        .unwrap_or(0.0)
        .max(0.0);
    let position_secs = val
        .get("elapsedTime")
        .and_then(|v| v.as_f64())
        .unwrap_or(0.0)
        .max(0.0);
    let playback_rate = val
        .get("playbackRate")
        .and_then(|v| v.as_f64())
        .unwrap_or(1.0);
    let art_base64 = val
        .get("artworkData")
        .and_then(|v| v.as_str())
        .unwrap_or("")
        .to_string();
    let app_name = friendly_bundle_name(&bundle_id);
    let is_apple_music = bundle_id.eq_ignore_ascii_case("com.apple.Music");

    Some(SessionSnapshot {
        id: format!("mc:{bundle_id}"),
        app_name,
        bundle_id,
        is_apple_music,
        is_playing,
        title,
        artist,
        album,
        position_secs,
        duration_secs,
        playback_rate,
        art_url: String::new(),
        art_base64,
        tab_title: String::new(),
        via_media_control: true,
    })
}

fn run_osascript(script: &str) -> Option<String> {
    let out = Command::new("/usr/bin/osascript")
        .arg("-e")
        .arg(script)
        .output()
        .ok()?;
    if !out.status.success() {
        return None;
    }
    Some(String::from_utf8_lossy(&out.stdout).trim().to_string())
}

fn parse_delimited_player(
    line: &str,
    id: &str,
    app_name: &str,
    bundle_id: &str,
    is_apple_music: bool,
    duration_is_ms: bool,
) -> Option<SessionSnapshot> {
    let parts: Vec<&str> = line.split('\t').collect();
    if parts.len() < 6 {
        return None;
    }
    let state = parts[0].trim();
    if state != "playing" && state != "paused" {
        return None;
    }
    let title = parts[1].trim().to_string();
    if title.is_empty() {
        return None;
    }
    let artist = parts[2].trim().to_string();
    let album = parts[3].trim().to_string();
    let raw_dur = parts[4].trim().replace(',', ".").parse::<f64>().unwrap_or(0.0);
    let duration_secs = if duration_is_ms && raw_dur > 1000.0 {
        raw_dur / 1000.0
    } else {
        raw_dur
    }
    .max(0.0);
    let position_secs = parts[5]
        .trim()
        .replace(',', ".")
        .parse::<f64>()
        .unwrap_or(0.0)
        .max(0.0);
    let art_url = parts.get(6).map(|s| s.trim().to_string()).unwrap_or_default();

    Some(SessionSnapshot {
        id: id.to_string(),
        app_name: app_name.to_string(),
        bundle_id: bundle_id.to_string(),
        is_apple_music,
        is_playing: state == "playing",
        title,
        artist,
        album,
        position_secs,
        duration_secs,
        playback_rate: 1.0,
        art_url,
        art_base64: String::new(),
        tab_title: String::new(),
        via_media_control: false,
    })
}

fn query_applescript_players(web_browsing_mode: bool) -> Vec<SessionSnapshot> {
    let mut sessions = Vec::new();

    // Single batched AppleScript that checks ONLY already-running apps (never launches closed apps!)
    let script = r#"
set outLines to {}
set TAB to ASCII character 9
if application "Spotify" is running then
    try
        tell application "Spotify"
            set st to player state as string
            if st is "playing" or st is "paused" then
                set t to name of current track
                set a to artist of current track
                set al to album of current track
                set d to duration of current track
                set p to player position
                set u to artwork url of current track
                set end of outLines to ("SPOTIFY" & TAB & st & TAB & t & TAB & a & TAB & al & TAB & d & TAB & p & TAB & u)
            end if
        end tell
    end try
end if
if application "Music" is running then
    try
        tell application "Music"
            set st to player state as string
            if st is "playing" or st is "paused" then
                set t to name of current track
                set a to artist of current track
                set al to album of current track
                set d to duration of current track
                set p to player position
                set end of outLines to ("MUSIC" & TAB & st & TAB & t & TAB & a & TAB & al & TAB & d & TAB & p & TAB & "")
            end if
        end tell
    end try
end if
set AppleScript's text item delimiters to linefeed
return outLines as string
"#;

    if let Some(output) = run_osascript(script) {
        for line in output.lines() {
            if let Some(rest) = line.strip_prefix("SPOTIFY\t") {
                if let Some(s) = parse_delimited_player(
                    rest,
                    "as:spotify",
                    "Spotify",
                    "com.spotify.client",
                    false,
                    true,
                ) {
                    sessions.push(s);
                }
            } else if let Some(rest) = line.strip_prefix("MUSIC\t") {
                if let Some(s) = parse_delimited_player(
                    rest,
                    "as:music",
                    "Apple Music",
                    "com.apple.Music",
                    true,
                    false,
                ) {
                    sessions.push(s);
                }
            }
        }
    }

    // If neither Spotify nor Music is playing, also inspect running Chromium/Safari music tabs
    let any_native_playing = sessions.iter().any(|s| s.is_playing);
    if !any_native_playing {
        if let Some(tab) = query_browser_music_tab(web_browsing_mode) {
            sessions.push(tab);
        }
    }

    sessions
}

fn clean_browser_music_title(raw_title: &str, url: &str) -> (String, String) {
    let mut t = raw_title.trim().to_string();
    for suffix in [
        " - YouTube Music",
        " - YouTube",
        " | Spotify",
        " - Spotify",
        " - SoundCloud",
    ] {
        if let Some(stripped) = t.strip_suffix(suffix) {
            t = stripped.trim().to_string();
        }
    }
    if url.contains("open.spotify.com") {
        if let Some((song, artist)) = t.split_once(" • ") {
            return (song.trim().to_string(), artist.trim().to_string());
        }
    }
    if let Some((a, b)) = t.split_once(" - ") {
        return (b.trim().to_string(), a.trim().to_string());
    }
    (t, String::new())
}

fn is_web_music_url(url: &str, web_browsing_mode: bool) -> bool {
    let low = url.to_lowercase();
    if low.contains("music.youtube.com")
        || low.contains("open.spotify.com")
        || low.contains("soundcloud.com/")
        || low.contains("music.apple.com")
    {
        return true;
    }
    if !web_browsing_mode && low.contains("youtube.com/watch") {
        return true;
    }
    false
}

fn query_browser_music_tab(web_browsing_mode: bool) -> Option<SessionSnapshot> {
    let script = r#"
set TAB to ASCII character 9
repeat with bName in {"Google Chrome", "Arc", "Brave Browser", "Microsoft Edge"}
    if application bName is running then
        try
            tell application bName
                repeat with w in windows
                    repeat with t in tabs of w
                        set u to URL of t
                        if u contains "music.youtube.com" or u contains "open.spotify.com" or u contains "youtube.com/watch" or u contains "soundcloud.com/" then
                            return (bName & TAB & (title of t) & TAB & u)
                        end if
                    end repeat
                end repeat
            end tell
        end try
    end if
end repeat
return ""
"#;
    let line = run_osascript(script)?;
    let mut parts = line.split('\t');
    let browser = parts.next()?.trim();
    let raw_title = parts.next()?.trim();
    let url = parts.next()?.trim();
    if browser.is_empty() || raw_title.is_empty() || !is_web_music_url(url, web_browsing_mode) {
        return None;
    }
    let (title, artist) = clean_browser_music_title(raw_title, url);
    if title.is_empty() {
        return None;
    }
    let bundle_id = match browser {
        "Google Chrome" => "com.google.Chrome",
        "Arc" => "company.thebrowser.Browser",
        "Brave Browser" => "com.brave.Browser",
        "Microsoft Edge" => "com.microsoft.edgemac",
        _ => browser,
    };
    Some(SessionSnapshot {
        id: format!("browser:{browser}"),
        app_name: friendly_bundle_name(bundle_id),
        bundle_id: bundle_id.to_string(),
        is_apple_music: false,
        is_playing: false,
        title,
        artist,
        album: String::new(),
        position_secs: 0.0,
        duration_secs: 0.0,
        playback_rate: 1.0,
        art_url: String::new(),
        art_base64: String::new(),
        tab_title: raw_title.to_string(),
        via_media_control: false,
    })
}

type ArtEntry = Option<(Arc<Vec<u8>>, u64)>;

fn fetch_art_url(url: &str, cache: &mut HashMap<String, ArtEntry>) -> ArtEntry {
    if url.is_empty() {
        return None;
    }
    if let Some(hit) = cache.get(url) {
        return hit.clone();
    }
    let out = Command::new("/usr/bin/curl")
        .args(["-sSL", "--max-time", "5", "--max-filesize", "8388608", url])
        .output()
        .ok()
        .filter(|o| o.status.success() && !o.stdout.is_empty() && o.stdout.len() <= 8 * 1024 * 1024)
        .map(|o| {
            let h = hash_bytes(&o.stdout);
            (Arc::new(o.stdout), h)
        });
    if cache.len() >= 32 {
        cache.clear();
    }
    cache.insert(url.to_string(), out.clone());
    out
}

fn send_session_command(active: &SessionSnapshot, cmd: &MediaCommand, mc_bin: Option<&str>) {
    if active.via_media_control {
        if let Some(bin) = mc_bin {
            let args: Vec<String> = match cmd {
                MediaCommand::TogglePlay => vec!["toggle-play-pause".to_string()],
                MediaCommand::Next => vec!["next-track".to_string()],
                MediaCommand::Previous => vec!["previous-track".to_string()],
                MediaCommand::Seek(pos) => vec!["seek".to_string(), format!("{:.2}", pos.max(0.0))],
                MediaCommand::SwitchSession(_)
                | MediaCommand::ToggleLike
                | MediaCommand::ToggleShuffle
                | MediaCommand::CycleRepeat
                | MediaCommand::PauseSource { .. } => return,
            };
            let _ = Command::new(bin).args(&args).status();
            return;
        }
    }

    let app = if active.bundle_id == "com.spotify.client" {
        "Spotify"
    } else if active.bundle_id == "com.apple.Music" {
        "Music"
    } else {
        return;
    };

    let script = match cmd {
        MediaCommand::TogglePlay => format!(r#"tell application "{app}" to playpause"#),
        MediaCommand::Next => format!(r#"tell application "{app}" to next track"#),
        MediaCommand::Previous => format!(r#"tell application "{app}" to previous track"#),
        MediaCommand::Seek(pos) => {
            format!(r#"tell application "{app}" to set player position to {:.2}"#, pos.max(0.0))
        }
        MediaCommand::SwitchSession(_)
        | MediaCommand::ToggleLike
        | MediaCommand::ToggleShuffle
        | MediaCommand::CycleRepeat
        | MediaCommand::PauseSource { .. } => return,
    };
    let _ = run_osascript(&script);
}

fn run_media_loop(
    latest: Arc<Mutex<MediaInfo>>,
    rx: Receiver<MediaMsg>,
    wake_ui: Arc<dyn Fn() + Send + Sync>,
    web_browsing_mode: Arc<AtomicBool>,
) {
    let mc_bin = find_media_control_bin();
    let mut art_cache: HashMap<String, ArtEntry> = HashMap::new();
    let mut last_b64_hash: u64 = 0;
    let mut last_b64_art: Option<(Arc<Vec<u8>>, u64)> = None;
    let mut pinned_id: Option<String> = None;

    loop {
        let wbm = web_browsing_mode.load(Ordering::Relaxed);
        let mut sessions = Vec::new();

        if let Some(ref bin) = mc_bin {
            if let Some(snap) = query_media_control(bin) {
                sessions.push(snap);
            }
        }
        if sessions.is_empty() {
            sessions = query_applescript_players(wbm);
        }

        // Prefer playing session unless the user manually pinned another
        let selected_idx = if sessions.is_empty() {
            0
        } else if let Some(ref pid) = pinned_id {
            sessions
                .iter()
                .position(|s| &s.id == pid)
                .unwrap_or_else(|| {
                    pinned_id = None;
                    sessions.iter().position(|s| s.is_playing).unwrap_or(0)
                })
        } else {
            sessions.iter().position(|s| s.is_playing).unwrap_or(0)
        };

        let last_sessions = sessions;
        let last_idx = selected_idx;

        let next_info = if let Some(active) = last_sessions.get(last_idx) {
            let art = if !active.art_base64.is_empty() {
                let b64_h = hash_bytes(active.art_base64.as_bytes());
                if b64_h == last_b64_hash && last_b64_art.is_some() {
                    last_b64_art.clone()
                } else {
                    let decoded = decode_base64(&active.art_base64).map(|bytes| {
                        let h = hash_bytes(&bytes);
                        (Arc::new(bytes), h)
                    });
                    last_b64_hash = b64_h;
                    last_b64_art = decoded.clone();
                    decoded
                }
            } else {
                if art_cache.len() > 4 {
                    art_cache.clear();
                }
                fetch_art_url(&active.art_url, &mut art_cache)
            };

            let (thumbnail_bytes, thumbnail_id) = match art {
                Some((b, id)) => (Some(b), id),
                None => (None, 0),
            };
            let tab_hint = if !active.tab_title.is_empty() {
                Some(crate::notifications::BrowserTabHint {
                    hwnd: 0,
                    tab_index: None,
                    tab_title: active.tab_title.clone(),
                    video_id: None,
                    is_spotify_web: false,
                })
            } else {
                None
            };

            MediaInfo {
                has_session: true,
                is_playing: active.is_playing,
                title: active.title.clone(),
                artist: active.artist.clone(),
                album: active.album.clone(),
                app_name: active.app_name.clone(),
                raw_app_id: active.bundle_id.clone(),
                is_apple_music: active.is_apple_music,
                position_secs: active.position_secs,
                position_updated_at: Some(Instant::now()),
                has_valid_position: active.duration_secs > 0.0,
                duration_secs: active.duration_secs,
                playback_rate: active.playback_rate,
                thumbnail_bytes,
                thumbnail_id,
                browser_tab_hint: tab_hint,
                spotify_liked: None,
                shuffle_active: false,
                repeat_mode: 0,
                can_shuffle: false,
                can_repeat: false,
                can_like: false,
                session_index: last_idx,
                session_count: last_sessions.len(),
            }
        } else {
            MediaInfo::default()
        };

        let mut changed = false;
        if let Ok(mut g) = latest.lock() {
            let pos_drifted = (g.position_secs - next_info.position_secs).abs() > 1.25;
            if *g != next_info || pos_drifted {
                *g = next_info;
                changed = true;
            }
        }
        if changed {
            wake_ui();
        }

        let wait = if last_sessions.iter().any(|s| s.is_playing) {
            Duration::from_millis(1200)
        } else {
            Duration::from_millis(2800)
        };

        match rx.recv_timeout(wait) {
            Ok(MediaMsg::Cmd(MediaCommand::SwitchSession(delta))) => {
                if last_sessions.len() > 1 {
                    let len = last_sessions.len() as isize;
                    let next_i = (last_idx as isize + delta as isize).rem_euclid(len) as usize;
                    pinned_id = last_sessions.get(next_i).map(|s| s.id.clone());
                }
            }
            Ok(MediaMsg::Cmd(cmd)) => {
                if let Some(active) = last_sessions.get(last_idx) {
                    send_session_command(active, &cmd, mc_bin.as_deref());
                }
            }
            Ok(MediaMsg::Refresh) | Err(RecvTimeoutError::Timeout) => {}
            Err(RecvTimeoutError::Disconnected) => break,
        }
    }
}

pub fn start_media_service(
    wake_ui: Arc<dyn Fn() + Send + Sync>,
    initial_web_browsing_mode: bool,
) -> MediaController {
    let latest = Arc::new(Mutex::new(MediaInfo::default()));
    let (tx, rx) = mpsc::channel::<MediaMsg>();
    let web_browsing_mode = Arc::new(AtomicBool::new(initial_web_browsing_mode));

    let latest_bg = latest.clone();
    let wbm_bg = web_browsing_mode.clone();
    let _ = std::thread::Builder::new()
        .name("media-macos".to_string())
        .stack_size(512 * 1024)
        .spawn(move || run_media_loop(latest_bg, rx, wake_ui, wbm_bg));

    MediaController {
        latest,
        tx,
        web_browsing_mode,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_spotify_delimited_snapshot() {
        let line = "playing\tLoi Tam Biet Chua Noi\tGREY D, Orange\tSingle\t259000\t42.5\thttps://i.scdn.co/image/abc";
        let snap = parse_delimited_player(
            line,
            "as:spotify",
            "Spotify",
            "com.spotify.client",
            false,
            true,
        )
        .expect("should parse Spotify line");
        assert!(snap.is_playing);
        assert_eq!(snap.title, "Loi Tam Biet Chua Noi");
        assert_eq!(snap.artist, "GREY D, Orange");
        assert!((snap.duration_secs - 259.0).abs() < 0.01);
        assert!((snap.position_secs - 42.5).abs() < 0.01);
        assert_eq!(snap.art_url, "https://i.scdn.co/image/abc");
    }

    #[test]
    fn base64_decoder_roundtrips_bytes() {
        let decoded = decode_base64("SGVsbG8gUnVzdGFtaWMh").expect("valid base64");
        assert_eq!(decoded, b"Hello Rustamic!");
    }
}
