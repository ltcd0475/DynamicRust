use crate::lyrics::{fold_fullwidth, norm_words, sha256_bytes, url_encode_component, WinHttpClient};
use crate::notifications::BrowserTabHint;
use serde::{Deserialize, Serialize};
use serde_json::Value;
use std::collections::hash_map::RandomState;
use std::collections::VecDeque;
use std::hash::{BuildHasher, Hasher};
use std::io::{Read, Write};
use std::net::TcpListener;
use std::path::PathBuf;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::mpsc::{self, RecvTimeoutError, Sender};
use std::sync::{Arc, Condvar, Mutex, OnceLock};
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

pub const SPOTIFY_REDIRECT_URI: &str = "http://127.0.0.1:8888/callback";
pub const YT_EXT_PORT: u16 = 27182;

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum MusicTarget {
    Auto,
    Spotify,
    YouTubeMusic,
    YouTube,
}

impl MusicTarget {
    pub fn from_code(s: &str) -> Self {
        match s.trim().to_ascii_lowercase().as_str() {
            "spotify" => Self::Spotify,
            "ytm" | "youtube_music" | "youtubemusic" => Self::YouTubeMusic,
            "youtube" | "yt" => Self::YouTube,
            _ => Self::Auto,
        }
    }

    pub fn as_code(self) -> &'static str {
        match self {
            Self::Auto => "auto",
            Self::Spotify => "spotify",
            Self::YouTubeMusic => "ytm",
            Self::YouTube => "youtube",
        }
    }

    pub fn next(self) -> Self {
        match self {
            Self::Auto => Self::Spotify,
            Self::Spotify => Self::YouTubeMusic,
            Self::YouTubeMusic => Self::YouTube,
            Self::YouTube => Self::Auto,
        }
    }

    pub fn badge_label(self, resolved: Self) -> &'static str {
        match (self, resolved) {
            (Self::Auto, Self::Spotify) => "Auto · Spotify",
            (Self::Auto, Self::YouTubeMusic) => "Auto · YTM",
            (Self::Auto, _) => "Auto · YT",
            (Self::Spotify, _) => "Spotify",
            (Self::YouTubeMusic, _) => "YT Music",
            (Self::YouTube, _) => "YouTube",
        }
    }

    pub fn resolve_effective(
        self,
        raw_app_id: &str,
        app_name: &str,
        tab_title: Option<&str>,
        spotify_s3_connected: bool,
    ) -> Self {
        if self != Self::Auto {
            return self;
        }
        let raw_low = raw_app_id.to_ascii_lowercase();
        let app_low = app_name.to_lowercase();
        let tab_low = tab_title.unwrap_or_default().to_lowercase();

        if raw_low.contains("spotify") || app_low.contains("spotify") || tab_low.contains("spotify")
        {
            return Self::Spotify;
        }
        if app_low.contains("youtube music")
            || tab_low.contains("youtube music")
            || tab_low.contains("music.youtube.com")
        {
            return Self::YouTubeMusic;
        }
        if app_low.contains("youtube") || tab_low.contains("youtube") || tab_low.contains("youtu.be")
        {
            return Self::YouTube;
        }
        if spotify_s3_connected || is_spotify_installed() {
            Self::Spotify
        } else {
            Self::YouTubeMusic
        }
    }
}

#[derive(Debug, Clone, PartialEq)]
pub struct MusicTrack {
    pub title: String,
    pub artist: String,
    pub duration_secs: f64,
    pub spotify_id: Option<String>,
    pub yt_video_id: Option<String>,
    pub source: MusicTarget,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct SpotifyAuth {
    pub client_id: String,
    pub access_token: String,
    pub refresh_token: String,
    pub expires_at: u64,
}

fn unix_secs() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_secs())
        .unwrap_or(0)
}

pub fn is_spotify_installed() -> bool {
    static INSTALLED: OnceLock<bool> = OnceLock::new();
    *INSTALLED.get_or_init(|| {
        #[cfg(target_os = "windows")]
        unsafe {
            use windows::core::w;
            use windows::Win32::System::Registry::{
                RegCloseKey, RegOpenKeyExW, HKEY, HKEY_CLASSES_ROOT, KEY_READ,
            };
            let mut hkey = HKEY::default();
            if RegOpenKeyExW(HKEY_CLASSES_ROOT, w!("spotify"), 0, KEY_READ, &mut hkey).is_ok() {
                let _ = RegCloseKey(hkey);
                true
            } else {
                false
            }
        }
        #[cfg(not(target_os = "windows"))]
        {
            false
        }
    })
}

fn spotify_auth_path() -> PathBuf {
    #[cfg(target_os = "windows")]
    {
        let base = std::env::var("APPDATA")
            .map(PathBuf::from)
            .unwrap_or_else(|_| PathBuf::from("."));
        base.join("DynamicRust").join("spotify_auth.json")
    }
    #[cfg(target_os = "macos")]
    {
        let base = std::env::var("HOME")
            .map(|h| {
                PathBuf::from(h)
                    .join("Library")
                    .join("Application Support")
            })
            .unwrap_or_else(|_| PathBuf::from("."));
        base.join("Rustamic").join("spotify_auth.json")
    }
    #[cfg(all(not(target_os = "windows"), not(target_os = "macos")))]
    {
        let base = std::env::var("XDG_CONFIG_HOME")
            .map(PathBuf::from)
            .or_else(|_| std::env::var("HOME").map(|h| PathBuf::from(h).join(".config")))
            .unwrap_or_else(|_| PathBuf::from("."));
        base.join("DynamicRust").join("spotify_auth.json")
    }
}

pub fn load_spotify_auth(expected_client_id: &str) -> Option<SpotifyAuth> {
    let cid = expected_client_id.trim();
    if cid.is_empty() {
        return None;
    }
    let raw = std::fs::read_to_string(spotify_auth_path()).ok()?;
    let auth: SpotifyAuth = serde_json::from_str(&raw).ok()?;
    if auth.client_id != cid || auth.access_token.is_empty() {
        return None;
    }
    if auth.refresh_token.is_empty() && auth.expires_at <= unix_secs() + 60 {
        return None;
    }
    Some(auth)
}

fn save_spotify_auth(auth: &SpotifyAuth) {
    let path = spotify_auth_path();
    if let Some(parent) = path.parent() {
        let _ = std::fs::create_dir_all(parent);
    }
    if let Ok(json) = serde_json::to_string_pretty(auth) {
        let _ = std::fs::write(path, json);
    }
}

pub fn unlink_spotify_auth(auth_store: &Arc<Mutex<Option<SpotifyAuth>>>) {
    if let Ok(mut g) = auth_store.lock() {
        *g = None;
    }
    let _ = std::fs::remove_file(spotify_auth_path());
}

pub fn base64url_encode(bytes: &[u8]) -> String {
    const TABLE: &[u8; 64] = b"ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz0123456789-_";
    let mut out = String::with_capacity(bytes.len().div_ceil(3) * 4);
    let mut i = 0;
    while i + 3 <= bytes.len() {
        let n = ((bytes[i] as u32) << 16) | ((bytes[i + 1] as u32) << 8) | (bytes[i + 2] as u32);
        out.push(TABLE[((n >> 18) & 0x3F) as usize] as char);
        out.push(TABLE[((n >> 12) & 0x3F) as usize] as char);
        out.push(TABLE[((n >> 6) & 0x3F) as usize] as char);
        out.push(TABLE[(n & 0x3F) as usize] as char);
        i += 3;
    }
    let rem = bytes.len() - i;
    if rem == 1 {
        let n = (bytes[i] as u32) << 16;
        out.push(TABLE[((n >> 18) & 0x3F) as usize] as char);
        out.push(TABLE[((n >> 12) & 0x3F) as usize] as char);
    } else if rem == 2 {
        let n = ((bytes[i] as u32) << 16) | ((bytes[i + 1] as u32) << 8);
        out.push(TABLE[((n >> 18) & 0x3F) as usize] as char);
        out.push(TABLE[((n >> 12) & 0x3F) as usize] as char);
        out.push(TABLE[((n >> 6) & 0x3F) as usize] as char);
    }
    out
}

pub fn generate_pkce_pair() -> (String, String) {
    let mut seed = Vec::with_capacity(80);
    let nanos = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_nanos())
        .unwrap_or(0);
    seed.extend_from_slice(&nanos.to_le_bytes());
    for i in 0u64..8 {
        let rs = RandomState::new();
        let mut h = rs.build_hasher();
        h.write_u64(i);
        seed.extend_from_slice(&h.finish().to_le_bytes());
    }
    let d1 = sha256_bytes(&seed);
    seed.extend_from_slice(&d1);
    let d2 = sha256_bytes(&seed);
    let mut raw_verifier = [0u8; 48];
    raw_verifier[..32].copy_from_slice(&d1);
    raw_verifier[32..].copy_from_slice(&d2[..16]);
    let verifier = base64url_encode(&raw_verifier);
    let challenge = base64url_encode(&sha256_bytes(verifier.as_bytes()));
    (verifier, challenge)
}

fn open_url_os(url: &str) {
    #[cfg(target_os = "windows")]
    crate::system::open_file_path(url);
    #[cfg(target_os = "macos")]
    {
        let _ = std::process::Command::new("open").arg(url).spawn();
    }
    #[cfg(all(not(target_os = "windows"), not(target_os = "macos")))]
    {
        let _ = std::process::Command::new("xdg-open").arg(url).spawn();
    }
}

