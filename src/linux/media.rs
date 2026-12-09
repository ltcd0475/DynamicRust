use std::collections::HashMap;
use std::hash::{Hash, Hasher};
use std::process::Command;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::mpsc::{self, Receiver, RecvTimeoutError, Sender};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};
use zbus::blocking::Connection;
use zbus::zvariant::{ObjectPath, OwnedValue, Value};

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
        let prev = self.web_browsing_mode.swap(enabled, Ordering::Relaxed);
        if prev != enabled {
            let _ = self.tx.send(MediaMsg::Refresh);
        }
    }
}

fn contains_ascii_ci(haystack: &str, needle: &str) -> bool {
    let nb = needle.as_bytes();
    let hb = haystack.as_bytes();
    if nb.is_empty() || nb.len() > hb.len() {
        return false;
    }
    hb.windows(nb.len()).any(|w| w.eq_ignore_ascii_case(nb))
}

fn is_browser_bus(bus: &str) -> bool {
    contains_ascii_ci(bus, "chromium")
        || contains_ascii_ci(bus, "chrome")
        || contains_ascii_ci(bus, "firefox")
        || contains_ascii_ci(bus, "brave")
        || contains_ascii_ci(bus, "edge")
        || contains_ascii_ci(bus, "opera")
        || contains_ascii_ci(bus, "vivaldi")
        || contains_ascii_ci(bus, "zen")
        || contains_ascii_ci(bus, "plasma-browser-integration")
}

fn is_dedicated_music_bus(bus: &str) -> bool {
    !bus.is_empty() && !is_browser_bus(bus)
}

fn prettify_bus_name(bus: &str) -> String {
    let stripped = bus
        .strip_prefix("org.mpris.MediaPlayer2.")
        .unwrap_or(bus)
        .split('.')
        .next()
        .unwrap_or(bus);
    if contains_ascii_ci(stripped, "spotify") {
        return "Spotify".to_string();
    }
    if contains_ascii_ci(stripped, "chromium") || contains_ascii_ci(stripped, "chrome") {
        return "Chrome".to_string();
    }
    if contains_ascii_ci(stripped, "firefox") {
        return "Firefox".to_string();
    }
    if contains_ascii_ci(stripped, "brave") {
        return "Brave".to_string();
    }
    if contains_ascii_ci(stripped, "edge") {
        return "Edge".to_string();
    }
    if contains_ascii_ci(stripped, "vlc") {
        return "VLC".to_string();
    }
    if contains_ascii_ci(stripped, "mpv") {
        return "mpv".to_string();
    }
    if contains_ascii_ci(stripped, "rhythmbox") {
        return "Rhythmbox".to_string();
    }
    if contains_ascii_ci(stripped, "amberol") {
        return "Amberol".to_string();
    }
    if contains_ascii_ci(stripped, "elisa") {
        return "Elisa".to_string();
    }
    if contains_ascii_ci(stripped, "plasma-browser-integration") {
        return "Browser".to_string();
    }
    let mut chars = stripped.chars();
    match chars.next() {
        Some(first) => format!("{}{}", first.to_uppercase(), chars.as_str()),
        None => "Media".to_string(),
    }
}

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
        break;
    }
    t
}

fn is_browsing_feed_clip(
    bus: &str,
    title: &str,
    artist: &str,
    album: &str,
    duration_secs: f64,
    has_playing_music_guard: bool,
) -> bool {
    if !is_browser_bus(bus) {
        return false;
    }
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
    if has_playing_music_guard {
        return true;
    }
    matches!(
        low.as_str(),
        "threads" | "facebook" | "instagram" | "x" | "twitter" | "reddit" | "messenger" | "discord"
    ) || low.starts_with("http://")
        || low.starts_with("https://")
}

#[derive(Debug, Clone)]
struct PlayingMusicGuard {
    bus: String,
    app_name: String,
    title: String,
    artist: String,
    album: String,
    playback_rate: f64,
    position_secs: f64,
    duration_secs: f64,
    thumbnail_id: u64,
    captured_at: Instant,
}

