#![cfg_attr(not(target_os = "windows"), allow(dead_code))]

use crate::lyrics::{fold_fullwidth, norm_words, url_encode_component, WinHttpClient};
use crate::notifications::BrowserTabHint;
use serde_json::Value;
use std::collections::VecDeque;
use std::sync::mpsc::{self, RecvTimeoutError, Sender};
use std::sync::{Arc, Mutex, OnceLock};
use std::time::{Duration, Instant};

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
        let Some(id) = item
            .get("id")
            .and_then(Value::as_str)
            .filter(|id| is_valid_spotify_id(id))
        else {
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
                    if let Some(v) = vid.filter(|v| is_valid_yt_video_id(v)) {
                        if !title.is_empty() {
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

pub fn is_valid_spotify_id(s: &str) -> bool {
    s.len() == 22 && s.bytes().all(|b| b.is_ascii_alphanumeric())
}

pub fn is_valid_yt_video_id(s: &str) -> bool {
    s.len() == 11
        && s.bytes()
            .all(|b| b.is_ascii_alphanumeric() || b == b'_' || b == b'-')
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
    if !is_valid_spotify_id(track_id) {
        return Err(0);
    }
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
    use windows::Win32::System::Com::{CoCreateInstance, CLSCTX_INPROC_SERVER};
    use windows::Win32::UI::Accessibility::{
        CUIAutomation, IUIAutomation, IUIAutomationInvokePattern, TreeScope_Descendants,
        UIA_ButtonControlTypeId, UIA_ControlTypePropertyId, UIA_InvokePatternId,
    };
    use windows::Win32::UI::WindowsAndMessaging::{
        GetWindowRect, GetWindowTextW, IsIconic, ShowWindow, SW_MINIMIZE,
    };

    let valid_id = spotify_id.filter(|id| is_valid_spotify_id(id));
    let existing_hwnd = find_spotify_hwnd();
    let was_minimized = existing_hwnd
        .map(|h| unsafe { IsIconic(h).as_bool() })
        .unwrap_or(false);

    let has_exact_id = valid_id.is_some();
    let uri = if let Some(id) = valid_id {
        format!("spotify:track:{id}")
    } else {
        let q = format!("{title} {artist}").trim().to_string();
        format!("spotify:search:{}", url_encode_component(&q))
    };

    if is_spotify_installed() {
        open_url_os(&uri);
    } else {
        let web_url = if let Some(id) = valid_id {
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

    // `_com` MUST be declared before all COM pointers (`uia`, `btn_cond`, etc.)
    // so Rust drops every COM interface strictly BEFORE `CoUninitialize()` executes!
    let _com = crate::browser_nav::ComGuard::init_mta();
    unsafe {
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
    }
}

#[cfg(not(target_os = "windows"))]
fn play_spotify_s1(
    title: &str,
    artist: &str,
    spotify_id: Option<&str>,
    _restore_hwnd: isize,
) {
    let valid_id = spotify_id.filter(|id| is_valid_spotify_id(id));
    let url = if let Some(id) = valid_id {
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
) {
    let mut vid = track_yt.yt_video_id.filter(|id| is_valid_yt_video_id(id));
    if vid.is_none() {
        let mut http = WinHttpClient::new();
        let q = format!("{} {}", track_yt.title, track_yt.artist);
        vid = ytm_search_tracks(&mut http, &q, false)
            .into_iter()
            .next()
            .and_then(|t| t.yt_video_id)
            .filter(|id| is_valid_yt_video_id(id));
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
    if crate::browser_bridge::try_play_url(&url, prefer_ytm) {
        return;
    }
    #[cfg(target_os = "windows")]
    crate::browser_nav::navigate_or_open_youtube_tab(&url, prefer_ytm, tab_hint, restore_hwnd);
    #[cfg(not(target_os = "windows"))]
    {
        let _ = (tab_hint, restore_hwnd);
        open_url_os(&url);
    }
}

pub fn play_music_track(
    track: MusicTrack,
    target: MusicTarget,
    client_id: String,
    tab_hint: Option<BrowserTabHint>,
    restore_hwnd: isize,
    playlist_mode: bool,
) {
    if target == MusicTarget::Spotify {
        let _ = std::thread::Builder::new()
            .name("spotify-play".to_string())
            .stack_size(512 * 1024)
            .spawn(move || {
                let mut http = WinHttpClient::new();
                let mut sp_id = track
                    .spotify_id
                    .as_deref()
                    .filter(|id| is_valid_spotify_id(id))
                    .map(str::to_string);

                if let Some(token) = crate::spotify_auth::ensure_access_token(&client_id) {
                    if sp_id.is_none() {
                        let q = format!("{} {}", track.title, track.artist);
                        sp_id = spotify_search_tracks(&mut http, &token, &q, 1)
                            .into_iter()
                            .next()
                            .and_then(|t| t.spotify_id)
                            .filter(|id| is_valid_spotify_id(id));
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
                if sp_id.is_none()
                    && (playlist_mode
                        || track
                            .yt_video_id
                            .as_deref()
                            .is_some_and(is_valid_yt_video_id))
                {
                    launch_youtube_track(true, track, tab_hint, restore_hwnd);
                    return;
                }
                play_spotify_s1(&track.title, &track.artist, sp_id.as_deref(), restore_hwnd);
            });
        return;
    }

    let prefer_ytm = target == MusicTarget::YouTubeMusic;
    let _ = std::thread::Builder::new()
        .name("yt-play".to_string())
        .stack_size(512 * 1024)
        .spawn(move || {
            launch_youtube_track(prefer_ytm, track, tab_hint, restore_hwnd);
        });
}

pub fn queue_music_track(track: MusicTrack, client_id: String) {
    let _ = std::thread::Builder::new()
        .name("spotify-queue".to_string())
        .stack_size(512 * 1024)
        .spawn(move || {
            let mut http = WinHttpClient::new();
            let Some(token) = crate::spotify_auth::ensure_access_token(&client_id) else {
                return;
            };
            let mut sp_id = track.spotify_id.filter(|id| is_valid_spotify_id(id));
            if sp_id.is_none() {
                let q = format!("{} {}", track.title, track.artist);
                sp_id = spotify_search_tracks(&mut http, &token, &q, 1)
                    .into_iter()
                    .next()
                    .and_then(|t| t.spotify_id)
                    .filter(|id| is_valid_spotify_id(id));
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
    use windows::Win32::System::Memory::{GlobalLock, GlobalSize, GlobalUnlock};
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
            let max_u16 = (GlobalSize(hmem) / std::mem::size_of::<u16>()).min(8192);
            if max_u16 == 0 {
                return None;
            }
            let ptr = GlobalLock(hmem) as *const u16;
            if ptr.is_null() {
                return None;
            }
            let slice = std::slice::from_raw_parts(ptr, max_u16);
            let len = slice.iter().position(|&ch| ch == 0).unwrap_or(max_u16);
            let text = String::from_utf16_lossy(&slice[..len]);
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
pub fn set_clipboard_text(text: &str, owner_hwnd_raw: isize) -> bool {
    use windows::Win32::Foundation::{GlobalFree, HANDLE, HWND};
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

        let owner = HWND(owner_hwnd_raw as *mut _);
        if OpenClipboard(owner).is_err() {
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
pub fn set_clipboard_text(_text: &str, _owner_hwnd_raw: isize) -> bool {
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

enum SearchMsg {
    Query {
        query: String,
        target: MusicTarget,
        client_id: String,
    },
}

pub struct MusicSearchController {
    pub latest: Arc<Mutex<(String, Vec<MusicTrack>)>>,
    tx: Sender<SearchMsg>,
    last_sent: (String, MusicTarget),
}

impl MusicSearchController {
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

pub fn start_music_search_service(hwnd_raw: isize, search_msg_id: u32) -> MusicSearchController {
    let latest: Arc<Mutex<(String, Vec<MusicTrack>)>> =
        Arc::new(Mutex::new((String::new(), Vec::new())));
    let (tx, rx) = mpsc::channel::<SearchMsg>();

    let latest_ref = latest.clone();

    let _ = std::thread::Builder::new()
        .name("music-search".to_string())
        .stack_size(512 * 1024)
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
                    crate::spotify_auth::ensure_access_token(&client_id)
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
                                .stack_size(512 * 1024)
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
    fn id_validation_guards_uri_interpolation() {
        assert!(is_valid_yt_video_id("dQw4w9WgXcQ"));
        assert!(!is_valid_yt_video_id("short"));
        assert!(!is_valid_yt_video_id("abc&foo=bar"));
        assert!(is_valid_spotify_id("4cOdK2wGLETKBW3PvgPWqT"));
        assert!(!is_valid_spotify_id("4cOdK2wGLETKBW3PvgPWq!"));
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
}