fn extract_query_param(query: &str, key: &str) -> Option<String> {
    for pair in query.split('&') {
        if let Some((k, v)) = pair.split_once('=') {
            if k == key {
                return Some(url_decode_simple(v));
            }
        }
    }
    None
}

fn url_decode_simple(s: &str) -> String {
    let bytes = s.as_bytes();
    let mut out = Vec::with_capacity(bytes.len());
    let mut i = 0;
    while i < bytes.len() {
        if bytes[i] == b'%' && i + 2 < bytes.len() {
            if let Ok(hex) = std::str::from_utf8(&bytes[i + 1..i + 3]) {
                if let Ok(b) = u8::from_str_radix(hex, 16) {
                    out.push(b);
                    i += 3;
                    continue;
                }
            }
        }
        if bytes[i] == b'+' {
            out.push(b' ');
        } else {
            out.push(bytes[i]);
        }
        i += 1;
    }
    String::from_utf8_lossy(&out).to_string()
}

pub fn start_spotify_pkce_login(
    client_id: String,
    auth_store: Arc<Mutex<Option<SpotifyAuth>>>,
    hwnd_raw: isize,
    auth_msg_id: u32,
) {
    let cid = client_id.trim().to_string();
    if cid.is_empty() {
        return;
    }
    let _ = std::thread::Builder::new()
        .name("spotify-oauth".to_string())
        .stack_size(256 * 1024)
        .spawn(move || {
            let Ok(listener) = TcpListener::bind("127.0.0.1:8888") else {
                return;
            };
            let _ = listener.set_nonblocking(true);

            let (verifier, challenge) = generate_pkce_pair();
            let state = base64url_encode(&sha256_bytes(verifier.as_bytes())[..12]);
            let auth_url = format!(
                "https://accounts.spotify.com/authorize?client_id={}&response_type=code&redirect_uri={}&code_challenge_method=S256&code_challenge={}&state={}&scope={}",
                url_encode_component(&cid),
                url_encode_component(SPOTIFY_REDIRECT_URI),
                url_encode_component(&challenge),
                url_encode_component(&state),
                url_encode_component("user-modify-playback-state user-read-playback-state"),
            );
            open_url_os(&auth_url);

            let deadline = Instant::now() + Duration::from_secs(90);
            let mut auth_code: Option<String> = None;

            while Instant::now() < deadline {
                match listener.accept() {
                    Ok((mut stream, _)) => {
                        let _ = stream.set_nonblocking(false);
                        let _ = stream.set_read_timeout(Some(Duration::from_secs(2)));
                        let mut buf = [0u8; 4096];
                        if let Ok(n) = stream.read(&mut buf) {
                            let req = String::from_utf8_lossy(&buf[..n]);
                            let first_line = req.lines().next().unwrap_or_default();
                            if let Some(path_q) = first_line.split_whitespace().nth(1) {
                                if let Some(q) = path_q.split_once('?').map(|(_, q)| q) {
                                    let req_state = extract_query_param(q, "state");
                                    if req_state.as_deref() == Some(state.as_str()) {
                                        if let Some(code) = extract_query_param(q, "code") {
                                            auth_code = Some(code);
                                            let body = "<html><body style='font-family:sans-serif;background:#111;color:#fff;text-align:center;padding-top:60px'><h2>Rustamic Connected to Spotify</h2><p>You can close this tab now.</p></body></html>";
                                            let resp = format!(
                                                "HTTP/1.1 200 OK\r\nContent-Type: text/html; charset=utf-8\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{}",
                                                body.len(),
                                                body
                                            );
                                            let _ = stream.write_all(resp.as_bytes());
                                            break;
                                        }
                                    }
                                }
                            }
                        }
                        let resp = "HTTP/1.1 400 Bad Request\r\nConnection: close\r\n\r\nSpotify login canceled.";
                        let _ = stream.write_all(resp.as_bytes());
                    }
                    Err(ref e) if e.kind() == std::io::ErrorKind::WouldBlock => {
                        std::thread::sleep(Duration::from_millis(50));
                    }
                    Err(_) => break,
                }
            }

            let Some(code) = auth_code else {
                return;
            };

            let form = format!(
                "grant_type=authorization_code&code={}&redirect_uri={}&client_id={}&code_verifier={}",
                url_encode_component(&code),
                url_encode_component(SPOTIFY_REDIRECT_URI),
                url_encode_component(&cid),
                url_encode_component(&verifier),
            );
            let mut http = WinHttpClient::new();
            let headers = "Content-Type: application/x-www-form-urlencoded\r\nAccept: application/json\r\n";
            if let Ok((200, body)) =
                http.post("accounts.spotify.com", "/api/token", headers, form.as_bytes())
            {
                if let Ok(val) = serde_json::from_str::<Value>(&body) {
                    let access_token = val
                        .get("access_token")
                        .and_then(Value::as_str)
                        .unwrap_or_default()
                        .to_string();
                    let refresh_token = val
                        .get("refresh_token")
                        .and_then(Value::as_str)
                        .unwrap_or_default()
                        .to_string();
                    let expires_in = val
                        .get("expires_in")
                        .and_then(Value::as_u64)
                        .unwrap_or(3600);
                    if !access_token.is_empty() {
                        let auth = SpotifyAuth {
                            client_id: cid,
                            access_token,
                            refresh_token,
                            expires_at: unix_secs().saturating_add(expires_in),
                        };
                        save_spotify_auth(&auth);
                        if let Ok(mut g) = auth_store.lock() {
                            *g = Some(auth);
                        }
                        post_ui_msg(hwnd_raw, auth_msg_id);
                    }
                }
            }
        });
}

fn ensure_access_token(
    http: &mut WinHttpClient,
    client_id: &str,
    auth_store: &Arc<Mutex<Option<SpotifyAuth>>>,
) -> Option<String> {
    let cid = client_id.trim();
    if cid.is_empty() {
        return None;
    }
    let current = auth_store.lock().ok().and_then(|g| g.clone());
    let auth = current.or_else(|| {
        let loaded = load_spotify_auth(cid)?;
        if let Ok(mut g) = auth_store.lock() {
            *g = Some(loaded.clone());
        }
        Some(loaded)
    })?;
    if auth.client_id != cid {
        return None;
    }
    if auth.expires_at > unix_secs() + 60 {
        return Some(auth.access_token);
    }
    if auth.refresh_token.is_empty() {
        return None;
    }
    let form = format!(
        "grant_type=refresh_token&refresh_token={}&client_id={}",
        url_encode_component(&auth.refresh_token),
        url_encode_component(cid),
    );
    let headers = "Content-Type: application/x-www-form-urlencoded\r\nAccept: application/json\r\n";
    let Ok((200, body)) = http.post("accounts.spotify.com", "/api/token", headers, form.as_bytes())
    else {
        return None;
    };
    let val = serde_json::from_str::<Value>(&body).ok()?;
    let access_token = val.get("access_token").and_then(Value::as_str)?.to_string();
    if access_token.is_empty() {
        return None;
    }
    let next_refresh = val
        .get("refresh_token")
        .and_then(Value::as_str)
        .filter(|s| !s.is_empty())
        .map(str::to_string)
        .unwrap_or(auth.refresh_token);
    let expires_in = val
        .get("expires_in")
        .and_then(Value::as_u64)
        .unwrap_or(3600);
    let updated = SpotifyAuth {
        client_id: auth.client_id,
        access_token: access_token.clone(),
        refresh_token: next_refresh,
        expires_at: unix_secs().saturating_add(expires_in),
    };
    save_spotify_auth(&updated);
    if let Ok(mut g) = auth_store.lock() {
        *g = Some(updated);
    }
    Some(access_token)
}

fn spotify_search_tracks(
    http: &mut WinHttpClient,
    token: &str,
    query: &str,
    limit: usize,
) -> Vec<MusicTrack> {
    let path = format!(
        "/v1/search?type=track&limit={}&q={}",
        limit.clamp(1, 10),
        url_encode_component(query.trim())
    );
    let headers = format!("Authorization: Bearer {token}\r\nAccept: application/json\r\n");
    let Ok((200, body)) = http.get("api.spotify.com", &path, &headers) else {
        return Vec::new();
    };
    let Ok(val) = serde_json::from_str::<Value>(&body) else {
        return Vec::new();
    };
    let Some(items) = val.pointer("/tracks/items").and_then(Value::as_array) else {
        return Vec::new();
    };
    let mut out = Vec::with_capacity(items.len());
    for item in items {
        let Some(id) = item.get("id").and_then(Value::as_str) else {
            continue;
        };
        let Some(title) = item.get("name").and_then(Value::as_str) else {
            continue;
        };
        let artist = item
            .get("artists")
            .and_then(Value::as_array)
            .map(|arr| {
                arr.iter()
                    .filter_map(|a| a.get("name").and_then(Value::as_str))
                    .collect::<Vec<_>>()
                    .join(", ")
            })
            .unwrap_or_default();
        let duration_secs = item
            .get("duration_ms")
            .and_then(Value::as_f64)
            .map(|ms| ms / 1000.0)
            .unwrap_or(0.0);
        out.push(MusicTrack {
            title: title.to_string(),
            artist,
            duration_secs,
            spotify_id: Some(id.to_string()),
            yt_video_id: None,
            source: MusicTarget::Spotify,
        });
    }
    out
}

