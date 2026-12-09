use serde::{Deserialize, Serialize};
use std::collections::BTreeMap;
use std::fs;
use std::path::{Path, PathBuf};
use std::sync::OnceLock;

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct QuickApp {
    pub id: String,
    pub name: String,
    pub target: String,
    pub icon: String,
    pub color: String,
}

#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", default)]
pub struct RecentTrack {
    pub title: String,
    pub artist: String,
    pub duration_secs: f64,
    pub spotify_id: Option<String>,
    pub yt_video_id: Option<String>,
    pub source: String, // "spotify" | "ytm" | "youtube" | ""
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", default)]
pub struct PlaylistStore {
    pub loop_mode: bool,
    pub shuffle: bool,
    pub tracks: Vec<RecentTrack>,
}

impl Default for PlaylistStore {
    fn default() -> Self {
        Self {
            loop_mode: true,
            shuffle: false,
            tracks: Vec::new(),
        }
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", default)]
pub struct AppConfig {
    pub glass_preset: String,       // "liquid" | "frosted" | "smoked" | "crystal"
    pub glass_opacity: f32,         // 0.20..0.88
    pub specular_intensity: f32,    // 0.0..1.0
    pub shadow_intensity: f32,      // 0.0..1.0 (0.0 = Off)
    pub accent_color: String,       // hex color
    pub dock_position: String,      // "taskbar-left" | "top-center" | "top-left" | "top-right" | "custom"
    pub top_offset: i32,            // 0..60
    pub horizontal_offset: i32,     // -300..300
    pub custom_x: i32,              // legacy primary-monitor DIP anchor X (-1 = unset)
    pub custom_y: i32,              // legacy primary-monitor DIP anchor Y (-1 = unset)
    pub custom_screen_x: Option<i32>, // multi-monitor virtual-screen physical anchor X (supports negative coords)
    pub custom_screen_y: Option<i32>, // multi-monitor virtual-screen physical anchor Y (supports negative coords)
    pub monitor_anchor_x: Option<i32>, // virtual-screen physical X identifying the target monitor for presets
    pub monitor_anchor_y: Option<i32>, // virtual-screen physical Y identifying the target monitor for presets
    pub scale: f32,                 // 0.85..1.25
    pub hover_to_open: bool,        // auto-expand on hover
    pub hover_open_delay_ms: u32,   // 0..1000
    pub instant_collapse: bool,     // collapse immediately when cursor leaves border
    pub auto_collapse_ms: u32,      // 0..12000 (used when instant_collapse is false)
    pub clock_24h: bool,
    pub show_clock: bool,
    pub show_battery: bool,
    pub show_sys_stats: bool,
    pub show_media_in_idle: bool,
    pub web_browsing_mode: bool,    // auto-ignore short social/feed video sounds (TikTok, Reels, Threads, Shorts)
    pub show_lyrics: bool,          // show live synced lyrics in collapsed pill (hides EQ & right widgets)
    pub lyrics_show_icon: bool,     // show album art circle on left of lyric pill (false = pure centered lyrics)
    pub lyrics_idle_lines: u8,      // 1..=3 lines visible in collapsed lyric pill
    pub lyrics_dynamic_width: bool,   // true = spring-stretch pill width to each sentence; false = fixed per-song width
    pub lyrics_align: String,         // "left" | "center" | "right"
    pub lyrics_transition: String,    // "fade" | "slide" | "wipe" | "karaoke" | "none" (1-line compact mode)
    pub lyrics_transition_speed: f32, // 0.3..2.5 (1.0 = normal ~320ms, <1 slower, >1 snappier)
    pub lyrics_offset_secs: f32,      // -60.0..60.0s wired/default sync offset (+delays lyrics, -advances)
    pub lyrics_bt_offset_secs: f32,   // -60.0..60.0s automatic Bluetooth output sync offset
    pub auto_bt_lyrics_offset: bool,  // switch offset automatically when default output is Bluetooth
    pub song_lyrics_offsets: BTreeMap<String, f32>, // per-track saved fine-tune offset ("yt:<videoId>" or "title|artist")
    pub visualizer_style: String,     // "bars" (WASAPI FFT) | "pulse" (beat orb) | "classic" (lightweight sine)
    pub progress_style: String,       // "wavy" | "slim"
    pub island_shape: String,         // "pill" | "notch" (flush top bezel)
    pub ctrl_click_through: bool,     // hold Ctrl while hovering to pass clicks through Island
    pub show_system_huds: bool,       // CapsLock/NumLock, laptop brightness, USB/Bluetooth device HUDs
    pub lock_position: bool,          // lock Island position in place (prevent accidental drag-move)
    pub keep_expanded: bool,          // keep Dynamic Island pinned in expanded view until toggled off
    pub auto_hide_edge: bool,         // auto-tuck pill into top screen edge when idle, reveal on hover
    pub magnetic_snap: bool,          // magnetically snap pill to top-center/corners/edges while dragging
    pub pinned_files: Vec<String>,    // persisted File Drop Shelf references (never copied/moved)
    pub show_volume_hud: bool,
    pub ambient_glow: bool,
    pub enable_island: bool,
    pub enable_dock: bool,
    pub dock_bottom_offset: i32,    // 4..64
    pub dock_icon_size: u32,        // 32..64
    pub dock_magnification: f32,    // 1.0..1.55
    pub dock_show_running_apps: bool,
    pub dock_show_dynamic_pill: bool,
    pub auto_hide_win_taskbar: bool,
    // Performance, Refresh Rate (60Hz-360Hz+), Memory & Crisp Typography
    pub target_fps: u32,            // 0 = Auto (monitor native Hz), or 30..500
    pub hit_test_hz: u32,           // 0 = Auto (monitor native Hz up to 360), or 30..500
    pub uncap_fps: bool,            // true = pass --disable-frame-rate-limit on launch
    pub animation_speed: f32,       // 0.3..2.0 (1.0 = normal, >1 = snappier)
    pub reduce_motion: bool,        // disable spring animations
    pub memory_mode: String,        // "ultra-low" | "balanced" | "performance"
    pub font_family: String,        // "Segoe UI Variable Text" | "Inter" | custom
    pub font_scale: f32,            // 0.85..1.35
    pub font_weight: u16,           // 400..700
    pub font_sharpness: String,     // "crisp" | "smooth" | "native"
    pub show_fps_overlay: bool,     // live FPS readout in Studio / idle
    pub fullscreen_auto_hide: bool, // auto-hide when a fullscreen game or video is active
    pub ghost_mode: bool,           // exclude Island from screenshots / screen capture
    pub show_privacy_dots: bool,    // show green (camera) / orange (mic) privacy dots
    pub show_notifications: bool,   // show Dynamic Island popups for IG/FB/Messenger/Windows toasts
    pub notif_duration_ms: u32,     // 2000..15000ms auto-dismiss delay for notifications
    pub start_with_windows: bool,   // launch automatically on Windows login
    pub language: String,           // "en" | "vi" | "zh"
    pub spotify_client_id: String,  // optional Spotify Developer Client ID for OAuth PKCE Like/Search sync
    pub search_hotkey: String,      // "alt+shift+space" | "alt+s" | "ctrl+space" | "alt+space" | "none"
    pub search_music_target: String, // "auto" | "spotify" | "ytm" | "youtube"
    pub recent_tracks: Vec<RecentTrack>,
    pub enabled_tabs: Vec<String>,
    pub quick_apps: Vec<QuickApp>,
}

impl Default for AppConfig {
    fn default() -> Self {
        Self {
            glass_preset: "liquid".to_string(),
            glass_opacity: 0.46,
            specular_intensity: 0.86,
            shadow_intensity: 0.45,
            accent_color: "#38bdf8".to_string(),
            dock_position: "top-center".to_string(),
            top_offset: 10,
            horizontal_offset: 0,
            custom_x: -1,
            custom_y: -1,
            custom_screen_x: None,
            custom_screen_y: None,
            monitor_anchor_x: None,
            monitor_anchor_y: None,
            scale: 1.0,
            hover_to_open: true,
            hover_open_delay_ms: 90,
            instant_collapse: true,
            auto_collapse_ms: 120,
            clock_24h: true,
            show_clock: true,
            show_battery: true,
            show_sys_stats: false,
            show_media_in_idle: true,
            web_browsing_mode: false,
            show_lyrics: true,
            lyrics_show_icon: false,
            lyrics_idle_lines: 1,
            lyrics_dynamic_width: true,
            lyrics_align: "center".to_string(),
            lyrics_transition: "fade".to_string(),
            lyrics_transition_speed: 1.0,
            lyrics_offset_secs: 0.0,
            lyrics_bt_offset_secs: 0.22,
            auto_bt_lyrics_offset: true,
            song_lyrics_offsets: BTreeMap::new(),
            visualizer_style: "bars".to_string(),
            progress_style: "wavy".to_string(),
            island_shape: "pill".to_string(),
            ctrl_click_through: true,
            show_system_huds: true,
            lock_position: false,
            keep_expanded: false,
            auto_hide_edge: false,
            magnetic_snap: true,
            pinned_files: Vec::new(),
            show_volume_hud: true,
            ambient_glow: true,
            enable_island: true,
            enable_dock: false,
            dock_bottom_offset: 10,
            dock_icon_size: 46,
            dock_magnification: 1.36,
            dock_show_running_apps: true,
            dock_show_dynamic_pill: true,
            auto_hide_win_taskbar: false,
            target_fps: 0,
            hit_test_hz: 0,
            uncap_fps: false,
            animation_speed: 1.0,
            reduce_motion: false,
            memory_mode: "ultra-low".to_string(),
            font_family: "Segoe UI Variable Text".to_string(),
            font_scale: 1.0,
            font_weight: 500,
            font_sharpness: "crisp".to_string(),
            show_fps_overlay: false,
            fullscreen_auto_hide: true,
            ghost_mode: false,
            show_privacy_dots: true,
            show_notifications: true,
            notif_duration_ms: 5000,
            start_with_windows: false,
            language: "en".to_string(),
            spotify_client_id: String::new(),
            search_hotkey: "alt+shift+space".to_string(),
            search_music_target: "auto".to_string(),
            recent_tracks: Vec::new(),
            enabled_tabs: vec![
                "media".to_string(),
                "timer".to_string(),
                "apps".to_string(),
                "clipboard".to_string(),
            ],
            quick_apps: vec![
                QuickApp {
                    id: "explorer".to_string(),
                    name: "Files".to_string(),
                    target: "explorer.exe".to_string(),
                    icon: "folder".to_string(),
                    color: "#38bdf8".to_string(),
                },
                QuickApp {
                    id: "terminal".to_string(),
                    name: "Terminal".to_string(),
                    target: "wt.exe".to_string(),
                    icon: "terminal".to_string(),
                    color: "#a78bfa".to_string(),
                },
                QuickApp {
                    id: "taskmgr".to_string(),
                    name: "Task Mgr".to_string(),
                    target: "taskmgr.exe".to_string(),
                    icon: "activity".to_string(),
                    color: "#34d399".to_string(),
                },
            ],
        }
    }
}

pub fn config_file_path() -> &'static Path {
    static PATH: OnceLock<PathBuf> = OnceLock::new();
    PATH.get_or_init(build_config_file_path)
}

fn build_config_file_path() -> PathBuf {
    #[cfg(target_os = "windows")]
    {
        let base = std::env::var("APPDATA")
            .map(PathBuf::from)
            .unwrap_or_else(|_| PathBuf::from("."));
        base.join("DynamicRust").join("config.json")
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
        base.join("Rustamic").join("config.json")
    }
    #[cfg(all(not(target_os = "windows"), not(target_os = "macos")))]
    {
        let base = std::env::var("XDG_CONFIG_HOME")
            .ok()
            .filter(|v| !v.trim().is_empty())
            .map(PathBuf::from)
            .or_else(|| {
                std::env::var("HOME")
                    .ok()
                    .map(|h| PathBuf::from(h).join(".config"))
            })
            .unwrap_or_else(|| PathBuf::from("."));
        base.join("rustamic").join("config.json")
    }
}

pub fn load_config() -> AppConfig {
    let path = config_file_path();
    // Guard against oversized/corrupted config files (max 256 KB)
    if let Ok(meta) = fs::metadata(path) {
        if meta.len() <= 262_144 {
            if let Ok(content) = fs::read_to_string(path) {
                if let Ok(parsed) = serde_json::from_str::<AppConfig>(&content) {
                    return parsed;
                }
            }
        }
    }
    let default = AppConfig::default();
    let _ = save_config(&default);
    default
}

fn write_atomic(path: &Path, content: &str) -> Result<(), String> {
    if let Some(parent) = path.parent() {
        fs::create_dir_all(parent).map_err(|e| e.to_string())?;
    }
    let tmp = path.with_extension(format!("json.{}.tmp", std::process::id()));
    fs::write(&tmp, content).map_err(|e| e.to_string())?;
    if fs::rename(&tmp, path).is_err() {
        let _ = fs::remove_file(path);
        fs::rename(&tmp, path).map_err(|e| {
            let _ = fs::remove_file(&tmp);
            e.to_string()
        })?;
    }
    Ok(())
}

pub fn save_config(cfg: &AppConfig) -> Result<(), String> {
    let json = serde_json::to_string_pretty(cfg).map_err(|e| e.to_string())?;
    write_atomic(config_file_path(), &json)
}

fn playlist_file_path() -> PathBuf {
    config_file_path().with_file_name("playlist.json")
}

pub fn load_playlist() -> PlaylistStore {
    let path = playlist_file_path();
    if let Ok(meta) = fs::metadata(&path) {
        if meta.len() <= 524_288 {
            if let Ok(content) = fs::read_to_string(&path) {
                if let Ok(parsed) = serde_json::from_str::<PlaylistStore>(&content) {
                    return parsed;
                }
            }
        }
    }
    PlaylistStore::default()
}

pub fn save_playlist(pl: &PlaylistStore) -> Result<(), String> {
    let json = serde_json::to_string_pretty(pl).map_err(|e| e.to_string())?;
    write_atomic(&playlist_file_path(), &json)
}