impl PlayingMusicGuard {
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

fn list_mpris_players(conn: &Connection) -> Vec<String> {
    let Ok(reply) = conn.call_method(
        Some("org.freedesktop.DBus"),
        "/org/freedesktop/DBus",
        Some("org.freedesktop.DBus"),
        "ListNames",
        &(),
    ) else {
        return Vec::new();
    };
    let Ok(names) = reply.body().deserialize::<Vec<String>>() else {
        return Vec::new();
    };
    let mut players: Vec<String> = names
        .into_iter()
        .filter(|n| n.starts_with("org.mpris.MediaPlayer2."))
        .collect();
    players.sort();
    players
}

fn get_mpris_prop(conn: &Connection, bus: &str, prop: &str) -> Option<OwnedValue> {
    let reply = conn
        .call_method(
            Some(bus),
            "/org/mpris/MediaPlayer2",
            Some("org.freedesktop.DBus.Properties"),
            "Get",
            &("org.mpris.MediaPlayer2.Player", prop),
        )
        .ok()?;
    reply.body().deserialize::<OwnedValue>().ok()
}

fn value_as_string(v: &Value<'_>) -> Option<String> {
    match v {
        Value::Str(s) => Some(s.as_str().to_string()),
        Value::ObjectPath(p) => Some(p.as_str().to_string()),
        Value::Value(inner) => value_as_string(inner),
        _ => None,
    }
}

fn value_as_string_list(v: &Value<'_>) -> Vec<String> {
    match v {
        Value::Array(arr) => arr.iter().filter_map(value_as_string).collect(),
        Value::Str(s) => vec![s.as_str().to_string()],
        Value::Value(inner) => value_as_string_list(inner),
        _ => Vec::new(),
    }
}

fn value_as_i64(v: &Value<'_>) -> Option<i64> {
    match v {
        Value::I64(n) => Some(*n),
        Value::U64(n) => Some(*n as i64),
        Value::I32(n) => Some(*n as i64),
        Value::U32(n) => Some(*n as i64),
        Value::F64(f) => Some(*f as i64),
        Value::Value(inner) => value_as_i64(inner),
        _ => None,
    }
}

fn value_as_f64(v: &Value<'_>) -> Option<f64> {
    match v {
        Value::F64(f) => Some(*f),
        Value::I64(n) => Some(*n as f64),
        Value::U64(n) => Some(*n as f64),
        Value::Value(inner) => value_as_f64(inner),
        _ => None,
    }
}

struct MprisSnapshot {
    is_playing: bool,
    title: String,
    artist: String,
    album: String,
    art_url: String,
    track_id: Option<String>,
    position_secs: f64,
    duration_secs: f64,
    playback_rate: f64,
}

fn read_mpris_player(conn: &Connection, bus: &str) -> MprisSnapshot {
    let mut is_playing = false;
    let mut playback_rate = 1.0f64;
    let mut position_us: Option<i64> = None;
    let mut title = String::new();
    let mut artist = String::new();
    let mut album = String::new();
    let mut art_url = String::new();
    let mut track_id = None;
    let mut length_us = 0i64;

    let all_props = conn
        .call_method(
            Some(bus),
            "/org/mpris/MediaPlayer2",
            Some("org.freedesktop.DBus.Properties"),
            "GetAll",
            &("org.mpris.MediaPlayer2.Player",),
        )
        .ok()
        .and_then(|r| r.body().deserialize::<HashMap<String, OwnedValue>>().ok());

    if let Some(mut props) = all_props {
        if let Some(v) = props.get("PlaybackStatus") {
            is_playing = value_as_string(v)
                .map(|s| s.eq_ignore_ascii_case("Playing"))
                .unwrap_or(false);
        }
        if let Some(v) = props.get("Rate") {
            playback_rate = value_as_f64(v)
                .filter(|&r| r > 0.1 && r <= 4.0)
                .unwrap_or(1.0);
        }
        if let Some(v) = props.get("Position") {
            position_us = value_as_i64(v).map(|n| n.max(0));
        }
        if let Some(meta_val) = props.remove("Metadata") {
            if let Ok(map) = HashMap::<String, OwnedValue>::try_from(meta_val) {
                if let Some(v) = map.get("xesam:title") {
                    title = value_as_string(v).unwrap_or_default();
                }
                if let Some(v) = map.get("xesam:artist") {
                    let list = value_as_string_list(v);
                    artist = list
                        .into_iter()
                        .filter(|s| !s.trim().is_empty())
                        .collect::<Vec<_>>()
                        .join(", ");
                }
                if let Some(v) = map.get("xesam:album") {
                    album = value_as_string(v).unwrap_or_default();
                }
                if let Some(v) = map.get("mpris:artUrl") {
                    art_url = value_as_string(v).unwrap_or_default();
                }
                if let Some(v) = map.get("mpris:trackid") {
                    track_id = value_as_string(v);
                }
                if let Some(v) = map.get("mpris:length") {
                    length_us = value_as_i64(v).unwrap_or(0).max(0);
                }
            }
        }
    } else {
        let status = get_mpris_prop(conn, bus, "PlaybackStatus")
            .and_then(|v| value_as_string(&Value::from(v)))
            .unwrap_or_default();
        is_playing = status.eq_ignore_ascii_case("Playing");
        playback_rate = get_mpris_prop(conn, bus, "Rate")
            .and_then(|v| value_as_f64(&Value::from(v)))
            .filter(|&r| r > 0.1 && r <= 4.0)
            .unwrap_or(1.0);
        if let Some(meta_val) = get_mpris_prop(conn, bus, "Metadata") {
            if let Ok(map) = HashMap::<String, OwnedValue>::try_from(meta_val) {
                if let Some(v) = map.get("xesam:title") {
                    title = value_as_string(v).unwrap_or_default();
                }
                if let Some(v) = map.get("xesam:artist") {
                    let list = value_as_string_list(v);
                    artist = list
                        .into_iter()
                        .filter(|s| !s.trim().is_empty())
                        .collect::<Vec<_>>()
                        .join(", ");
                }
                if let Some(v) = map.get("xesam:album") {
                    album = value_as_string(v).unwrap_or_default();
                }
                if let Some(v) = map.get("mpris:artUrl") {
                    art_url = value_as_string(v).unwrap_or_default();
                }
                if let Some(v) = map.get("mpris:trackid") {
                    track_id = value_as_string(v);
                }
                if let Some(v) = map.get("mpris:length") {
                    length_us = value_as_i64(v).unwrap_or(0).max(0);
                }
            }
        }
    }

    // Many MPRIS players omit Position from GetAll (per spec); query directly only when playing.
    let pos_us = position_us.unwrap_or_else(|| {
        if is_playing {
            get_mpris_prop(conn, bus, "Position")
                .and_then(|v| value_as_i64(&Value::from(v)))
                .unwrap_or(0)
                .max(0)
        } else {
            0
        }
    });

    MprisSnapshot {
        is_playing,
        title,
        artist,
        album,
        art_url,
        track_id,
        position_secs: (pos_us as f64 / 1_000_000.0).max(0.0),
        duration_secs: (length_us as f64 / 1_000_000.0).round().max(0.0),
        playback_rate,
    }
}

fn percent_decode_path(input: &str) -> String {
    let bytes = input.as_bytes();
    let mut out = Vec::with_capacity(bytes.len());
    let mut i = 0;
    while i < bytes.len() {
        if bytes[i] == b'%' && i + 2 < bytes.len() {
            if let Ok(hex) = std::str::from_utf8(&bytes[i + 1..i + 3]) {
                if let Ok(val) = u8::from_str_radix(hex, 16) {
                    out.push(val);
                    i += 3;
                    continue;
                }
            }
        }
        out.push(bytes[i]);
        i += 1;
    }
    String::from_utf8_lossy(&out).into_owned()
}

fn fetch_art_bytes(art_url: &str) -> Option<Arc<Vec<u8>>> {
    let url = art_url.trim();
    if url.is_empty() {
        return None;
    }
    if let Some(path) = url.strip_prefix("file://") {
        let decoded = percent_decode_path(path);
        let bytes = std::fs::read(decoded).ok()?;
        if bytes.is_empty() || bytes.len() > 8_000_000 {
            return None;
        }
        return Some(Arc::new(bytes));
    }
    if url.starts_with("https://") || url.starts_with("http://") {
        let out = Command::new("curl")
            .args([
                "-sSL",
                "--connect-timeout",
                "3",
                "--max-time",
                "4",
                "--max-filesize",
                "8000000",
                url,
            ])
            .output()
            .ok()?;
        if out.status.success() && !out.stdout.is_empty() && out.stdout.len() <= 8_000_000 {
            return Some(Arc::new(out.stdout));
        }
    }
    None
}

fn hash_bytes(bytes: &[u8]) -> u64 {
    let mut h = std::collections::hash_map::DefaultHasher::new();
    bytes.len().hash(&mut h);
    bytes.hash(&mut h);
    h.finish()
}

fn pick_best_player(
    players: &[String],
    playing_flags: &[bool],
    pinned_bus: Option<&str>,
    active_bus: Option<&str>,
    exclude_bus: Option<&str>,
) -> Option<usize> {
    let mut indices = Vec::with_capacity(players.len());
    for (i, p) in players.iter().enumerate() {
        if exclude_bus == Some(p.as_str()) {
            continue;
        }
        indices.push(i);
    }
    if indices.is_empty() {
        return None;
    }
    if let Some(pin) = pinned_bus {
        if let Some(&idx) = indices.iter().find(|&&i| players[i] == pin) {
            return Some(idx);
        }
    }
    if let Some(active) = active_bus {
        if let Some(&idx) = indices
            .iter()
            .find(|&&i| players[i] == active && playing_flags[i])
        {
            let active_is_music = is_dedicated_music_bus(active);
            let other_music_playing = !active_is_music
                && indices
                    .iter()
                    .any(|&i| playing_flags[i] && is_dedicated_music_bus(&players[i]));
            if !other_music_playing {
                return Some(idx);
            }
        }
    }
    if let Some(&idx) = indices
        .iter()
        .find(|&&i| playing_flags[i] && is_dedicated_music_bus(&players[i]))
    {
        return Some(idx);
    }
    if let Some(&idx) = indices.iter().find(|&&i| playing_flags[i]) {
        return Some(idx);
    }
    if let Some(active) = active_bus {
        if is_dedicated_music_bus(active) {
            if let Some(&idx) = indices.iter().find(|&&i| players[i] == active) {
                return Some(idx);
            }
        }
    }
    indices.first().copied()
}

fn execute_mpris_cmd(
    conn: &Connection,
    cmd: MediaCommand,
    players: &[String],
    pinned_bus: &mut Option<String>,
    active_bus: Option<&str>,
    last_track_id: Option<&str>,
) {
    match cmd {
        MediaCommand::SwitchSession(delta) => {
            if players.len() > 1 {
                let cur = pinned_bus.as_deref().or(active_bus);
                let cur_idx = cur
                    .and_then(|c| players.iter().position(|p| p == c))
                    .unwrap_or(0) as i32;
                let next_idx = (cur_idx + delta).rem_euclid(players.len() as i32) as usize;
                *pinned_bus = Some(players[next_idx].clone());
            } else {
                *pinned_bus = None;
            }
        }
        MediaCommand::TogglePlay | MediaCommand::Next | MediaCommand::Previous => {
            let target = pinned_bus
                .as_deref()
                .or(active_bus)
                .or_else(|| players.first().map(|s| s.as_str()));
            if let Some(bus) = target {
                let method = match cmd {
                    MediaCommand::TogglePlay => "PlayPause",
                    MediaCommand::Next => "Next",
                    MediaCommand::Previous => "Previous",
                    _ => return,
                };
                let _ = conn.call_method(
                    Some(bus),
                    "/org/mpris/MediaPlayer2",
                    Some("org.mpris.MediaPlayer2.Player"),
                    method,
                    &(),
                );
            }
        }
        MediaCommand::Seek(secs) => {
            let target = pinned_bus
                .as_deref()
                .or(active_bus)
                .or_else(|| players.first().map(|s| s.as_str()));
            if let (Some(bus), Some(tid)) = (target, last_track_id) {
                if let Ok(path) = ObjectPath::try_from(tid) {
                    let pos_us = (secs.max(0.0) * 1_000_000.0).round() as i64;
                    let _ = conn.call_method(
                        Some(bus),
                        "/org/mpris/MediaPlayer2",
                        Some("org.mpris.MediaPlayer2.Player"),
                        "SetPosition",
                        &(path, pos_us),
                    );
                }
            }
        }
        MediaCommand::ToggleLike
        | MediaCommand::ToggleShuffle
        | MediaCommand::CycleRepeat
        | MediaCommand::PauseSource { .. } => {}
    }
}

pub fn start_media_service(
    wake_ui: Arc<dyn Fn() + Send + Sync>,
    initial_web_browsing_mode: bool,
) -> MediaController {
    let latest = Arc::new(Mutex::new(MediaInfo::default()));
    let (tx, rx): (Sender<MediaMsg>, Receiver<MediaMsg>) = mpsc::channel();
    let web_browsing_mode = Arc::new(AtomicBool::new(initial_web_browsing_mode));

    let latest_bg = latest.clone();
    let web_bg = web_browsing_mode.clone();

    let _ = std::thread::Builder::new()
        .name("media-mpris".to_string())
        .stack_size(384 * 1024)
        .spawn(move || {
            let mut conn_opt = Connection::session().ok();
            let mut pinned_bus: Option<String> = None;
            let mut active_bus: Option<String> = None;
            let mut last_track_id: Option<String> = None;
            let mut cached_art_url = String::new();
            let mut cached_art_hash: u64 = 0;
            let mut cached_art_id: u64 = 0;
            let mut next_art_id: u64 = 0;
            let mut playing_guard: Option<PlayingMusicGuard> = None;
            let mut pending_msg: Option<MediaMsg> = None;

            loop {
                if conn_opt.is_none() {
                    conn_opt = Connection::session().ok();
                }
                let mut had_cmd = false;

                if let Some(ref conn) = conn_opt {
                    let players = list_mpris_players(conn);
                    if let Some(ref pin) = pinned_bus {
                        if !players.iter().any(|p| p == pin) {
                            pinned_bus = None;
                        }
                    }
                    if let Some(ref g) = playing_guard {
                        if !players.iter().any(|p| p == &g.bus) {
                            playing_guard = None;
                        }
                    }

                    let mut process_msg = |m: MediaMsg| match m {
                        MediaMsg::Cmd(c) => {
                            execute_mpris_cmd(
                                conn,
                                c,
                                &players,
                                &mut pinned_bus,
                                active_bus.as_deref(),
                                last_track_id.as_deref(),
                            );
                            had_cmd = true;
                        }
                        MediaMsg::Refresh => {}
                    };

                    if let Some(m) = pending_msg.take() {
                        process_msg(m);
                    }
                    while let Ok(m) = rx.try_recv() {
                        process_msg(m);
                    }
                    if had_cmd {
                        std::thread::sleep(Duration::from_millis(60));
                    }

                    let playing_flags: Vec<bool> = players
                        .iter()
                        .map(|p| {
                            get_mpris_prop(conn, p, "PlaybackStatus")
                                .and_then(|v| value_as_string(&Value::from(v)))
                                .map(|s| s.eq_ignore_ascii_case("Playing"))
                                .unwrap_or(false)
                        })
                        .collect();

                    let mut next_info = MediaInfo::default();
                    let mut skip_bus: Option<String> = None;
                    let web_browse = web_bg.load(Ordering::Relaxed);

                    for _ in 0..2 {
                        let Some(idx) = pick_best_player(
                            &players,
                            &playing_flags,
                            pinned_bus.as_deref(),
                            active_bus.as_deref(),
                            skip_bus.as_deref(),
                        ) else {
                            active_bus = None;
                            last_track_id = None;
                            playing_guard = None;
                            cached_art_url.clear();
                            cached_art_id = 0;
                            cached_art_hash = 0;
                            break;
                        };

                        let bus = players[idx].clone();
                        let snap = read_mpris_player(conn, &bus);
                        let now_inst = Instant::now();
                        active_bus = Some(bus.clone());
                        last_track_id = snap.track_id.clone();

                        let user_pinned_this = pinned_bus.as_deref() == Some(bus.as_str());
                        let has_guard = playing_guard.as_ref().is_some_and(|g| g.bus == bus);
                        let is_feed = web_browse
                            && is_browsing_feed_clip(
                                &bus,
                                &snap.title,
                                &snap.artist,
                                &snap.album,
                                snap.duration_secs,
                                has_guard,
                            );
                        let held = if is_feed {
                            playing_guard
                                .as_ref()
                                .filter(|g| g.bus == bus)
                                .and_then(|g| g.extrapolated_position(now_inst).map(|p| (g.clone(), p)))
                        } else {
                            None
                        };

                        let suppress_feed = is_feed && (held.is_some() || !user_pinned_this);
                        if suppress_feed {
                            if let Some((g, est)) = held {
                                next_info = MediaInfo {
                                    has_session: true,
                                    is_playing: true,
                                    title: g.title,
                                    artist: g.artist,
                                    album: g.album,
                                    app_name: g.app_name,
                                    raw_app_id: bus,
                                    is_apple_music: false,
                                    position_secs: (est * 100.0).round() / 100.0,
                                    position_updated_at: Some(now_inst),
                                    has_valid_position: true,
                                    duration_secs: g.duration_secs,
                                    playback_rate: g.playback_rate,
                                    thumbnail_bytes: None,
                                    thumbnail_id: g.thumbnail_id,
                                    browser_tab_hint: None,
                                    spotify_liked: None,
                                    shuffle_active: false,
                                    repeat_mode: 0,
                                    can_shuffle: false,
                                    can_repeat: false,
                                    can_like: false,
                                    session_index: idx,
                                    session_count: players.len(),
                                };
                                break;
                            } else if players.len() > 1 && skip_bus.is_none() {
                                if playing_guard.as_ref().is_some_and(|g| g.bus == bus) {
                                    playing_guard = None;
                                }
                                skip_bus = Some(bus);
                                continue;
                            } else {
                                if playing_guard.as_ref().is_some_and(|g| g.bus == bus) {
                                    playing_guard = None;
                                }
                                next_info = MediaInfo::default();
                                break;
                            }
                        }

                        let mut fresh_thumb: Option<Arc<Vec<u8>>> = None;
                        if snap.art_url != cached_art_url {
                            if snap.art_url.is_empty() {
                                cached_art_url.clear();
                                cached_art_id = 0;
                                cached_art_hash = 0;
                            } else if let Some(bytes) = fetch_art_bytes(&snap.art_url) {
                                cached_art_url = snap.art_url.clone();
                                let h = hash_bytes(&bytes);
                                if h != cached_art_hash {
                                    cached_art_hash = h;
                                    next_art_id = next_art_id.wrapping_add(1).max(1);
                                    cached_art_id = next_art_id;
                                    fresh_thumb = Some(bytes);
                                }
                            } else {
                                cached_art_id = 0;
                                cached_art_hash = 0;
                                // Avoid tight-looping failed art URLs forever by caching after failure only for non-http URLs;
                                // HTTP transient errors retry on next poll if URL persists? Cap via cached_art_url on second fail.
                                if cached_art_url.starts_with("fail:") && cached_art_url[5..] == snap.art_url {
                                    cached_art_url = snap.art_url.clone();
                                } else {
                                    cached_art_url = format!("fail:{}", snap.art_url);
                                }
                            }
                        }

                        let app_name = prettify_bus_name(&bus);
                        next_info = MediaInfo {
                            has_session: true,
                            is_playing: snap.is_playing,
                            title: snap.title,
                            artist: snap.artist,
                            album: snap.album,
                            app_name: app_name.clone(),
                            raw_app_id: bus.clone(),
                            is_apple_music: false,
                            position_secs: (snap.position_secs * 100.0).round() / 100.0,
                            position_updated_at: Some(now_inst),
                            has_valid_position: snap.duration_secs > 0.0 || snap.position_secs > 0.0,
                            duration_secs: snap.duration_secs,
                            playback_rate: snap.playback_rate,
                            thumbnail_bytes: fresh_thumb,
                            thumbnail_id: cached_art_id,
                            browser_tab_hint: None,
                            spotify_liked: None,
                            shuffle_active: false,
                            repeat_mode: 0,
                            can_shuffle: false,
                            can_repeat: false,
                            can_like: false,
                            session_index: idx,
                            session_count: players.len(),
                        };

                        let is_real_browser_music = is_browser_bus(&bus)
                            && next_info.is_playing
                            && !next_info.title.trim().is_empty()
                            && (!next_info.artist.trim().is_empty() || next_info.duration_secs >= 60.0)
                            && !is_browsing_feed_clip(
                                &bus,
                                &next_info.title,
                                &next_info.artist,
                                &next_info.album,
                                next_info.duration_secs,
                                false,
                            );
                        if is_real_browser_music {
                            playing_guard = Some(PlayingMusicGuard {
                                bus,
                                app_name,
                                title: next_info.title.clone(),
                                artist: next_info.artist.clone(),
                                album: next_info.album.clone(),
                                playback_rate: next_info.effective_rate(),
                                position_secs: next_info.position_secs,
                                duration_secs: next_info.duration_secs,
                                thumbnail_id: next_info.thumbnail_id,
                                captured_at: now_inst,
                            });
                        } else if playing_guard.as_ref().is_some_and(|g| g.bus == bus) {
                            playing_guard = None;
                        }
                        break;
                    }

                    let mut changed = false;
                    if let Ok(mut guard) = latest_bg.lock() {
                        let had_pending = guard.thumbnail_id == next_info.thumbnail_id
                            && next_info.thumbnail_bytes.is_none()
                            && guard.thumbnail_bytes.is_some();
                        let meta_changed = *guard != next_info;
                        if meta_changed || next_info.thumbnail_bytes.is_some() {
                            if had_pending {
                                next_info.thumbnail_bytes = guard.thumbnail_bytes.take();
                            }
                            *guard = next_info;
                            changed = true;
                        }
                    }
                    if changed {
                        wake_ui();
                    }
                }

                let wait_ms = latest_bg
                    .lock()
                    .map(|g| {
                        if g.is_playing {
                            800
                        } else if g.has_session {
                            2_000
                        } else {
                            3_000
                        }
                    })
                    .unwrap_or(2_500);

                match rx.recv_timeout(Duration::from_millis(wait_ms)) {
                    Ok(m) => pending_msg = Some(m),
                    Err(RecvTimeoutError::Timeout) => {}
                    Err(RecvTimeoutError::Disconnected) => break,
                }
            }
        });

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
    fn mpris_player_selector_prefers_playing_music_app_over_browser() {
        let players = vec![
            "org.mpris.MediaPlayer2.chromium.instance123".to_string(),
            "org.mpris.MediaPlayer2.spotify".to_string(),
        ];
        let playing = vec![true, true];
        assert_eq!(
            pick_best_player(&players, &playing, None, None, None),
            Some(1)
        );
        assert_eq!(
            pick_best_player(
                &players,
                &playing,
                Some("org.mpris.MediaPlayer2.chromium.instance123"),
                Some("org.mpris.MediaPlayer2.spotify"),
                None
            ),
            Some(0)
        );
        assert_eq!(
            pick_best_player(
                &players,
                &[true, false],
                None,
                None,
                Some("org.mpris.MediaPlayer2.chromium.instance123")
            ),
            Some(1)
        );
    }

    #[test]
    fn percent_decode_handles_utf8_and_spaces() {
        assert_eq!(
            percent_decode_path("/home/user/Music/B%C3%A0i%20H%C3%A1t.jpg"),
            "/home/user/Music/Bài Hát.jpg"
        );
    }

    #[test]
    fn linux_web_browsing_filter_protects_playing_music() {
        let bus = "org.mpris.MediaPlayer2.chromium.instance1";
        assert!(is_browsing_feed_clip(
            bus,
            "(1) Trang chủ • Threads",
            "",
            "",
            0.0,
            false
        ));
        assert!(is_browsing_feed_clip(
            bus,
            "Random news autoplay video",
            "",
            "",
            90.0,
            true
        ));
        assert!(!is_browsing_feed_clip(
            bus,
            "NGƯỜI NHƯ ANH | OFFICIAL MV",
            "MAI TIẾN DŨNG",
            "",
            301.0,
            true
        ));
    }
}