fn parse_mmss_duration(s: &str) -> Option<f64> {
    let mut parts = s.trim().split(':');
    let p1: u64 = parts.next()?.parse().ok()?;
    let p2: u64 = parts.next()?.parse().ok()?;
    if let Some(p3_s) = parts.next() {
        if parts.next().is_some() {
            return None;
        }
        let p3: u64 = p3_s.parse().ok()?;
        if p2 >= 60 || p3 >= 60 {
            return None;
        }
        return Some((p1 * 3600 + p2 * 60 + p3) as f64);
    }
    if p2 >= 60 {
        return None;
    }
    Some((p1 * 60 + p2) as f64)
}

fn collect_ytm_tracks(val: &Value, depth: u8, out: &mut Vec<MusicTrack>) {
    if depth > 14 || out.len() >= 8 {
        return;
    }
    match val {
        Value::Object(map) => {
            if let Some(item) = map.get("musicResponsiveListItemRenderer") {
                if let Some(cols) = item.get("flexColumns").and_then(Value::as_array) {
                    let first_run = cols
                        .first()
                        .and_then(|c| c.pointer("/musicResponsiveListItemFlexColumnRenderer/text/runs/0"));
                    let vid = first_run
                        .and_then(|r| r.pointer("/navigationEndpoint/watchEndpoint/videoId"))
                        .and_then(Value::as_str);
                    let title = first_run
                        .and_then(|r| r.get("text"))
                        .and_then(Value::as_str)
                        .unwrap_or_default()
                        .trim();
                    if let Some(v) = vid {
                        if v.len() == 11 && !title.is_empty() {
                            let runs = cols
                                .get(1)
                                .and_then(|c| {
                                    c.pointer("/musicResponsiveListItemFlexColumnRenderer/text/runs")
                                })
                                .and_then(Value::as_array);
                            let mut duration_secs = 0.0;
                            let mut artist = String::new();
                            if let Some(runs) = runs {
                                if let Some(d) = runs
                                    .iter()
                                    .rev()
                                    .filter_map(|r| r.get("text").and_then(Value::as_str))
                                    .find_map(parse_mmss_duration)
                                {
                                    duration_secs = d;
                                }
                                let mut artist_parts: Vec<String> = Vec::new();
                                for r in runs {
                                    let txt = r.get("text").and_then(Value::as_str).unwrap_or("");
                                    let trimmed = txt.trim();
                                    if trimmed == "•" || trimmed == "·" {
                                        if artist_parts.is_empty() {
                                            continue;
                                        }
                                        break;
                                    }
                                    if trimmed.eq_ignore_ascii_case("song")
                                        || trimmed.eq_ignore_ascii_case("bài hát")
                                        || trimmed.eq_ignore_ascii_case("video")
                                        || trimmed.eq_ignore_ascii_case("episode")
                                        || trimmed.eq_ignore_ascii_case("tập")
                                        || trimmed.eq_ignore_ascii_case("podcast")
                                    {
                                        continue;
                                    }
                                    if parse_mmss_duration(trimmed).is_some() {
                                        break;
                                    }
                                    artist_parts.push(txt.to_string());
                                }
                                artist = artist_parts.concat().trim().to_string();
                            }
                            if !out.iter().any(|t| t.yt_video_id.as_deref() == Some(v)) {
                                out.push(MusicTrack {
                                    title: title.to_string(),
                                    artist,
                                    duration_secs,
                                    spotify_id: None,
                                    yt_video_id: Some(v.to_string()),
                                    source: MusicTarget::YouTubeMusic,
                                });
                            }
                        }
                    }
                }
            }
            for child in map.values() {
                collect_ytm_tracks(child, depth + 1, out);
            }
        }
        Value::Array(arr) => {
            for child in arr {
                collect_ytm_tracks(child, depth + 1, out);
            }
        }
        _ => {}
    }
}

fn ytm_search_tracks(http: &mut WinHttpClient, query: &str, songs_only: bool) -> Vec<MusicTrack> {
    let q = query.trim();
    if q.is_empty() {
        return Vec::new();
    }
    let mut payload = serde_json::json!({
        "context": {
            "client": {
                "clientName": "WEB_REMIX",
                "clientVersion": "1.20241120.01.00",
                "hl": "vi",
                "gl": "VN"
            }
        },
        "query": q
    });
    if songs_only {
        if let Some(obj) = payload.as_object_mut() {
            obj.insert(
                "params".to_string(),
                Value::String("EgWKAQIIAWoKEAkQBRAKEAMQBA%3D%3D".to_string()),
            );
        }
    }
    let Ok(body_bytes) = serde_json::to_vec(&payload) else {
        return Vec::new();
    };
    let headers = "Content-Type: application/json; charset=utf-8\r\nAccept: application/json\r\n";
    let Ok((200, body)) = http.post("music.youtube.com", "/youtubei/v1/search", headers, &body_bytes)
    else {
        return Vec::new();
    };
    let Ok(val) = serde_json::from_str::<Value>(&body) else {
        return Vec::new();
    };
    let mut tracks = Vec::new();
    collect_ytm_tracks(&val, 0, &mut tracks);
    tracks
}

fn itunes_search_tracks(http: &mut WinHttpClient, query: &str) -> Vec<MusicTrack> {
    let path = format!(
        "/search?term={}&entity=song&country=VN&limit=6",
        url_encode_component(query.trim())
    );
    let Ok((200, body)) = http.get("itunes.apple.com", &path, "Accept: application/json\r\n") else {
        return Vec::new();
    };
    let Ok(val) = serde_json::from_str::<Value>(&body) else {
        return Vec::new();
    };
    let Some(items) = val.get("results").and_then(Value::as_array) else {
        return Vec::new();
    };
    let mut out = Vec::with_capacity(items.len());
    for item in items {
        let Some(title) = item.get("trackName").and_then(Value::as_str) else {
            continue;
        };
        let artist = item
            .get("artistName")
            .and_then(Value::as_str)
            .unwrap_or_default();
        let duration_secs = item
            .get("trackTimeMillis")
            .and_then(Value::as_f64)
            .map(|ms| ms / 1000.0)
            .unwrap_or(0.0);
        out.push(MusicTrack {
            title: title.trim().to_string(),
            artist: artist.trim().to_string(),
            duration_secs,
            spotify_id: None,
            yt_video_id: None,
            source: MusicTarget::Spotify,
        });
    }
    out
}

fn merge_hybrid_search_results(
    query: &str,
    mut sp_tracks: Vec<MusicTrack>,
    mut yt_tracks: Vec<MusicTrack>,
) -> Vec<MusicTrack> {
    for t in &mut sp_tracks {
        t.source = MusicTarget::Spotify;
    }
    for t in &mut yt_tracks {
        if t.source != MusicTarget::YouTube {
            t.source = MusicTarget::YouTubeMusic;
        }
    }

    const VER_TAGS: [&str; 11] = [
        "live",
        "cover",
        "remix",
        "lofi",
        "acoustic",
        "slowed",
        "sped",
        "mashup",
        "karaoke",
        "ost",
        "instrumental",
    ];
    let q_norm = norm_words(query);
    let active_vers: Vec<&str> = q_norm
        .split_whitespace()
        .filter(|w| VER_TAGS.contains(w))
        .collect();

    let matches_ver = |t: &MusicTrack| -> bool {
        if active_vers.is_empty() {
            return false;
        }
        let hay = norm_words(&format!("{} {}", t.title, t.artist));
        active_vers
            .iter()
            .all(|v| hay.split_whitespace().any(|hw| hw == *v))
    };

    let mut ver_first: Vec<MusicTrack> = Vec::new();
    let mut sp_rest: VecDeque<MusicTrack> = VecDeque::new();
    let mut yt_rest: VecDeque<MusicTrack> = VecDeque::new();

    for t in yt_tracks {
        if matches_ver(&t) {
            ver_first.push(t);
        } else {
            yt_rest.push_back(t);
        }
    }
    for t in sp_tracks {
        if matches_ver(&t) {
            ver_first.push(t);
        } else {
            sp_rest.push_back(t);
        }
    }

    let mut out: Vec<MusicTrack> = Vec::with_capacity(8);
    fn push_unique(out: &mut Vec<MusicTrack>, t: MusicTrack) {
        if out.len() >= 8 {
            return;
        }
        let nt = norm_words(&t.title);
        let na = norm_words(&t.artist);
        let dup = out.iter().any(|x| {
            x.source == t.source && norm_words(&x.title) == nt && norm_words(&x.artist) == na
        });
        if !dup {
            out.push(t);
        }
    }

    for t in ver_first {
        push_unique(&mut out, t);
    }

    let mut prefer_sp = true;
    while out.len() < 8 && (!sp_rest.is_empty() || !yt_rest.is_empty()) {
        if prefer_sp {
            if let Some(t) = sp_rest.pop_front() {
                push_unique(&mut out, t);
            } else if let Some(t) = yt_rest.pop_front() {
                push_unique(&mut out, t);
            }
        } else if let Some(t) = yt_rest.pop_front() {
            push_unique(&mut out, t);
        } else if let Some(t) = sp_rest.pop_front() {
            push_unique(&mut out, t);
        }
        prefer_sp = !prefer_sp;
    }
    out
}

fn is_valid_spotify_id(s: &str) -> bool {
    s.len() == 22 && s.bytes().all(|b| b.is_ascii_alphanumeric())
}

fn resolve_spotify_track_id_ddg(
    http: &mut WinHttpClient,
    title: &str,
    artist: &str,
) -> Option<String> {
    let q = format!("site:open.spotify.com/track \"{}\" \"{}\"", title.trim(), artist.trim());
    let path = format!("/html/?q={}", url_encode_component(&q));
    let Ok((200, body)) = http.get(
        "html.duckduckgo.com",
        &path,
        "Accept: text/html\r\n",
    ) else {
        return None;
    };

    let mut candidates: Vec<String> = Vec::with_capacity(4);
    let needle = "open.spotify.com/track/";
    let mut rest = body.as_str();
    while let Some(pos) = rest.find(needle) {
        let after = &rest[pos + needle.len()..];
        if after.len() >= 22 {
            let id_cand = &after[..22];
            if is_valid_spotify_id(id_cand) && !candidates.iter().any(|c| c == id_cand) {
                candidates.push(id_cand.to_string());
                if candidates.len() >= 3 {
                    break;
                }
            }
        }
        rest = after;
    }

    let target_words: Vec<String> = norm_words(title).split_whitespace().map(str::to_string).collect();
    for id in candidates {
        let oembed_path = format!(
            "/oembed?url={}",
            url_encode_component(&format!("https://open.spotify.com/track/{id}"))
        );
        if let Ok((200, json_body)) =
            http.get("open.spotify.com", &oembed_path, "Accept: application/json\r\n")
        {
            if let Ok(v) = serde_json::from_str::<Value>(&json_body) {
                if let Some(oe_title) = v.get("title").and_then(Value::as_str) {
                    let oe_norm = norm_words(&fold_fullwidth(oe_title));
                    let matched = target_words.is_empty()
                        || target_words.iter().any(|w| oe_norm.contains(w.as_str()));
                    if matched {
                        return Some(id);
                    }
                }
            }
        }
    }
    None
}

fn spotify_s3_try_play(
    http: &mut WinHttpClient,
    token: &str,
    track_id: &str,
    restore_hwnd: isize,
) -> Result<(), u32> {
    let uri_body = serde_json::json!({
        "uris": [format!("spotify:track:{track_id}")]
    });
    let Ok(bytes) = serde_json::to_vec(&uri_body) else {
        return Err(0);
    };
    let headers = format!(
        "Authorization: Bearer {token}\r\nContent-Type: application/json\r\nAccept: application/json\r\n"
    );
    let Ok((status, _)) = http.put("api.spotify.com", "/v1/me/player/play", &headers, &bytes)
    else {
        return Err(0);
    };
    if (200..=204).contains(&status) {
        return Ok(());
    }
    if status != 404 {
        return Err(status);
    }

    // 404 No active device: wake Spotify Desktop (if installed) and target its active Connect device
    if is_spotify_installed() {
        open_url_os("spotify:");
    }
    let get_headers = format!("Authorization: Bearer {token}\r\nAccept: application/json\r\n");
    for _ in 0..8 {
        std::thread::sleep(Duration::from_millis(450));
        if let Ok((200, dev_body)) =
            http.get("api.spotify.com", "/v1/me/player/devices", &get_headers)
        {
            if let Ok(v) = serde_json::from_str::<Value>(&dev_body) {
                if let Some(devs) = v.get("devices").and_then(Value::as_array) {
                    if let Some(dev_id) = devs
                        .iter()
                        .filter_map(|d| d.get("id").and_then(Value::as_str))
                        .next()
                    {
                        let path = format!(
                            "/v1/me/player/play?device_id={}",
                            url_encode_component(dev_id)
                        );
                        if let Ok((st2, _)) = http.put("api.spotify.com", &path, &headers, &bytes)
                        {
                            if (200..=204).contains(&st2) {
                                restore_window_focus(restore_hwnd);
                                return Ok(());
                            }
                            return Err(st2);
                        }
                    }
                }
            }
        }
    }
    Err(404)
}

#[cfg(target_os = "windows")]
fn restore_window_focus(restore_hwnd: isize) {
    if restore_hwnd != 0 {
        unsafe {
            use windows::Win32::Foundation::HWND;
            use windows::Win32::UI::WindowsAndMessaging::IsWindow;
            let rh = HWND(restore_hwnd as *mut _);
            if IsWindow(rh).as_bool() {
                crate::notifications::bring_window_to_front(rh);
            }
        }
    }
}

#[cfg(not(target_os = "windows"))]
fn restore_window_focus(_restore_hwnd: isize) {}

#[cfg(target_os = "windows")]
fn find_spotify_hwnd() -> Option<windows::Win32::Foundation::HWND> {
    use windows::Win32::Foundation::{BOOL, HWND, LPARAM};
    use windows::Win32::UI::WindowsAndMessaging::{
        EnumWindows, GetClassNameW, GetWindowTextLengthW, IsWindowVisible,
    };

    struct Ctx {
        found: Option<HWND>,
        cls: [u16; 48],
    }
    unsafe extern "system" fn cb(hwnd: HWND, lparam: LPARAM) -> BOOL {
        let ctx = &mut *(lparam.0 as *mut Ctx);
        if ctx.found.is_some() || !IsWindowVisible(hwnd).as_bool() {
            return BOOL(1);
        }
        if GetWindowTextLengthW(hwnd) <= 0 {
            return BOOL(1);
        }
        let clen = GetClassNameW(hwnd, &mut ctx.cls);
        if clen <= 0 {
            return BOOL(1);
        }
        let cls = String::from_utf16_lossy(&ctx.cls[..clen as usize]);
        if !cls.starts_with("Chrome_WidgetWin_") {
            return BOOL(1);
        }
        if crate::notifications::window_exe_name(hwnd).as_deref() == Some("spotify.exe") {
            ctx.found = Some(hwnd);
            return BOOL(0);
        }
        BOOL(1)
    }

    let mut ctx = Ctx {
        found: None,
        cls: [0u16; 48],
    };
    unsafe {
        let _ = EnumWindows(Some(cb), LPARAM(&mut ctx as *mut _ as isize));
    }
    ctx.found
}

#[cfg(target_os = "windows")]
fn play_spotify_s1(
    title: &str,
    artist: &str,
    spotify_id: Option<&str>,
    restore_hwnd: isize,
) {
    use windows::core::VARIANT;
    use windows::Win32::Foundation::{HWND, RECT};
    use windows::Win32::System::Com::{
        CoCreateInstance, CoInitializeEx, CoUninitialize, CLSCTX_INPROC_SERVER, COINIT_MULTITHREADED,
    };
    use windows::Win32::UI::Accessibility::{
        CUIAutomation, IUIAutomation, IUIAutomationInvokePattern, TreeScope_Descendants,
        UIA_ButtonControlTypeId, UIA_ControlTypePropertyId, UIA_InvokePatternId,
    };
    use windows::Win32::UI::WindowsAndMessaging::{
        GetWindowRect, GetWindowTextW, IsIconic, ShowWindow, SW_MINIMIZE,
    };

    let existing_hwnd = find_spotify_hwnd();
    let was_minimized = existing_hwnd
        .map(|h| unsafe { IsIconic(h).as_bool() })
        .unwrap_or(false);

    let has_exact_id = spotify_id.is_some();
    let uri = if let Some(id) = spotify_id {
        format!("spotify:track:{id}")
    } else {
        let q = format!("{title} {artist}").trim().to_string();
        format!("spotify:search:{}", url_encode_component(&q))
    };

    if is_spotify_installed() {
        open_url_os(&uri);
    } else {
        let web_url = if let Some(id) = spotify_id {
            format!("https://open.spotify.com/track/{id}")
        } else {
            let q = format!("{title} {artist}").trim().to_string();
            format!("https://open.spotify.com/search/{}", url_encode_component(&q))
        };
        open_url_os(&web_url);
        std::thread::sleep(Duration::from_millis(220));
        restore_window_focus(restore_hwnd);
        return;
    }

    unsafe {
        let com_ok = CoInitializeEx(None, COINIT_MULTITHREADED).is_ok();
        let uia: Option<IUIAutomation> =
            CoCreateInstance(&CUIAutomation, None, CLSCTX_INPROC_SERVER).ok();
        let btn_cond = uia.as_ref().and_then(|u| {
            let v = VARIANT::from(UIA_ButtonControlTypeId.0);
            u.CreatePropertyCondition(UIA_ControlTypePropertyId, &v).ok()
        });
        let title_norm = norm_words(title);
        let title_words: Vec<&str> = title_norm.split_whitespace().collect();
        let mut spotify_hwnd: Option<HWND> = existing_hwnd;
        let started = Instant::now();

        for step in 0..18 {
            std::thread::sleep(Duration::from_millis(200));
            let Some(hwnd) = find_spotify_hwnd() else {
                continue;
            };
            spotify_hwnd = Some(hwnd);

            let mut wbuf = [0u16; 256];
            let wn = GetWindowTextW(hwnd, &mut wbuf);
            if wn > 0 {
                let wtitle = norm_words(&String::from_utf16_lossy(&wbuf[..wn as usize]));
                if !title_words.is_empty() && title_words.iter().all(|w| wtitle.contains(w)) {
                    // Window title already switched to the playing track!
                    break;
                }
            }

            if let (Some(ref uia), Some(ref cond)) = (&uia, &btn_cond) {
                let mut wr = RECT::default();
                let _ = GetWindowRect(hwnd, &mut wr);
                let Ok(root) = uia.ElementFromHandle(hwnd) else {
                    continue;
                };
                let Ok(btns) = root.FindAll(TreeScope_Descendants, cond) else {
                    continue;
                };
                let len = btns.Length().unwrap_or(0);
                let mut clicked = false;
                let mut fallback_play_btn = None;
                for i in 0..len {
                    let Ok(el) = btns.GetElement(i) else {
                        continue;
                    };
                    let Ok(br) = el.CurrentBoundingRectangle() else {
                        continue;
                    };
                    if br.right <= br.left
                        || br.bottom <= br.top
                        || br.top <= wr.top + 56
                        || br.bottom >= wr.bottom - 105
                    {
                        continue;
                    }
                    let Ok(bname) = el.CurrentName() else {
                        continue;
                    };
                    let name_low = bname.to_string().to_lowercase();
                    let is_play = name_low.starts_with("play")
                        || name_low.starts_with("phát")
                        || name_low.starts_with("播放");
                    if !is_play {
                        continue;
                    }
                    let name_norm = norm_words(&name_low);
                    if !title_words.is_empty() && title_words.iter().all(|w| name_norm.contains(w))
                    {
                        if let Ok(inv) =
                            el.GetCurrentPatternAs::<IUIAutomationInvokePattern>(UIA_InvokePatternId)
                        {
                            if inv.Invoke().is_ok() {
                                clicked = true;
                                break;
                            }
                        }
                    } else if has_exact_id && fallback_play_btn.is_none() {
                        fallback_play_btn = Some(el);
                    }
                }
                if clicked {
                    break;
                }
                if step >= 2 && started.elapsed() >= Duration::from_millis(550) {
                    if let Some(el) = fallback_play_btn {
                        if let Ok(inv) =
                            el.GetCurrentPatternAs::<IUIAutomationInvokePattern>(UIA_InvokePatternId)
                        {
                            if inv.Invoke().is_ok() {
                                break;
                            }
                        }
                    }
                }
            }
        }

        std::thread::sleep(Duration::from_millis(140));
        if was_minimized {
            if let Some(sh) = spotify_hwnd {
                let _ = ShowWindow(sh, SW_MINIMIZE);
            }
        }
        restore_window_focus(restore_hwnd);
        if com_ok {
            CoUninitialize();
        }
    }
}

#[cfg(not(target_os = "windows"))]
fn play_spotify_s1(
    title: &str,
    artist: &str,
    spotify_id: Option<&str>,
    _restore_hwnd: isize,
) {
    let url = if let Some(id) = spotify_id {
        format!("spotify:track:{id}")
    } else {
        let q = format!("{title} {artist}").trim().to_string();
        format!("spotify:search:{}", url_encode_component(&q))
    };
    open_url_os(&url);
}

fn launch_youtube_track(
    prefer_ytm: bool,
    track_yt: MusicTrack,
    tab_hint: Option<BrowserTabHint>,
    restore_hwnd: isize,
    ext_bridge: Option<Arc<YtExtensionBridge>>,
    playlist_mode: bool,
) {
    let mut vid = track_yt.yt_video_id;
    if vid.is_none() {
        let mut http = WinHttpClient::new();
        let q = format!("{} {}", track_yt.title, track_yt.artist);
        vid = ytm_search_tracks(&mut http, &q, false)
            .into_iter()
            .next()
            .and_then(|t| t.yt_video_id);
    }
    let url = match (vid, prefer_ytm) {
        (Some(id), true) => format!("https://music.youtube.com/watch?v={id}"),
        (Some(id), false) => format!("https://www.youtube.com/watch?v={id}"),
        (None, true) => format!(
            "https://music.youtube.com/search?q={}",
            url_encode_component(format!("{} {}", track_yt.title, track_yt.artist).trim())
        ),
        (None, false) => format!(
            "https://www.youtube.com/results?search_query={}",
            url_encode_component(format!("{} {}", track_yt.title, track_yt.artist).trim())
        ),
    };
    if ext_bridge
        .as_ref()
        .is_some_and(|b| b.try_play(&url, prefer_ytm, playlist_mode))
    {
        return;
    }
    #[cfg(target_os = "windows")]
    crate::notifications::navigate_or_open_youtube_tab(&url, prefer_ytm, tab_hint, restore_hwnd);
    #[cfg(not(target_os = "windows"))]
    {
        let _ = (tab_hint, restore_hwnd);
        open_url_os(&url);
    }
}

#[allow(clippy::too_many_arguments)]
pub fn play_music_track(
    track: MusicTrack,
    target: MusicTarget,
    client_id: String,
    auth_store: Arc<Mutex<Option<SpotifyAuth>>>,
    tab_hint: Option<BrowserTabHint>,
    restore_hwnd: isize,
    ext_bridge: Option<Arc<YtExtensionBridge>>,
    playlist_mode: bool,
) {
    if target == MusicTarget::Spotify {
        let _ = std::thread::Builder::new()
            .name("spotify-play".to_string())
            .stack_size(256 * 1024)
            .spawn(move || {
                let mut http = WinHttpClient::new();
                let mut sp_id = track.spotify_id.clone();

                if let Some(token) = ensure_access_token(&mut http, &client_id, &auth_store) {
                    if sp_id.is_none() {
                        let q = format!("{} {}", track.title, track.artist);
                        sp_id = spotify_search_tracks(&mut http, &token, &q, 1)
                            .into_iter()
                            .next()
                            .and_then(|t| t.spotify_id);
                    }
                    if let Some(ref id) = sp_id {
                        if spotify_s3_try_play(&mut http, &token, id, restore_hwnd).is_ok() {
                            return;
                        }
                    }
                }

                if sp_id.is_none() {
                    sp_id = resolve_spotify_track_id_ddg(&mut http, &track.title, &track.artist);
                }
                if sp_id.is_none() && (playlist_mode || track.yt_video_id.is_some()) {
                    launch_youtube_track(
                        true,
                        track,
                        tab_hint,
                        restore_hwnd,
                        ext_bridge,
                        playlist_mode,
                    );
                    return;
                }
                play_spotify_s1(&track.title, &track.artist, sp_id.as_deref(), restore_hwnd);
            });
        return;
    }

    let prefer_ytm = target == MusicTarget::YouTubeMusic;
    let _ = std::thread::Builder::new()
        .name("yt-play".to_string())
        .stack_size(256 * 1024)
        .spawn(move || {
            launch_youtube_track(
                prefer_ytm,
                track,
                tab_hint,
                restore_hwnd,
                ext_bridge,
                playlist_mode,
            );
        });
}

pub fn queue_music_track(
    track: MusicTrack,
    client_id: String,
    auth_store: Arc<Mutex<Option<SpotifyAuth>>>,
) {
    let _ = std::thread::Builder::new()
        .name("spotify-queue".to_string())
        .stack_size(256 * 1024)
        .spawn(move || {
            let mut http = WinHttpClient::new();
            let Some(token) = ensure_access_token(&mut http, &client_id, &auth_store) else {
                return;
            };
            let mut sp_id = track.spotify_id;
            if sp_id.is_none() {
                let q = format!("{} {}", track.title, track.artist);
                sp_id = spotify_search_tracks(&mut http, &token, &q, 1)
                    .into_iter()
                    .next()
                    .and_then(|t| t.spotify_id);
            }
            let Some(id) = sp_id else {
                return;
            };
            let path = format!(
                "/v1/me/player/queue?uri={}",
                url_encode_component(&format!("spotify:track:{id}"))
            );
            let headers = format!("Authorization: Bearer {token}\r\nAccept: application/json\r\n");
            let _ = http.post("api.spotify.com", &path, &headers, &[]);
        });
}

#[cfg(target_os = "windows")]
pub fn get_clipboard_text() -> Option<String> {
    use windows::Win32::System::DataExchange::{CloseClipboard, GetClipboardData, OpenClipboard};
    use windows::Win32::System::Memory::{GlobalLock, GlobalUnlock};
    use windows::Win32::System::Ole::CF_UNICODETEXT;

    unsafe {
        if OpenClipboard(None).is_err() {
            return None;
        }
        let out = (|| -> Option<String> {
            let h = GetClipboardData(CF_UNICODETEXT.0 as u32).ok()?;
            if h.is_invalid() {
                return None;
            }
            let hmem = windows::Win32::Foundation::HGLOBAL(h.0);
            let ptr = GlobalLock(hmem) as *const u16;
            if ptr.is_null() {
                return None;
            }
            let mut len = 0usize;
            while len < 8192 && *ptr.add(len) != 0 {
                len += 1;
            }
            let text = String::from_utf16_lossy(std::slice::from_raw_parts(ptr, len));
            let _ = GlobalUnlock(hmem);
            Some(text)
        })();
        let _ = CloseClipboard();
        out
    }
}

#[cfg(not(target_os = "windows"))]
pub fn get_clipboard_text() -> Option<String> {
    None
}

#[cfg(target_os = "windows")]
pub fn set_clipboard_text(text: &str) -> bool {
    use windows::Win32::Foundation::{GlobalFree, HANDLE};
    use windows::Win32::System::DataExchange::{
        CloseClipboard, EmptyClipboard, OpenClipboard, SetClipboardData,
    };
    use windows::Win32::System::Memory::{
        GlobalAlloc, GlobalLock, GlobalUnlock, GMEM_MOVEABLE,
    };
    use windows::Win32::System::Ole::CF_UNICODETEXT;

    let wide: Vec<u16> = text.encode_utf16().chain(std::iter::once(0)).collect();
    let byte_len = wide.len() * 2;
    unsafe {
        let Ok(hmem) = GlobalAlloc(GMEM_MOVEABLE, byte_len) else {
            return false;
        };
        let ptr = GlobalLock(hmem) as *mut u16;
        if ptr.is_null() {
            let _ = GlobalFree(hmem);
            return false;
        }
        std::ptr::copy_nonoverlapping(wide.as_ptr(), ptr, wide.len());
        let _ = GlobalUnlock(hmem);

        if OpenClipboard(None).is_err() {
            let _ = GlobalFree(hmem);
            return false;
        }
        let _ = EmptyClipboard();
        let ok = SetClipboardData(CF_UNICODETEXT.0 as u32, HANDLE(hmem.0)).is_ok();
        let _ = CloseClipboard();
        if !ok {
            let _ = GlobalFree(hmem);
        }
        ok
    }
}

#[cfg(not(target_os = "windows"))]
pub fn set_clipboard_text(_text: &str) -> bool {
    false
}

fn post_ui_msg(hwnd_raw: isize, msg_id: u32) {
    #[cfg(target_os = "windows")]
    if hwnd_raw != 0 {
        unsafe {
            use windows::Win32::Foundation::{HWND, LPARAM, WPARAM};
            use windows::Win32::UI::WindowsAndMessaging::PostMessageW;
            let _ = PostMessageW(HWND(hwnd_raw as *mut _), msg_id, WPARAM(0), LPARAM(0));
        }
    }
    #[cfg(not(target_os = "windows"))]
    let _ = (hwnd_raw, msg_id);
}

#[derive(Clone)]
enum ExtBridgeAction {
    Play {
        url: String,
        prefer_ytm: bool,
        playlist_mode: bool,
    },
    Pause,
}

#[derive(Clone)]
struct ExtBridgeCmd {
    seq: u64,
    action: ExtBridgeAction,
}

struct ExtBridgeInner {
    last_seen: Option<Instant>,
    active_waiters: u32,
    next_seq: u64,
    pending: Option<ExtBridgeCmd>,
}

pub struct YtExtensionBridge {
    inner: Mutex<ExtBridgeInner>,
    cvar: Condvar,
    #[cfg_attr(not(test), allow(dead_code))]
    port: u16,
}

impl YtExtensionBridge {
    #[cfg_attr(not(test), allow(dead_code))]
    pub fn port(&self) -> u16 {
        self.port
    }

    pub fn is_connected(&self) -> bool {
        self.inner.lock().ok().is_some_and(|g| {
            g.active_waiters > 0 || g.last_seen.is_some_and(|t| t.elapsed() < Duration::from_secs(35))
        })
    }

    pub fn send_pause(&self) {
        let Ok(mut g) = self.inner.lock() else {
            return;
        };
        let connected = g.active_waiters > 0
            || g.last_seen
                .is_some_and(|t| t.elapsed() < Duration::from_secs(35));
        if !connected {
            return;
        }
        g.next_seq += 1;
        let seq = g.next_seq;
        g.pending = Some(ExtBridgeCmd {
            seq,
            action: ExtBridgeAction::Pause,
        });
        self.cvar.notify_all();
    }

    pub fn try_play(&self, url: &str, prefer_ytm: bool, playlist_mode: bool) -> bool {
        let Ok(mut g) = self.inner.lock() else {
            return false;
        };
        let connected = g.active_waiters > 0
            || g.last_seen
                .is_some_and(|t| t.elapsed() < Duration::from_secs(35));
        if !connected {
            return false;
        }
        g.next_seq += 1;
        let seq = g.next_seq;
        g.pending = Some(ExtBridgeCmd {
            seq,
            action: ExtBridgeAction::Play {
                url: url.to_string(),
                prefer_ytm,
                playlist_mode,
            },
        });
        self.cvar.notify_all();

        let (mut st, _) = match self.cvar.wait_timeout_while(
            g,
            Duration::from_millis(650),
            |inner| inner.pending.as_ref().is_some_and(|p| p.seq == seq),
        ) {
            Ok(res) => res,
            Err(poisoned) => poisoned.into_inner(),
        };

        if st.pending.as_ref().is_some_and(|p| p.seq == seq) {
            st.pending = None;
            if st.active_waiters == 0 {
                st.last_seen = None;
            }
            false
        } else {
            true
        }
    }
}

fn parse_query_u64(target: &str, key: &str) -> u64 {
    let Some((_, q)) = target.split_once('?') else {
        return 0;
    };
    for pair in q.split('&') {
        if let Some((k, v)) = pair.split_once('=') {
            if k == key {
                return v.parse::<u64>().unwrap_or(0);
            }
        }
    }
    0
}

fn write_ext_http_response(
    stream: &mut std::net::TcpStream,
    status_line: &str,
    cors_origin: Option<&str>,
    is_options: bool,
    body: &str,
) -> bool {
    let mut headers = format!(
        "HTTP/1.1 {status_line}\r\nCache-Control: no-store\r\nContent-Length: {}\r\nConnection: close\r\n",
        body.len()
    );
    if !body.is_empty() {
        headers.push_str("Content-Type: application/json; charset=utf-8\r\n");
    }
    if let Some(orig) = cors_origin {
        headers.push_str(&format!(
            "Access-Control-Allow-Origin: {orig}\r\nAccess-Control-Allow-Private-Network: true\r\n"
        ));
    }
    if is_options {
        headers.push_str(
            "Access-Control-Allow-Methods: GET, POST, OPTIONS\r\nAccess-Control-Allow-Headers: Content-Type\r\n",
        );
    }
    headers.push_str("\r\n");
    stream.write_all(headers.as_bytes()).is_ok()
        && (body.is_empty() || stream.write_all(body.as_bytes()).is_ok())
        && stream.flush().is_ok()
}

fn handle_ext_bridge_conn(
    mut stream: std::net::TcpStream,
    bridge: &YtExtensionBridge,
    hwnd_raw: isize,
    status_msg_id: u32,
    ended_msg_id: u32,
) {
    let _ = stream.set_read_timeout(Some(Duration::from_secs(2)));
    let _ = stream.set_write_timeout(Some(Duration::from_secs(2)));

    let mut req_bytes: Vec<u8> = Vec::with_capacity(1024);
    let mut chunk = [0u8; 1024];
    loop {
        let Ok(n) = stream.read(&mut chunk) else {
            return;
        };
        if n == 0 {
            break;
        }
        req_bytes.extend_from_slice(&chunk[..n]);
        if req_bytes.windows(4).any(|w| w == b"\r\n\r\n") || req_bytes.len() >= 4096 {
            break;
        }
    }
    let req_str = String::from_utf8_lossy(&req_bytes);
    let mut lines = req_str.lines();
    let Some(first_line) = lines.next() else {
        return;
    };
    let mut parts = first_line.split_whitespace();
    let method = parts.next().unwrap_or("");
    let target = parts.next().unwrap_or("/");

    let mut origin_header: Option<String> = None;
    for line in lines {
        if line.is_empty() {
            break;
        }
        if let Some((k, v)) = line.split_once(':') {
            if k.trim().eq_ignore_ascii_case("origin") {
                origin_header = Some(v.trim().to_string());
            }
        }
    }

    let mut cors_origin: Option<&str> = None;
    if let Some(ref orig) = origin_header {
        let low = orig.to_ascii_lowercase();
        let allowed_ext = low.starts_with("chrome-extension://")
            || low.starts_with("moz-extension://")
            || low.starts_with("extension://");
        if low.starts_with("http://") || low.starts_with("https://") || low == "null" || !allowed_ext
        {
            let _ = write_ext_http_response(&mut stream, "403 Forbidden", None, false, "");
            return;
        }
        cors_origin = Some(orig.as_str());
    }

    if method.eq_ignore_ascii_case("OPTIONS") {
        let _ = write_ext_http_response(&mut stream, "204 No Content", cors_origin, true, "");
        return;
    }

    let path = target.split('?').next().unwrap_or(target);
    match path {
        "/status" | "/ping" => {
            if let Ok(mut g) = bridge.inner.lock() {
                let was_conn = g.active_waiters > 0
                    || g.last_seen
                        .is_some_and(|t| t.elapsed() < Duration::from_secs(35));
                g.last_seen = Some(Instant::now());
                if !was_conn {
                    post_ui_msg(hwnd_raw, status_msg_id);
                }
            }
            let _ = write_ext_http_response(
                &mut stream,
                "200 OK",
                cors_origin,
                false,
                r#"{"ok":true,"app":"rustamic"}"#,
            );
        }
        "/ended" => {
            if let Ok(mut g) = bridge.inner.lock() {
                g.last_seen = Some(Instant::now());
            }
            post_ui_msg(hwnd_raw, ended_msg_id);
            let _ = write_ext_http_response(&mut stream, "200 OK", cors_origin, false, r#"{"ok":true}"#);
        }
        "/poll" => {
            let after_seq = parse_query_u64(target, "after");
            struct WaiterGuard<'a> {
                bridge: &'a YtExtensionBridge,
                active: bool,
            }
            impl Drop for WaiterGuard<'_> {
                fn drop(&mut self) {
                    if self.active {
                        if let Ok(mut g) = self.bridge.inner.lock() {
                            g.active_waiters = g.active_waiters.saturating_sub(1);
                        }
                    }
                }
            }

            let Ok(mut g) = bridge.inner.lock() else {
                return;
            };
            let was_conn = g.active_waiters > 0
                || g.last_seen
                    .is_some_and(|t| t.elapsed() < Duration::from_secs(35));
            g.last_seen = Some(Instant::now());
            g.active_waiters += 1;
            if !was_conn {
                post_ui_msg(hwnd_raw, status_msg_id);
            }
            let mut waiter_guard = WaiterGuard {
                bridge,
                active: true,
            };

            let (mut st, _) = match bridge.cvar.wait_timeout_while(
                g,
                Duration::from_secs(20),
                |inner| {
                    inner
                        .pending
                        .as_ref()
                        .is_none_or(|c| after_seq > 0 && c.seq <= after_seq)
                },
            ) {
                Ok(res) => res,
                Err(poisoned) => poisoned.into_inner(),
            };

            st.active_waiters = st.active_waiters.saturating_sub(1);
            waiter_guard.active = false;
            st.last_seen = Some(Instant::now());

            let maybe_cmd = st
                .pending
                .as_ref()
                .filter(|c| after_seq == 0 || c.seq > after_seq)
                .cloned();
            let cur_seq = st.next_seq;
            drop(st);

            if let Some(cmd) = maybe_cmd {
                let body = match cmd.action {
                    ExtBridgeAction::Play {
                        ref url,
                        prefer_ytm,
                        playlist_mode,
                    } => serde_json::json!({
                        "cmd": "play",
                        "seq": cmd.seq,
                        "url": url,
                        "preferYtm": prefer_ytm,
                        "playlistMode": playlist_mode,
                    })
                    .to_string(),
                    ExtBridgeAction::Pause => serde_json::json!({
                        "cmd": "pause",
                        "seq": cmd.seq,
                    })
                    .to_string(),
                };
                if write_ext_http_response(&mut stream, "200 OK", cors_origin, false, &body) {
                    if let Ok(mut g2) = bridge.inner.lock() {
                        if g2.pending.as_ref().is_some_and(|p| p.seq == cmd.seq) {
                            g2.pending = None;
                        }
                        bridge.cvar.notify_all();
                    }
                }
            } else {
                let body = format!(r#"{{"cmd":null,"seq":{cur_seq}}}"#);
                let _ = write_ext_http_response(&mut stream, "200 OK", cors_origin, false, &body);
            }
        }
        _ => {
            let _ = write_ext_http_response(&mut stream, "404 Not Found", cors_origin, false, "");
        }
    }
}

pub fn start_yt_extension_bridge_on_port(
    port: u16,
    hwnd_raw: isize,
    status_msg_id: u32,
    ended_msg_id: u32,
) -> Arc<YtExtensionBridge> {
    let listener = TcpListener::bind(("127.0.0.1", port)).ok();
    let local_port = listener
        .as_ref()
        .and_then(|l| l.local_addr().ok())
        .map(|a| a.port())
        .unwrap_or(port);
    let bridge = Arc::new(YtExtensionBridge {
        inner: Mutex::new(ExtBridgeInner {
            last_seen: None,
            active_waiters: 0,
            next_seq: 0,
            pending: None,
        }),
        cvar: Condvar::new(),
        port: local_port,
    });

    if let Some(listener) = listener {
        let br = bridge.clone();
        let active_conns = Arc::new(AtomicUsize::new(0));
        let _ = std::thread::Builder::new()
            .name("yt-ext-bridge".to_string())
            .stack_size(256 * 1024)
            .spawn(move || {
                struct ConnGuard(Arc<AtomicUsize>);
                impl Drop for ConnGuard {
                    fn drop(&mut self) {
                        self.0.fetch_sub(1, Ordering::Relaxed);
                    }
                }
                for stream in listener.incoming().flatten() {
                    if active_conns.load(Ordering::Relaxed) >= 6 {
                        drop(stream);
                        continue;
                    }
                    active_conns.fetch_add(1, Ordering::Relaxed);
                    let cnt = active_conns.clone();
                    let br_conn = br.clone();
                    if std::thread::Builder::new()
                        .name("yt-ext-conn".to_string())
                        .stack_size(128 * 1024)
                        .spawn(move || {
                            let _guard = ConnGuard(cnt);
                            handle_ext_bridge_conn(
                                stream,
                                &br_conn,
                                hwnd_raw,
                                status_msg_id,
                                ended_msg_id,
                            );
                        })
                        .is_err()
                    {
                        active_conns.fetch_sub(1, Ordering::Relaxed);
                    }
                }
            });
    }
    bridge
}

pub fn locate_extension_dir() -> Option<PathBuf> {
    let mut candidates: Vec<PathBuf> = Vec::with_capacity(6);
    if let Ok(cwd) = std::env::current_dir() {
        candidates.push(cwd.join("browser-extension"));
    }
    if let Ok(exe) = std::env::current_exe() {
        let mut cur = exe.parent();
        for _ in 0..4 {
            let Some(dir) = cur else { break };
            candidates.push(dir.join("browser-extension"));
            cur = dir.parent();
        }
    }
    candidates
        .into_iter()
        .find(|dir| dir.join("manifest.json").is_file())
}

pub fn open_extension_folder() {
    let Some(dir) = locate_extension_dir() else {
        return;
    };
    let clean = std::fs::canonicalize(&dir).unwrap_or(dir);
    let raw = clean.to_string_lossy();
    let path_str = raw.strip_prefix(r"\\?\").unwrap_or(&raw).to_string();
    let _ = set_clipboard_text(&path_str);
    #[cfg(target_os = "windows")]
    crate::system::open_file_path(&path_str);
    #[cfg(not(target_os = "windows"))]
    open_url_os(&path_str);
}

enum SearchMsg {
    Query {
        query: String,
        target: MusicTarget,
        client_id: String,
    },
}

pub struct MusicSearchController {
    pub latest: Arc<Mutex<(String, Vec<MusicTrack>)>>,
    pub auth_store: Arc<Mutex<Option<SpotifyAuth>>>,
    pub ext_bridge: Arc<YtExtensionBridge>,
    tx: Sender<SearchMsg>,
    last_sent: (String, MusicTarget),
}

impl MusicSearchController {
    pub fn is_s3_connected(&self, client_id: &str) -> bool {
        let cid = client_id.trim();
        if cid.is_empty() {
            return false;
        }
        self.auth_store
            .lock()
            .ok()
            .and_then(|g| g.clone())
            .is_some_and(|a| {
                a.client_id == cid && (!a.refresh_token.is_empty() || a.expires_at > unix_secs() + 30)
            })
    }

    pub fn request(&mut self, query: &str, target: MusicTarget, client_id: &str) {
        let trimmed = query.trim().to_string();
        if trimmed.chars().count() < 2 {
            self.last_sent.0.clear();
            if let Ok(mut g) = self.latest.lock() {
                *g = (String::new(), Vec::new());
            }
            return;
        }
        if self.last_sent.0 == trimmed && self.last_sent.1 == target {
            return;
        }
        self.last_sent = (trimmed.clone(), target);
        let _ = self.tx.send(SearchMsg::Query {
            query: trimmed,
            target,
            client_id: client_id.trim().to_string(),
        });
    }
}

pub fn start_music_search_service(
    hwnd_raw: isize,
    search_msg_id: u32,
    ext_msg_id: u32,
    ended_msg_id: u32,
    initial_client_id: &str,
) -> MusicSearchController {
    let latest: Arc<Mutex<(String, Vec<MusicTrack>)>> = Arc::new(Mutex::new((String::new(), Vec::new())));
    let auth_store = Arc::new(Mutex::new(load_spotify_auth(initial_client_id)));
    let ext_bridge =
        start_yt_extension_bridge_on_port(YT_EXT_PORT, hwnd_raw, ext_msg_id, ended_msg_id);
    let (tx, rx) = mpsc::channel::<SearchMsg>();

    let latest_ref = latest.clone();
    let auth_ref = auth_store.clone();

    let _ = std::thread::Builder::new()
        .name("music-search".to_string())
        .stack_size(256 * 1024)
        .spawn(move || {
            let mut http_opt: Option<WinHttpClient> = None;
            let mut cache: VecDeque<((String, MusicTarget, bool), Vec<MusicTrack>)> =
                VecDeque::new();

            while let Ok(mut cur) = rx.recv() {

                // 200ms keystroke debounce coalescing rapid typing into a single HTTP request
                let debounce_end = Instant::now() + Duration::from_millis(200);
                loop {
                    let rem = debounce_end.saturating_duration_since(Instant::now());
                    if rem.is_zero() {
                        break;
                    }
                    match rx.recv_timeout(rem) {
                        Ok(newer) => cur = newer,
                        Err(RecvTimeoutError::Timeout) => break,
                        Err(RecvTimeoutError::Disconnected) => return,
                    }
                }

                let SearchMsg::Query {
                    query,
                    target,
                    client_id,
                } = cur;
                let s3_token = if !client_id.trim().is_empty()
                    && matches!(target, MusicTarget::Auto | MusicTarget::Spotify)
                {
                    let http = http_opt.get_or_insert_with(WinHttpClient::new);
                    ensure_access_token(http, &client_id, &auth_ref)
                } else {
                    None
                };
                let use_s3 = s3_token.is_some();
                let cache_key = (query.to_lowercase(), target, use_s3);

                let tracks = if let Some((_, cached)) = cache.iter().find(|(k, _)| *k == cache_key) {
                    cached.clone()
                } else {
                    let http = http_opt.get_or_insert_with(WinHttpClient::new);
                    let list = match target {
                        MusicTarget::Auto => {
                            let q_yt = query.clone();
                            let yt_handle = std::thread::Builder::new()
                                .name("yt-search-worker".to_string())
                                .stack_size(192 * 1024)
                                .spawn(move || {
                                    let mut http_yt = WinHttpClient::new();
                                    ytm_search_tracks(&mut http_yt, &q_yt, false)
                                })
                                .ok();

                            let sp_list = if let Some(ref tok) = s3_token {
                                spotify_search_tracks(http, tok, &query, 5)
                            } else if is_spotify_installed() {
                                itunes_search_tracks(http, &query)
                            } else {
                                Vec::new()
                            };

                            let yt_list = yt_handle
                                .and_then(|h| h.join().ok())
                                .unwrap_or_else(|| ytm_search_tracks(http, &query, false));
                            merge_hybrid_search_results(&query, sp_list, yt_list)
                        }
                        MusicTarget::Spotify => {
                            let mut list = if let Some(ref tok) = s3_token {
                                spotify_search_tracks(http, tok, &query, 6)
                            } else {
                                Vec::new()
                            };
                            if list.is_empty() {
                                list = itunes_search_tracks(http, &query);
                                if list.len() < 4 {
                                    for mut t in ytm_search_tracks(http, &query, true) {
                                        if list.len() >= 6 {
                                            break;
                                        }
                                        t.source = MusicTarget::Spotify;
                                        let dup = list.iter().any(|x| {
                                            norm_words(&x.title) == norm_words(&t.title)
                                                && norm_words(&x.artist) == norm_words(&t.artist)
                                        });
                                        if !dup {
                                            list.push(t);
                                        }
                                    }
                                }
                            }
                            for t in &mut list {
                                t.source = MusicTarget::Spotify;
                            }
                            list
                        }
                        MusicTarget::YouTubeMusic | MusicTarget::YouTube => {
                            let mut list = ytm_search_tracks(http, &query, false);
                            for t in &mut list {
                                t.source = target;
                            }
                            list
                        }
                    };
                    if cache.len() >= 24 {
                        cache.pop_front();
                    }
                    cache.push_back((cache_key, list.clone()));
                    list
                };

                if let Ok(mut g) = latest_ref.lock() {
                    *g = (query, tracks);
                }
                post_ui_msg(hwnd_raw, search_msg_id);
            }
        });

    MusicSearchController {
        latest,
        auth_store,
        ext_bridge,
        tx,
        last_sent: (String::new(), MusicTarget::Auto),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn music_target_auto_resolves_from_active_session() {
        assert_eq!(
            MusicTarget::Auto.resolve_effective("Spotify.exe", "Spotify", None, false),
            MusicTarget::Spotify
        );
        assert_eq!(
            MusicTarget::Auto.resolve_effective(
                "chrome.exe",
                "Chrome",
                Some("Giọt Nước Mặt Hồ - YouTube Music"),
                false,
            ),
            MusicTarget::YouTubeMusic
        );
        assert_eq!(
            MusicTarget::Auto.resolve_effective(
                "chrome.exe",
                "Chrome",
                Some("Đáng Ra Anh Không Nên - YouTube"),
                false,
            ),
            MusicTarget::YouTube
        );
        assert_eq!(
            MusicTarget::YouTubeMusic.resolve_effective("Spotify.exe", "Spotify", None, true),
            MusicTarget::YouTubeMusic
        );
    }

    #[test]
    fn pkce_rfc7636_sha256_challenge_vector_matches_spec() {
        // RFC 7636 Appendix B test vector
        let verifier = "dBjftJeZ4CVP-mB92K27uhbUJU1p1r_wW1gFWFOEjXk";
        let challenge = base64url_encode(&sha256_bytes(verifier.as_bytes()));
        assert_eq!(challenge, "E9Melhoa2OwvFrEMTJguCHaoeK1t8URWbuGJSstw-cM");
    }

    #[test]
    fn yt_extension_bridge_delivers_play_command_and_blocks_web_origins() {
        let bridge = start_yt_extension_bridge_on_port(0, 0, 0, 0);
        let port = bridge.port();
        assert_ne!(port, 0);

        // Regular web origin MUST be rejected with 403 Forbidden
        let mut bad = std::net::TcpStream::connect(("127.0.0.1", port)).unwrap();
        let _ = bad.write_all(
            b"GET /status HTTP/1.1\r\nHost: 127.0.0.1\r\nOrigin: https://evil.example.com\r\nConnection: close\r\n\r\n",
        );
        let _ = bad.flush();
        let mut bad_resp = String::new();
        let _ = bad.read_to_string(&mut bad_resp);
        assert!(bad_resp.starts_with("HTTP/1.1 403 Forbidden"));
        assert!(!bridge.is_connected());

        // Extension origin long-poll connects cleanly and receives play command
        let client_handle = std::thread::spawn(move || {
            let mut ext = std::net::TcpStream::connect(("127.0.0.1", port)).unwrap();
            let _ = ext.write_all(
                b"GET /poll?after=0 HTTP/1.1\r\nHost: 127.0.0.1\r\nOrigin: chrome-extension://abcdefghijklmnop\r\nConnection: close\r\n\r\n",
            );
            let _ = ext.flush();
            let mut resp = String::new();
            let _ = ext.read_to_string(&mut resp);
            resp
        });

        let wait_deadline = Instant::now() + Duration::from_secs(2);
        while !bridge.is_connected() && Instant::now() < wait_deadline {
            std::thread::sleep(Duration::from_millis(10));
        }
        assert!(bridge.is_connected());

        assert!(bridge.try_play("https://music.youtube.com/watch?v=9w8DRBfefao", true, true));
        let ext_resp = client_handle.join().unwrap();
        assert!(ext_resp.starts_with("HTTP/1.1 200 OK"));
        assert!(ext_resp.contains("Access-Control-Allow-Origin: chrome-extension://abcdefghijklmnop"));
        assert!(ext_resp.contains(r#""cmd":"play""#));
        assert!(ext_resp.contains("https://music.youtube.com/watch?v=9w8DRBfefao"));
        assert!(ext_resp.contains(r#""preferYtm":true"#));
        assert!(ext_resp.contains(r#""playlistMode":true"#));
    }

    #[test]
    fn hybrid_search_merges_spotify_and_ytm_and_prioritizes_live_cover_tags() {
        let sp = vec![MusicTrack {
            title: "Giọt Nước Mặt Hồ".to_string(),
            artist: "Quân A.P".to_string(),
            duration_secs: 261.0,
            spotify_id: Some("sp11111111111111111111".to_string()),
            yt_video_id: None,
            source: MusicTarget::Spotify,
        }];
        let yt = vec![
            MusicTrack {
                title: "Giọt Nước Mặt Hồ (Remix)".to_string(),
                artist: "DJ X".to_string(),
                duration_secs: 210.0,
                spotify_id: None,
                yt_video_id: Some("yt111111111".to_string()),
                source: MusicTarget::YouTubeMusic,
            },
            MusicTrack {
                title: "Giọt Nước Mặt Hồ (Live)".to_string(),
                artist: "Quân A.P".to_string(),
                duration_secs: 280.0,
                spotify_id: None,
                yt_video_id: Some("yt222222222".to_string()),
                source: MusicTarget::YouTubeMusic,
            },
        ];

        let normal = merge_hybrid_search_results("Giọt Nước Mặt Hồ", sp.clone(), yt.clone());
        assert_eq!(normal.len(), 3);
        assert_eq!(normal[0].source, MusicTarget::Spotify);
        assert_eq!(normal[1].source, MusicTarget::YouTubeMusic);

        let live_query = merge_hybrid_search_results("Giọt Nước Mặt Hồ live", sp, yt);
        assert_eq!(live_query.len(), 3);
        assert_eq!(live_query[0].title, "Giọt Nước Mặt Hồ (Live)");
        assert_eq!(live_query[0].source, MusicTarget::YouTubeMusic);
        assert_eq!(live_query[1].source, MusicTarget::Spotify);
    }

    #[test]
    fn yt_extension_bridge_delivers_pause_and_ended_route() {
        let bridge = start_yt_extension_bridge_on_port(0, 0, 0, 0);
        let port = bridge.port();

        let client_handle = std::thread::spawn(move || {
            let mut ext = std::net::TcpStream::connect(("127.0.0.1", port)).unwrap();
            let _ = ext.write_all(
                b"GET /poll?after=0 HTTP/1.1\r\nHost: 127.0.0.1\r\nOrigin: chrome-extension://abcdefghijklmnop\r\nConnection: close\r\n\r\n",
            );
            let _ = ext.flush();
            let mut resp = String::new();
            let _ = ext.read_to_string(&mut resp);
            resp
        });

        let wait_deadline = Instant::now() + Duration::from_secs(2);
        while !bridge.is_connected() && Instant::now() < wait_deadline {
            std::thread::sleep(Duration::from_millis(10));
        }
        assert!(bridge.is_connected());

        bridge.send_pause();
        let pause_resp = client_handle.join().unwrap();
        assert!(pause_resp.starts_with("HTTP/1.1 200 OK"));
        assert!(pause_resp.contains(r#""cmd":"pause""#));

        let mut ended_req = std::net::TcpStream::connect(("127.0.0.1", port)).unwrap();
        let _ = ended_req.write_all(
            b"POST /ended HTTP/1.1\r\nHost: 127.0.0.1\r\nOrigin: chrome-extension://abcdefghijklmnop\r\nContent-Length: 0\r\nConnection: close\r\n\r\n",
        );
        let _ = ended_req.flush();
        let mut ended_resp = String::new();
        let _ = ended_req.read_to_string(&mut ended_resp);
        assert!(ended_resp.starts_with("HTTP/1.1 200 OK"));
        assert!(ended_resp.contains(r#""ok":true"#));
    }
}
