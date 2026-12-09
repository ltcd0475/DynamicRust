use crate::audio::{self, AudioCmd, AudioCommander, AudioDevice, VolumeState};
use crate::config;
use crate::lyrics::{self, LyricsController};
use crate::media::{self, MediaCommand, MediaController};
use crate::notifications::{self, NotifWake, NotificationController};
use crate::perf::{self, PerfState};
use crate::renderer::{DirtyRect, NativeRenderer};
use crate::system::{self, SystemController};
use crate::tray::{TrayIcon, CMD_OPEN_STUDIO, CMD_QUIT, CMD_TOGGLE_VISIBLE};
use crate::ui::{RectF, SystemHudKind, UiEffect, UiState, CANVAS_H, CANVAS_W};
use std::fs::{File, OpenOptions};
use std::os::fd::{AsRawFd, FromRawFd, OwnedFd, RawFd};
use std::path::PathBuf;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::mpsc::{self, Receiver, Sender};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

enum AppEvent {
    MediaUpdated,
    LyricsUpdated,
    VolumeUpdated(bool),
    AudioDevicesUpdated,
    StatsUpdated,
    BrightnessChanged(u8),
    NotifUpdated,
    TrayCmd(u32),
}

struct WakePipe {
    read_fd: OwnedFd,
    write_fd: OwnedFd,
}

impl WakePipe {
    fn new() -> Result<Self, String> {
        let mut fds = [0 as libc::c_int; 2];
        if unsafe { libc::pipe2(fds.as_mut_ptr(), libc::O_NONBLOCK | libc::O_CLOEXEC) } != 0 {
            return Err("pipe2 failed".to_string());
        }
        unsafe {
            Ok(Self {
                read_fd: OwnedFd::from_raw_fd(fds[0]),
                write_fd: OwnedFd::from_raw_fd(fds[1]),
            })
        }
    }

    fn read_raw(&self) -> RawFd {
        self.read_fd.as_raw_fd()
    }

    fn write_raw(&self) -> RawFd {
        self.write_fd.as_raw_fd()
    }

    fn drain(&self) {
        let mut buf = [0u8; 64];
        loop {
            let n = unsafe {
                libc::read(
                    self.read_fd.as_raw_fd(),
                    buf.as_mut_ptr() as *mut _,
                    buf.len(),
                )
            };
            if n <= 0 {
                break;
            }
        }
    }
}

struct SingleInstanceLock {
    _file: File,
}

impl SingleInstanceLock {
    fn acquire() -> Option<Self> {
        let dir = std::env::var("XDG_RUNTIME_DIR")
            .ok()
            .filter(|s| !s.trim().is_empty())
            .map(PathBuf::from)
            .unwrap_or_else(|| PathBuf::from("/tmp"));
        let path = dir.join("rustamic.lock");
        let file = OpenOptions::new()
            .create(true)
            .read(true)
            .write(true)
            .truncate(false)
            .open(path)
            .ok()?;
        let rc = unsafe { libc::flock(file.as_raw_fd(), libc::LOCK_EX | libc::LOCK_NB) };
        if rc != 0 {
            return None;
        }
        Some(Self { _file: file })
    }
}

fn evdev_to_char(code: u32, shift: bool) -> Option<char> {
    let c = match code {
        1 => '\u{001b}',
        14 => '\u{0008}',
        28 | 96 => '\r',
        57 => ' ',
        2 => if shift { '!' } else { '1' },
        3 => if shift { '@' } else { '2' },
        4 => if shift { '#' } else { '3' },
        5 => if shift { '$' } else { '4' },
        6 => if shift { '%' } else { '5' },
        7 => if shift { '^' } else { '6' },
        8 => if shift { '&' } else { '7' },
        9 => if shift { '*' } else { '8' },
        10 => if shift { '(' } else { '9' },
        11 => if shift { ')' } else { '0' },
        12 => if shift { '_' } else { '-' },
        13 => if shift { '+' } else { '=' },
        16 => if shift { 'Q' } else { 'q' },
        17 => if shift { 'W' } else { 'w' },
        18 => if shift { 'E' } else { 'e' },
        19 => if shift { 'R' } else { 'r' },
        20 => if shift { 'T' } else { 't' },
        21 => if shift { 'Y' } else { 'y' },
        22 => if shift { 'U' } else { 'u' },
        23 => if shift { 'I' } else { 'i' },
        24 => if shift { 'O' } else { 'o' },
        25 => if shift { 'P' } else { 'p' },
        30 => if shift { 'A' } else { 'a' },
        31 => if shift { 'S' } else { 's' },
        32 => if shift { 'D' } else { 'd' },
        33 => if shift { 'F' } else { 'f' },
        34 => if shift { 'G' } else { 'g' },
        35 => if shift { 'H' } else { 'h' },
        36 => if shift { 'J' } else { 'j' },
        37 => if shift { 'K' } else { 'k' },
        38 => if shift { 'L' } else { 'l' },
        44 => if shift { 'Z' } else { 'z' },
        45 => if shift { 'X' } else { 'x' },
        46 => if shift { 'C' } else { 'c' },
        47 => if shift { 'V' } else { 'v' },
        48 => if shift { 'B' } else { 'b' },
        49 => if shift { 'N' } else { 'n' },
        50 => if shift { 'M' } else { 'm' },
        51 => if shift { '<' } else { ',' },
        52 => if shift { '>' } else { '.' },
        53 => if shift { '?' } else { '/' },
        _ => return None,
    };
    Some(c)
}

struct CoreRuntime {
    ui: UiState,
    perf: PerfState,
    media_ctrl: MediaController,
    lyrics_ctrl: LyricsController,
    notif_ctrl: NotificationController,
    sys_ctrl: SystemController,
    audio_cmd: AudioCommander,
    volume_latest: Arc<Mutex<VolumeState>>,
    audio_devices_latest: Arc<Mutex<Vec<AudioDevice>>>,
    audio_devices_seeded: bool,
    _tray: TrayIcon,
    ev_rx: Receiver<AppEvent>,
    visible: bool,
    should_quit: bool,
    reposition_requested: bool,
    focusable_requested: Option<bool>,
    idle_trim_triggered: bool,
    last_capsule_click: Option<(Instant, (f32, f32), bool)>,
    last_clock_minute: u64,
    last_render_at: Instant,
    last_transient_trim: Instant,
    idle_trimmed: bool,
}

impl CoreRuntime {
    fn new(wake_write_fd: RawFd, initial_hz: u32) -> Self {
        let mut cfg = config::load_config();
        cfg.start_with_windows = system::is_start_with_windows();
        let mut perf = PerfState::new(&cfg);
        if (30..=500).contains(&initial_hz) {
            perf.detected_refresh_hz = initial_hz;
            perf.update_from_config(&cfg);
        }
        let hw = perf.profile(&cfg);

        let (ev_tx, ev_rx) = mpsc::channel::<AppEvent>();
        let signal_pipe = move || {
            let b = [1u8];
            unsafe {
                let _ = libc::write(wake_write_fd, b.as_ptr() as *const _, 1);
            }
        };
        let make_wake = |tx: Sender<AppEvent>, ev_fn: fn() -> AppEvent| -> Arc<dyn Fn() + Send + Sync> {
            Arc::new(move || {
                let _ = tx.send(ev_fn());
                signal_pipe();
            })
        };

        let media_ctrl = media::start_media_service(
            make_wake(ev_tx.clone(), || AppEvent::MediaUpdated),
            cfg.web_browsing_mode,
        );
        let lyrics_ctrl = lyrics::start_lyrics_service(make_wake(ev_tx.clone(), || {
            AppEvent::LyricsUpdated
        }));
        let notif_ctrl = notifications::start_notification_service(
            make_wake(ev_tx.clone(), || AppEvent::NotifUpdated),
            cfg.show_notifications,
        );
        let tx_bright = ev_tx.clone();
        let wake_bright: Arc<dyn Fn(u8) + Send + Sync> = Arc::new(move |pct| {
            let _ = tx_bright.send(AppEvent::BrightnessChanged(pct));
            signal_pipe();
        });
        let sys_ctrl = system::start_system_monitor(
            make_wake(ev_tx.clone(), || AppEvent::StatsUpdated),
            wake_bright,
            cfg.show_sys_stats,
            cfg.show_battery,
            cfg.show_privacy_dots,
        );
        let volume_latest = Arc::new(Mutex::new(VolumeState::default()));
        let audio_devices_latest = Arc::new(Mutex::new(Vec::<AudioDevice>::new()));
        let tx_vol = ev_tx.clone();
        let wake_vol: Arc<dyn Fn(bool) + Send + Sync> = Arc::new(move |silent| {
            let _ = tx_vol.send(AppEvent::VolumeUpdated(silent));
            signal_pipe();
        });
        let wake_devs = make_wake(ev_tx.clone(), || AppEvent::AudioDevicesUpdated);
        let audio_cmd = AudioCommander::start(
            wake_vol.clone(),
            wake_devs.clone(),
            volume_latest.clone(),
            audio_devices_latest.clone(),
        );
        audio::start_volume_monitor(
            wake_vol,
            wake_devs,
            volume_latest.clone(),
            audio_devices_latest.clone(),
        );

        let tx_tray = ev_tx.clone();
        let tray = TrayIcon::new(Arc::new(move |cmd| {
            let _ = tx_tray.send(AppEvent::TrayCmd(cmd));
            signal_pipe();
        }));

        let mut ui = UiState::new(cfg.clone(), hw);
        let (expand_up, align) = anchor_for_config(&cfg);
        ui.set_anchor(expand_up, align);

        Self {
            ui,
            perf,
            media_ctrl,
            lyrics_ctrl,
            notif_ctrl,
            sys_ctrl,
            audio_cmd,
            volume_latest,
            audio_devices_latest,
            audio_devices_seeded: false,
            _tray: tray,
            ev_rx,
            visible: true,
            should_quit: false,
            reposition_requested: false,
            focusable_requested: None,
            idle_trim_triggered: false,
            last_capsule_click: None,
            last_clock_minute: current_unix_minute(),
            last_render_at: Instant::now(),
            last_transient_trim: Instant::now(),
            idle_trimmed: false,
        }
    }

    fn drain_events(&mut self) {
        while let Ok(ev) = self.ev_rx.try_recv() {
            match ev {
                AppEvent::MediaUpdated => {
                    let next = self.media_ctrl.latest.lock().ok().map(|mut m| {
                        let mut info = m.clone();
                        info.thumbnail_bytes = m.thumbnail_bytes.take();
                        info
                    });
                    if let Some(info) = next {
                        if !info.has_session || info.thumbnail_id == 0 {
                            self.ui.art = None;
                            self.ui.art_id = 0;
                        }
                        self.ui.on_media_update(info);
                        self.sync_lyrics_request();
                    }
                }
                AppEvent::LyricsUpdated => {
                    if let Ok(lyr) = self.lyrics_ctrl.latest.lock() {
                        let data = lyr.clone();
                        drop(lyr);
                        self.ui.on_lyrics_update(data);
                    }
                }
                AppEvent::VolumeUpdated(silent) => {
                    if let Ok(v) = self.volume_latest.lock() {
                        let vol = *v;
                        drop(v);
                        if silent {
                            self.ui.volume = vol;
                            self.ui.dirty = true;
                        } else {
                            self.ui.on_volume_external(vol);
                        }
                    }
                }
                AppEvent::AudioDevicesUpdated => {
                    if let Ok(devs) = self.audio_devices_latest.lock() {
                        let next_devs = devs.clone();
                        drop(devs);
                        if self.audio_devices_seeded {
                            if let Some(added) = next_devs
                                .iter()
                                .find(|d| !self.ui.audio_devices.iter().any(|o| o.id == d.id))
                            {
                                self.ui
                                    .on_system_hud(SystemHudKind::DeviceConnected(added.name.clone()));
                            } else if let Some(removed) = self
                                .ui
                                .audio_devices
                                .iter()
                                .find(|o| !next_devs.iter().any(|d| d.id == o.id))
                            {
                                self.ui.on_system_hud(SystemHudKind::DeviceDisconnected(
                                    removed.name.clone(),
                                ));
                            }
                        } else {
                            self.audio_devices_seeded = true;
                        }
                        self.ui.audio_devices = next_devs;
                        self.ui.dirty = true;
                    }
                }
                AppEvent::StatsUpdated => {
                    if let Ok(st) = self.sys_ctrl.latest.lock() {
                        self.ui.stats = st.clone();
                        self.ui.hardware.app_ram_mb = perf::read_app_ram_mb();
                        self.ui.dirty = true;
                    }
                }
                AppEvent::BrightnessChanged(pct) => {
                    self.ui.on_system_hud(SystemHudKind::Brightness(pct));
                }
                AppEvent::NotifUpdated => {
                    let banner = self
                        .notif_ctrl
                        .latest
                        .lock()
                        .ok()
                        .and_then(|mut g| g.take());
                    if let Some(b) = banner {
                        self.ui.on_notification(b);
                    }
                }
                AppEvent::TrayCmd(cmd) => match cmd {
                    CMD_TOGGLE_VISIBLE => {
                        self.visible = !self.visible;
                        self.ui.dirty = true;
                    }
                    CMD_OPEN_STUDIO => {
                        self.visible = true;
                        self.ui.expanded = true;
                        self.ui.settings_open = true;
                        self.ui.audio_picker_open = false;
                        self.ui.hardware = self.perf.profile(&self.ui.config);
                        self.ui.dirty = true;
                    }
                    CMD_QUIT => {
                        self.should_quit = true;
                    }
                    _ => {}
                },
            }
        }
    }

    fn sync_lyrics_request(&mut self) {
        let want = self.ui.config.show_lyrics
            && self.ui.media.has_session
            && !self.ui.media.title.trim().is_empty();
        if want {
            let source_hint = self
                .ui
                .media
                .browser_tab_hint
                .as_ref()
                .map(|h| h.tab_title.as_str())
                .filter(|s| !s.is_empty())
                .unwrap_or(&self.ui.media.app_name);
            let video_id = self
                .ui
                .media
                .browser_tab_hint
                .as_ref()
                .and_then(|h| h.video_id.as_deref());
            self.lyrics_ctrl.request(
                &self.ui.media.title,
                &self.ui.media.artist,
                &self.ui.media.album,
                self.ui.media.duration_secs,
                source_hint,
                video_id,
            );
        } else {
            self.lyrics_ctrl.clear();
        }
    }

    fn apply_effects(&mut self, effects: Vec<UiEffect>, renderer: &mut NativeRenderer) {
        for eff in effects {
            match eff {
                UiEffect::SaveConfig => {
                    let _ = config::save_config(&self.ui.config);
                    self.perf.update_from_config(&self.ui.config);
                    self.ui.hardware = self.perf.profile(&self.ui.config);
                    self.media_ctrl
                        .set_web_browsing_mode(self.ui.config.web_browsing_mode);
                    self.sys_ctrl
                        .active_flag
                        .store(self.ui.wants_live_sys_stats(), Ordering::Relaxed);
                    self.sys_ctrl
                        .battery_flag
                        .store(self.ui.config.show_battery, Ordering::Relaxed);
                    self.sys_ctrl
                        .privacy_flag
                        .store(self.ui.config.show_privacy_dots, Ordering::Relaxed);
                    self.sys_ctrl.trigger_refresh();
                    self.notif_ctrl
                        .enabled_flag
                        .store(self.ui.config.show_notifications, Ordering::Relaxed);
                    let _ = self.notif_ctrl.wake_tx.send(NotifWake::ConfigChanged);
                    self.sync_lyrics_request();
                }
                UiEffect::RepositionWindow => {
                    let (expand_up, align) = anchor_for_config(&self.ui.config);
                    self.ui.set_anchor(expand_up, align);
                    self.reposition_requested = true;
                    self.ui.dirty = true;
                }
                UiEffect::SetFocusable(f) => {
                    self.focusable_requested = Some(f);
                }
                UiEffect::MediaCmd(cmd) => self.media_ctrl.send(cmd),
                UiEffect::SetVolume(lvl) => {
                    let clamped = lvl.min(100);
                    self.ui.volume = VolumeState {
                        level: clamped,
                        muted: false,
                    };
                    self.ui.dirty = true;
                    self.audio_cmd.send(AudioCmd::SetVolume(clamped));
                }
                UiEffect::AdjustVolume(delta) => {
                    let next = (self.ui.volume.level as i32 + delta).clamp(0, 100) as u32;
                    let vol = VolumeState {
                        level: next,
                        muted: false,
                    };
                    self.ui.on_volume_external(vol);
                    self.audio_cmd.send(AudioCmd::SetVolume(next));
                }
                UiEffect::ToggleMute => {
                    self.ui.volume.muted = !self.ui.volume.muted;
                    self.ui.dirty = true;
                    self.audio_cmd.send(AudioCmd::ToggleMute);
                }
                UiEffect::RefreshAudioDevices => {
                    self.audio_cmd.send(AudioCmd::RefreshDevices);
                }
                UiEffect::SetAudioOutputDevice(id) => {
                    self.audio_cmd.send(AudioCmd::SetDefaultDevice(id));
                }
                UiEffect::ApplyGhostMode(_) => {}
                UiEffect::ApplyStartWithWindows(enable) => {
                    self.ui.config.start_with_windows = system::set_start_with_windows(enable);
                    let _ = config::save_config(&self.ui.config);
                    self.ui.dirty = true;
                }
                UiEffect::ActivateNotification {
                    target_hwnd,
                    app_match_hint,
                } => {
                    notifications::activate_notification_target(target_hwnd, &app_match_hint);
                }
                UiEffect::ActivateMediaSource => {
                    notifications::activate_media_target(
                        &self.ui.media.raw_app_id,
                        &self.ui.media.app_name,
                        &self.ui.media.title,
                        &self.ui.media.artist,
                        &self.ui.media.album,
                        self.ui.media.is_playing,
                        self.ui.media.browser_tab_hint.clone(),
                    );
                }
                UiEffect::OpenFilePath(path) => {
                    system::open_file_path(&path);
                }
                UiEffect::StartFileDragOut(path) => {
                    let _ = system::start_file_drag_out(&path);
                }
                UiEffect::TrimRam => {
                    renderer.trim_gpu_memory();
                    perf::trim_process_working_set();
                    self.idle_trim_triggered = true;
                    self.ui.hardware.app_ram_mb = perf::read_app_ram_mb();
                    self.ui.dirty = self.ui.expanded;
                }
                UiEffect::ResetConfig => {
                    let mut def = config::AppConfig::default();
                    let _ = system::set_start_with_windows(false);
                    def.start_with_windows = false;
                    let _ = config::save_config(&def);
                    self.ui.config = def;
                    self.perf.update_from_config(&self.ui.config);
                    self.ui.hardware = self.perf.profile(&self.ui.config);
                    self.media_ctrl
                        .set_web_browsing_mode(self.ui.config.web_browsing_mode);
                    self.sys_ctrl
                        .active_flag
                        .store(self.ui.wants_live_sys_stats(), Ordering::Relaxed);
                    self.sys_ctrl
                        .battery_flag
                        .store(self.ui.config.show_battery, Ordering::Relaxed);
                    self.sys_ctrl
                        .privacy_flag
                        .store(self.ui.config.show_privacy_dots, Ordering::Relaxed);
                    self.sys_ctrl.trigger_refresh();
                    self.notif_ctrl
                        .enabled_flag
                        .store(self.ui.config.show_notifications, Ordering::Relaxed);
                    let _ = self.notif_ctrl.wake_tx.send(NotifWake::ConfigChanged);
                    self.sync_lyrics_request();
                    let (expand_up, align) = anchor_for_config(&self.ui.config);
                    self.ui.set_anchor(expand_up, align);
                    self.reposition_requested = true;
                    self.ui.dirty = true;
                }
                UiEffect::PasteFocusedField
                | UiEffect::CopyText(_)
                | UiEffect::SpotifyConnect
                | UiEffect::SpotifyDisconnect
                | UiEffect::SearchMusic { .. }
                | UiEffect::PlaySearchedTrack { .. }
                | UiEffect::QueueSearchedTrack(_)
                | UiEffect::ApplySearchHotkey
                | UiEffect::OpenYtExtensionFolder
                | UiEffect::SavePlaylist
                | UiEffect::PauseBrowserExtension => {}
            }
        }
    }

    fn handle_capsule_click(&mut self, x: f32, y: f32) {
        let now = Instant::now();
        let is_dbl = self
            .last_capsule_click
            .map(|(prev_at, (px, py), _)| {
                now.duration_since(prev_at) <= Duration::from_millis(520)
                    && (x - px).abs() <= 14.0
                    && (y - py).abs() <= 14.0
            })
            .unwrap_or(false);
        if is_dbl {
            let was_collapsed = self.last_capsule_click.map(|(_, _, c)| c).unwrap_or(false);
            self.last_capsule_click = None;
            if self.ui.media.has_session && !self.ui.show_studio() {
                notifications::activate_media_target(
                    &self.ui.media.raw_app_id,
                    &self.ui.media.app_name,
                    &self.ui.media.title,
                    &self.ui.media.artist,
                    &self.ui.media.album,
                    self.ui.media.is_playing,
                    self.ui.media.browser_tab_hint.clone(),
                );
                if was_collapsed && !self.ui.config.hover_to_open {
                    self.ui.expanded = false;
                    self.ui.dirty = true;
                }
            }
        } else {
            let was_collapsed = !self.ui.expanded;
            self.last_capsule_click = Some((now, (x, y), was_collapsed));
            self.ui.on_pill_click();
        }
    }

    fn step(&mut self, renderer: &mut NativeRenderer, last_frame: &mut Instant) -> (bool, i32) {
        self.drain_events();

        let cur_min = current_unix_minute();
        if cur_min != self.last_clock_minute {
            self.last_clock_minute = cur_min;
            if self.ui.config.show_clock {
                self.ui.dirty = true;
            }
        }

        if !self.idle_trimmed && !self.ui.media.is_playing && !self.ui.is_animating() && self.last_render_at.elapsed() >= Duration::from_secs(5) {
            self.idle_trimmed = true;
            renderer.trim_gpu_memory();
            perf::trim_process_working_set();
            self.idle_trim_triggered = true;
            self.ui.hardware.app_ram_mb = perf::read_app_ram_mb();
        } else if self.ui.media.is_playing
            && self.last_transient_trim.elapsed() >= Duration::from_secs(60)
        {
            self.last_transient_trim = Instant::now();
            renderer.trim_transient_caches();
        }

        let want_sys = self.ui.wants_live_sys_stats();
        if self.sys_ctrl.active_flag.swap(want_sys, Ordering::Relaxed) != want_sys && want_sys {
            self.ui.hardware.app_ram_mb = perf::read_app_ram_mb();
            self.sys_ctrl.trigger_refresh();
        }

        let mut rendered = false;
        let animating = self.ui.is_animating();
        let deadline_due = self
            .ui
            .next_deadline_us()
            .map(|us| us <= 1_500)
            .unwrap_or(false);

        let mut wait_us: Option<u64> = None;

        if self.visible && (animating || self.ui.dirty || deadline_due) {
            let now = Instant::now();
            let dt = if animating {
                now.duration_since(*last_frame)
                    .as_secs_f32()
                    .clamp(0.001, 0.033)
            } else {
                1.0 / 120.0
            };
            *last_frame = now;

            let effects = self.ui.tick(dt);
            self.apply_effects(effects, renderer);

            if animating || self.ui.dirty {
                self.ui.render(renderer);
                rendered = true;
                self.last_render_at = Instant::now();
                self.idle_trimmed = false;
            }

            if self.ui.is_animating() {
                let target_hz = perf::resolve_fps_target(
                    self.perf.detected_refresh_hz,
                    self.ui.config.target_fps,
                );
                let frame_budget_us = self.ui.desired_frame_us(target_hz);
                let spent_us = now.elapsed().as_micros() as u64;
                let frame_sleep = frame_budget_us.saturating_sub(spent_us).max(1_000);
                wait_us = Some(match self.ui.next_deadline_us() {
                    Some(d) => frame_sleep.min(d),
                    None => frame_sleep,
                });
            } else if let Some(d) = self.ui.next_deadline_us() {
                wait_us = Some(d);
            }
        } else if let Some(d) = self.ui.next_deadline_us() {
            wait_us = Some(d);
        }

        let clock_ms = if self.ui.config.show_clock {
            ms_until_next_minute() as i32
        } else {
            60_000
        };
        let mut timeout_ms = match wait_us {
            Some(us) => ((us / 1000).max(1) as i32).min(clock_ms),
            None => clock_ms,
        };
        if !self.idle_trimmed && !self.ui.media.is_playing && !self.ui.is_animating() {
            let rem_ms = Duration::from_secs(5)
                .saturating_sub(self.last_render_at.elapsed())
                .as_millis()
                .max(1) as i32;
            timeout_ms = timeout_ms.min(rem_ms);
        }
        (rendered, timeout_ms)
    }
}

fn anchor_for_config(cfg: &config::AppConfig) -> (bool, u8) {
    match cfg.dock_position.as_str() {
        "taskbar-left" => (true, 0),
        "top-left" => (false, 0),
        "top-right" => (false, 2),
        _ => (false, 1),
    }
}

fn current_unix_minute() -> u64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_secs() / 60)
        .unwrap_or(0)
}

fn ms_until_next_minute() -> u64 {
    let secs = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_secs() % 60)
        .unwrap_or(0);
    ((60 - secs).max(1) * 1000).min(60_000)
}

static QUIT_SIGNAL: AtomicBool = AtomicBool::new(false);

extern "C" fn handle_posix_signal(_sig: libc::c_int) {
    QUIT_SIGNAL.store(true, Ordering::Relaxed);
}

pub fn run() {
    let Some(_lock) = SingleInstanceLock::acquire() else {
        eprintln!("Rustamic is already running.");
        return;
    };

    unsafe {
        libc::signal(libc::SIGINT, handle_posix_signal as *const () as usize);
        libc::signal(libc::SIGTERM, handle_posix_signal as *const () as usize);
    }

    if std::env::var_os("WAYLAND_DISPLAY").is_some() {
        match wayland_backend::run_wayland() {
            Ok(()) => return,
            Err(reason) => {
                eprintln!("Wayland Layer-Shell unavailable ({reason}); falling back to X11/XWayland.");
            }
        }
    }

    if let Err(err) = x11_backend::run_x11() {
        eprintln!("Rustamic Linux error: {err}");
    }
}

// =========================================================================
// Backend 1: Native Wayland Layer-Shell (`zwlr_layer_shell_v1`)
// =========================================================================
mod wayland_backend {
    use super::*;
    use std::os::fd::AsFd;
    use wayland_client::protocol::{
        wl_buffer, wl_callback, wl_compositor, wl_keyboard, wl_output, wl_pointer, wl_region,
        wl_registry, wl_seat, wl_shm, wl_shm_pool, wl_surface,
    };
    use wayland_client::{Connection, Dispatch, QueueHandle, WEnum};
    use wayland_protocols::wp::fractional_scale::v1::client::{
        wp_fractional_scale_manager_v1, wp_fractional_scale_v1,
    };
    use wayland_protocols::wp::viewporter::client::{wp_viewport, wp_viewporter};
    use wayland_protocols_plasma::blur::client::{
        org_kde_kwin_blur, org_kde_kwin_blur_manager,
    };
    use wayland_protocols_wlr::layer_shell::v1::client::{
        zwlr_layer_shell_v1::{self, Layer},
        zwlr_layer_surface_v1::{self, Anchor, KeyboardInteractivity},
    };

    struct ShmBuffer {
        fd: OwnedFd,
        ptr: *mut u8,
        len: usize,
        wl_buf: wl_buffer::WlBuffer,
        pool: wl_shm_pool::WlShmPool,
    }

    impl ShmBuffer {
        fn new(
            shm: &wl_shm::WlShm,
            qh: &QueueHandle<WlState>,
            width: u32,
            height: u32,
            slot: usize,
        ) -> Result<Self, String> {
            let stride = width * 4;
            let len = (stride * height) as usize;
            let name = std::ffi::CString::new("rustamic-shm").unwrap();
            let raw_fd = unsafe { libc::memfd_create(name.as_ptr(), libc::MFD_CLOEXEC) };
            if raw_fd < 0 {
                return Err("memfd_create failed".to_string());
            }
            let fd = unsafe { OwnedFd::from_raw_fd(raw_fd) };
            if unsafe { libc::ftruncate(fd.as_raw_fd(), len as libc::off_t) } != 0 {
                return Err("ftruncate shm failed".to_string());
            }
            let ptr = unsafe {
                libc::mmap(
                    std::ptr::null_mut(),
                    len,
                    libc::PROT_READ | libc::PROT_WRITE,
                    libc::MAP_SHARED,
                    fd.as_raw_fd(),
                    0,
                )
            };
            if ptr == libc::MAP_FAILED {
                return Err("mmap shm failed".to_string());
            }
            let pool = shm.create_pool(fd.as_fd(), len as i32, qh, ());
            let wl_buf = pool.create_buffer(
                0,
                width as i32,
                height as i32,
                stride as i32,
                wl_shm::Format::Argb8888,
                qh,
                slot,
            );
            Ok(Self {
                fd,
                ptr: ptr as *mut u8,
                len,
                wl_buf,
                pool,
            })
        }

        fn as_mut_slice(&mut self) -> &mut [u8] {
            unsafe { std::slice::from_raw_parts_mut(self.ptr, self.len) }
        }
    }

    impl Drop for ShmBuffer {
        fn drop(&mut self) {
            self.wl_buf.destroy();
            self.pool.destroy();
            unsafe {
                let _ = libc::munmap(self.ptr as *mut _, self.len);
            }
            let _ = &self.fd;
        }
    }

    struct WlState {
        compositor: Option<wl_compositor::WlCompositor>,
        shm: Option<wl_shm::WlShm>,
        layer_shell: Option<zwlr_layer_shell_v1::ZwlrLayerShellV1>,
        kde_blur_mgr: Option<org_kde_kwin_blur_manager::OrgKdeKwinBlurManager>,
        viewporter: Option<wp_viewporter::WpViewporter>,
        frac_scale_mgr: Option<wp_fractional_scale_manager_v1::WpFractionalScaleManagerV1>,
        seat: Option<wl_seat::WlSeat>,
        pointer: Option<wl_pointer::WlPointer>,
        keyboard: Option<wl_keyboard::WlKeyboard>,
        surface: Option<wl_surface::WlSurface>,
        layer_surface: Option<zwlr_layer_surface_v1::ZwlrLayerSurfaceV1>,
        kde_blur: Option<org_kde_kwin_blur::OrgKdeKwinBlur>,
        configured: bool,
        closed: bool,
        output_hz: u32,
        int_scale: i32,
        frac_scale_120: Option<u32>,
        slot_in_use: [bool; 2],
        frame_pending: bool,
        shift_held: bool,
        ctrl_held: bool,
        scroll_accum_y: f64,
        pointer_x: f32,
        pointer_y: f32,
        pointer_inside: bool,
        pending_events: Vec<WlInputEvent>,
    }

    enum WlInputEvent {
        Enter,
        Leave,
        Motion(f32, f32),
        ButtonDown(u32, f32, f32),
        ButtonUp(u32, f32, f32),
        Scroll(i32),
        KeyChar(char),
        CtrlChanged,
    }

    impl Dispatch<wl_registry::WlRegistry, ()> for WlState {
        fn event(
            state: &mut Self,
            reg: &wl_registry::WlRegistry,
            event: wl_registry::Event,
            _: &(),
            _: &Connection,
            qh: &QueueHandle<Self>,
        ) {
            if let wl_registry::Event::Global {
                name,
                interface,
                version,
            } = event
            {
                match interface.as_str() {
                    "wl_compositor" => {
                        state.compositor = Some(reg.bind::<wl_compositor::WlCompositor, _, _>(
                            name,
                            version.min(6),
                            qh,
                            (),
                        ));
                    }
                    "wl_shm" => {
                        state.shm = Some(reg.bind::<wl_shm::WlShm, _, _>(name, 1, qh, ()));
                    }
                    "zwlr_layer_shell_v1" => {
                        state.layer_shell = Some(
                            reg.bind::<zwlr_layer_shell_v1::ZwlrLayerShellV1, _, _>(
                                name,
                                version.min(4),
                                qh,
                                (),
                            ),
                        );
                    }
                    "org_kde_kwin_blur_manager" => {
                        state.kde_blur_mgr = Some(
                            reg.bind::<org_kde_kwin_blur_manager::OrgKdeKwinBlurManager, _, _>(
                                name, 1, qh, (),
                            ),
                        );
                    }
                    "wp_viewporter" => {
                        state.viewporter =
                            Some(reg.bind::<wp_viewporter::WpViewporter, _, _>(name, 1, qh, ()));
                    }
                    "wp_fractional_scale_manager_v1" => {
                        state.frac_scale_mgr = Some(
                            reg.bind::<wp_fractional_scale_manager_v1::WpFractionalScaleManagerV1, _, _>(
                                name, 1, qh, (),
                            ),
                        );
                    }
                    "wl_seat" => {
                        state.seat =
                            Some(reg.bind::<wl_seat::WlSeat, _, _>(name, version.min(8), qh, ()));
                    }
                    "wl_output" => {
                        let _ = reg.bind::<wl_output::WlOutput, _, _>(name, version.min(4), qh, ());
                    }
                    _ => {}
                }
            }
        }
    }

    impl Dispatch<wl_compositor::WlCompositor, ()> for WlState {
        fn event(_: &mut Self, _: &wl_compositor::WlCompositor, _: wl_compositor::Event, _: &(), _: &Connection, _: &QueueHandle<Self>) {}
    }
    impl Dispatch<wl_shm::WlShm, ()> for WlState {
        fn event(_: &mut Self, _: &wl_shm::WlShm, _: wl_shm::Event, _: &(), _: &Connection, _: &QueueHandle<Self>) {}
    }
    impl Dispatch<wl_shm_pool::WlShmPool, ()> for WlState {
        fn event(_: &mut Self, _: &wl_shm_pool::WlShmPool, _: wl_shm_pool::Event, _: &(), _: &Connection, _: &QueueHandle<Self>) {}
    }
    impl Dispatch<wl_buffer::WlBuffer, usize> for WlState {
        fn event(
            state: &mut Self,
            _: &wl_buffer::WlBuffer,
            event: wl_buffer::Event,
            slot: &usize,
            _: &Connection,
            _: &QueueHandle<Self>,
        ) {
            if matches!(event, wl_buffer::Event::Release) && *slot < 2 {
                state.slot_in_use[*slot] = false;
            }
        }
    }
    impl Dispatch<wl_callback::WlCallback, ()> for WlState {
        fn event(
            state: &mut Self,
            _: &wl_callback::WlCallback,
            event: wl_callback::Event,
            _: &(),
            _: &Connection,
            _: &QueueHandle<Self>,
        ) {
            if matches!(event, wl_callback::Event::Done { .. }) {
                state.frame_pending = false;
            }
        }
    }
    impl Dispatch<wl_region::WlRegion, ()> for WlState {
        fn event(_: &mut Self, _: &wl_region::WlRegion, _: wl_region::Event, _: &(), _: &Connection, _: &QueueHandle<Self>) {}
    }
    impl Dispatch<wl_surface::WlSurface, ()> for WlState {
        fn event(
            state: &mut Self,
            _: &wl_surface::WlSurface,
            event: wl_surface::Event,
            _: &(),
            _: &Connection,
            _: &QueueHandle<Self>,
        ) {
            if let wl_surface::Event::PreferredBufferScale { factor } = event {
                state.int_scale = factor.clamp(1, 4);
            }
        }
    }
    impl Dispatch<zwlr_layer_shell_v1::ZwlrLayerShellV1, ()> for WlState {
        fn event(_: &mut Self, _: &zwlr_layer_shell_v1::ZwlrLayerShellV1, _: zwlr_layer_shell_v1::Event, _: &(), _: &Connection, _: &QueueHandle<Self>) {}
    }
    impl Dispatch<zwlr_layer_surface_v1::ZwlrLayerSurfaceV1, ()> for WlState {
        fn event(
            state: &mut Self,
            ls: &zwlr_layer_surface_v1::ZwlrLayerSurfaceV1,
            event: zwlr_layer_surface_v1::Event,
            _: &(),
            _: &Connection,
            _: &QueueHandle<Self>,
        ) {
            match event {
                zwlr_layer_surface_v1::Event::Configure { serial, .. } => {
                    ls.ack_configure(serial);
                    state.configured = true;
                }
                zwlr_layer_surface_v1::Event::Closed => {
                    state.closed = true;
                }
                _ => {}
            }
        }
    }
    impl Dispatch<org_kde_kwin_blur_manager::OrgKdeKwinBlurManager, ()> for WlState {
        fn event(_: &mut Self, _: &org_kde_kwin_blur_manager::OrgKdeKwinBlurManager, _: org_kde_kwin_blur_manager::Event, _: &(), _: &Connection, _: &QueueHandle<Self>) {}
    }
    impl Dispatch<org_kde_kwin_blur::OrgKdeKwinBlur, ()> for WlState {
        fn event(_: &mut Self, _: &org_kde_kwin_blur::OrgKdeKwinBlur, _: org_kde_kwin_blur::Event, _: &(), _: &Connection, _: &QueueHandle<Self>) {}
    }
    impl Dispatch<wp_viewporter::WpViewporter, ()> for WlState {
        fn event(_: &mut Self, _: &wp_viewporter::WpViewporter, _: wp_viewporter::Event, _: &(), _: &Connection, _: &QueueHandle<Self>) {}
    }
    impl Dispatch<wp_viewport::WpViewport, ()> for WlState {
        fn event(_: &mut Self, _: &wp_viewport::WpViewport, _: wp_viewport::Event, _: &(), _: &Connection, _: &QueueHandle<Self>) {}
    }
    impl Dispatch<wp_fractional_scale_manager_v1::WpFractionalScaleManagerV1, ()> for WlState {
        fn event(_: &mut Self, _: &wp_fractional_scale_manager_v1::WpFractionalScaleManagerV1, _: wp_fractional_scale_manager_v1::Event, _: &(), _: &Connection, _: &QueueHandle<Self>) {}
    }
    impl Dispatch<wp_fractional_scale_v1::WpFractionalScaleV1, ()> for WlState {
        fn event(
            state: &mut Self,
            _: &wp_fractional_scale_v1::WpFractionalScaleV1,
            event: wp_fractional_scale_v1::Event,
            _: &(),
            _: &Connection,
            _: &QueueHandle<Self>,
        ) {
            if let wp_fractional_scale_v1::Event::PreferredScale { scale } = event {
                if (60..=480).contains(&scale) {
                    state.frac_scale_120 = Some(scale);
                }
            }
        }
    }
    impl Dispatch<wl_output::WlOutput, ()> for WlState {
        fn event(
            state: &mut Self,
            _: &wl_output::WlOutput,
            event: wl_output::Event,
            _: &(),
            _: &Connection,
            _: &QueueHandle<Self>,
        ) {
            match event {
                wl_output::Event::Mode {
                    flags: WEnum::Value(f),
                    refresh,
                    ..
                } => {
                    if f.contains(wl_output::Mode::Current) && refresh > 0 {
                        let hz = ((refresh as f32) / 1000.0).round() as u32;
                        if (30..=500).contains(&hz) {
                            state.output_hz = state.output_hz.max(hz);
                        }
                    }
                }
                wl_output::Event::Scale { factor } if factor >= 1 => {
                    state.int_scale = state.int_scale.max(factor.min(4));
                }
                _ => {}
            }
        }
    }
    impl Dispatch<wl_seat::WlSeat, ()> for WlState {
        fn event(
            state: &mut Self,
            seat: &wl_seat::WlSeat,
            event: wl_seat::Event,
            _: &(),
            _: &Connection,
            qh: &QueueHandle<Self>,
        ) {
            if let wl_seat::Event::Capabilities {
                capabilities: WEnum::Value(caps),
            } = event
            {
                if caps.contains(wl_seat::Capability::Pointer) && state.pointer.is_none() {
                    state.pointer = Some(seat.get_pointer(qh, ()));
                }
                if caps.contains(wl_seat::Capability::Keyboard) && state.keyboard.is_none() {
                    state.keyboard = Some(seat.get_keyboard(qh, ()));
                }
            }
        }
    }
    impl Dispatch<wl_pointer::WlPointer, ()> for WlState {
        fn event(
            state: &mut Self,
            _: &wl_pointer::WlPointer,
            event: wl_pointer::Event,
            _: &(),
            _: &Connection,
            _: &QueueHandle<Self>,
        ) {
            match event {
                wl_pointer::Event::Enter {
                    surface_x,
                    surface_y,
                    ..
                } => {
                    state.pointer_x = surface_x as f32;
                    state.pointer_y = surface_y as f32;
                    state.pointer_inside = true;
                    state.scroll_accum_y = 0.0;
                    state.pending_events.push(WlInputEvent::Enter);
                    state
                        .pending_events
                        .push(WlInputEvent::Motion(state.pointer_x, state.pointer_y));
                }
                wl_pointer::Event::Leave { .. } => {
                    state.pointer_inside = false;
                    state.scroll_accum_y = 0.0;
                    state.pending_events.push(WlInputEvent::Leave);
                }
                wl_pointer::Event::Motion {
                    surface_x,
                    surface_y,
                    ..
                } => {
                    state.pointer_x = surface_x as f32;
                    state.pointer_y = surface_y as f32;
                    state
                        .pending_events
                        .push(WlInputEvent::Motion(state.pointer_x, state.pointer_y));
                }
                wl_pointer::Event::Button {
                    button,
                    state: WEnum::Value(s),
                    ..
                } => match s {
                    wl_pointer::ButtonState::Pressed => {
                        state.pending_events.push(WlInputEvent::ButtonDown(
                            button,
                            state.pointer_x,
                            state.pointer_y,
                        ));
                    }
                    wl_pointer::ButtonState::Released => {
                        state.pending_events.push(WlInputEvent::ButtonUp(
                            button,
                            state.pointer_x,
                            state.pointer_y,
                        ));
                    }
                    _ => {}
                },
                wl_pointer::Event::Axis {
                    axis: WEnum::Value(wl_pointer::Axis::VerticalScroll),
                    value,
                    ..
                } => {
                    state.scroll_accum_y += value;
                    const STEP: f64 = 10.0;
                    while state.scroll_accum_y <= -STEP {
                        state.scroll_accum_y += STEP;
                        state.pending_events.push(WlInputEvent::Scroll(120));
                    }
                    while state.scroll_accum_y >= STEP {
                        state.scroll_accum_y -= STEP;
                        state.pending_events.push(WlInputEvent::Scroll(-120));
                    }
                }
                wl_pointer::Event::AxisStop { .. } => {
                    state.scroll_accum_y = 0.0;
                }
                _ => {}
            }
        }
    }
    impl Dispatch<wl_keyboard::WlKeyboard, ()> for WlState {
        fn event(
            state: &mut Self,
            _: &wl_keyboard::WlKeyboard,
            event: wl_keyboard::Event,
            _: &(),
            _: &Connection,
            _: &QueueHandle<Self>,
        ) {
            match event {
                wl_keyboard::Event::Modifiers { mods_depressed, .. } => {
                    state.shift_held = (mods_depressed & 1) != 0;
                    let ctrl = (mods_depressed & 4) != 0;
                    if ctrl != state.ctrl_held {
                        state.ctrl_held = ctrl;
                        state.pending_events.push(WlInputEvent::CtrlChanged);
                    }
                }
                wl_keyboard::Event::Key {
                    key,
                    state: WEnum::Value(wl_keyboard::KeyState::Pressed),
                    ..
                } => {
                    if let Some(ch) = evdev_to_char(key, state.shift_held) {
                        state.pending_events.push(WlInputEvent::KeyChar(ch));
                    }
                }
                _ => {}
            }
        }
    }

    fn apply_layer_anchor(
        ls: &zwlr_layer_surface_v1::ZwlrLayerSurfaceV1,
        cfg: &config::AppConfig,
    ) {
        let top_m = if cfg.island_shape == "notch" { 0 } else { 4 };
        let (anchor, top, right, bottom, left) = match cfg.dock_position.as_str() {
            "top-left" => (Anchor::Top | Anchor::Left, top_m, 0, 0, 8),
            "top-right" => (Anchor::Top | Anchor::Right, top_m, 8, 0, 0),
            "taskbar-left" => (Anchor::Bottom | Anchor::Left, 0, 0, 8, 8),
            _ => (Anchor::Top, top_m, 0, 0, 0),
        };
        ls.set_anchor(anchor);
        ls.set_margin(top, right, bottom, left);
    }

    fn add_rounded_blur_rects(region: &wl_region::WlRegion, cap: RectF, rad: f32, notch: bool) {
        let r = rad.min(cap.w * 0.5).min(cap.h * 0.5).max(0.0);
        if r < 4.0 {
            region.add(
                cap.x.round().max(0.0) as i32,
                cap.y.round().max(0.0) as i32,
                cap.w.round() as i32,
                cap.h.round() as i32,
            );
            return;
        }
        let bands = 5i32;
        let step = (r / bands as f32).max(1.0);
        for i in 0..bands {
            let y_top = cap.y + i as f32 * step;
            let y_next = cap.y + ((i + 1) as f32 * step).min(r);
            let dy = r - ((y_top + y_next) * 0.5 - cap.y);
            let dx = (r - (r * r - dy * dy).max(0.0).sqrt()).ceil();
            let bw = (cap.w - 2.0 * dx).floor().max(1.0) as i32;
            let bh = (y_next - y_top).ceil().max(1.0) as i32;
            if !notch {
                region.add((cap.x + dx).round().max(0.0) as i32, y_top.floor().max(0.0) as i32, bw, bh);
            }
            let y_bot = cap.y + cap.h - ((i + 1) as f32 * step).min(r);
            region.add((cap.x + dx).round().max(0.0) as i32, y_bot.floor().max(0.0) as i32, bw, bh);
        }
        let mid_top = if notch { cap.y } else { cap.y + r };
        let mid_h = (cap.y + cap.h - r - mid_top).ceil();
        if mid_h >= 1.0 {
            region.add(
                cap.x.round().max(0.0) as i32,
                mid_top.floor().max(0.0) as i32,
                cap.w.round() as i32,
                mid_h as i32,
            );
        }
    }

    #[allow(clippy::too_many_arguments)]
    fn update_input_and_blur_regions(
        compositor: &wl_compositor::WlCompositor,
        surface: &wl_surface::WlSurface,
        kde_blur: Option<&org_kde_kwin_blur::OrgKdeKwinBlur>,
        qh: &QueueHandle<WlState>,
        cap: RectF,
        hit_cap: RectF,
        rad: f32,
        visible: bool,
        input_enabled: bool,
        notch: bool,
    ) {
        let input_region = compositor.create_region(qh, ());
        if visible && input_enabled && hit_cap.w > 2.0 && hit_cap.h > 2.0 {
            input_region.add(
                (hit_cap.x - 2.0).floor().max(0.0) as i32,
                (hit_cap.y - 2.0).floor().max(0.0) as i32,
                (hit_cap.w + 4.0).ceil() as i32,
                (hit_cap.h + 4.0).ceil() as i32,
            );
        }
        surface.set_input_region(Some(&input_region));
        input_region.destroy();

        if let Some(blur) = kde_blur {
            let blur_region = compositor.create_region(qh, ());
            if visible && cap.w > 2.0 && cap.h > 2.0 {
                add_rounded_blur_rects(&blur_region, cap, rad, notch);
            }
            blur.set_region(Some(&blur_region));
            blur.commit();
            blur_region.destroy();
        }
    }

    fn effective_scale_120(wl: &WlState, has_viewport: bool) -> u32 {
        if has_viewport {
            if let Some(s) = wl.frac_scale_120 {
                return s.clamp(60, 480);
            }
        }
        (wl.int_scale.clamp(1, 4) as u32) * 120
    }

    fn phys_dims(scale_120: u32) -> (u32, u32, f32) {
        let scale = scale_120 as f32 / 120.0;
        let pw = (CANVAS_W * scale).round().max(1.0) as u32;
        let ph = (CANVAS_H * scale).round().max(1.0) as u32;
        (pw, ph, 96.0 * scale)
    }

    pub fn run_wayland() -> Result<(), String> {
        let conn = Connection::connect_to_env().map_err(|e| e.to_string())?;
        let mut queue = conn.new_event_queue();
        let qh = queue.handle();
        let _registry = conn.display().get_registry(&qh, ());

        let mut wl = WlState {
            compositor: None,
            shm: None,
            layer_shell: None,
            kde_blur_mgr: None,
            viewporter: None,
            frac_scale_mgr: None,
            seat: None,
            pointer: None,
            keyboard: None,
            surface: None,
            layer_surface: None,
            kde_blur: None,
            configured: false,
            closed: false,
            output_hz: 60,
            int_scale: 1,
            frac_scale_120: None,
            slot_in_use: [false, false],
            frame_pending: false,
            shift_held: false,
            ctrl_held: false,
            scroll_accum_y: 0.0,
            pointer_x: 0.0,
            pointer_y: 0.0,
            pointer_inside: false,
            pending_events: Vec::new(),
        };

        queue.roundtrip(&mut wl).map_err(|e| e.to_string())?;
        queue.roundtrip(&mut wl).map_err(|e| e.to_string())?;

        let compositor = wl
            .compositor
            .clone()
            .ok_or_else(|| "missing wl_compositor".to_string())?;
        let shm = wl.shm.clone().ok_or_else(|| "missing wl_shm".to_string())?;
        let layer_shell = wl
            .layer_shell
            .clone()
            .ok_or_else(|| "compositor does not expose zwlr_layer_shell_v1".to_string())?;

        let wake = WakePipe::new()?;
        let mut core = CoreRuntime::new(wake.write_raw(), wl.output_hz);

        let surface = compositor.create_surface(&qh, ());
        let viewport = wl
            .viewporter
            .as_ref()
            .map(|vp| vp.get_viewport(&surface, &qh, ()));
        let frac_scale = if viewport.is_some() {
            wl.frac_scale_mgr
                .as_ref()
                .map(|fm| fm.get_fractional_scale(&surface, &qh, ()))
        } else {
            None
        };
        if let Some(ref vp) = viewport {
            vp.set_destination(CANVAS_W as i32, CANVAS_H as i32);
        }

        let ls = layer_shell.get_layer_surface(
            &surface,
            None,
            Layer::Overlay,
            "rustamic".to_string(),
            &qh,
            (),
        );
        ls.set_size(CANVAS_W as u32, CANVAS_H as u32);
        ls.set_exclusive_zone(-1);
        ls.set_keyboard_interactivity(KeyboardInteractivity::None);
        apply_layer_anchor(&ls, &core.ui.config);

        let kde_blur = wl
            .kde_blur_mgr
            .as_ref()
            .map(|mgr| mgr.create(&surface, &qh, ()));

        surface.commit();
        wl.surface = Some(surface.clone());
        wl.layer_surface = Some(ls.clone());
        wl.kde_blur = kde_blur.clone();

        while !wl.configured && !wl.closed {
            queue.blocking_dispatch(&mut wl).map_err(|e| e.to_string())?;
        }
        if wl.closed {
            return Ok(());
        }
        let _ = queue.roundtrip(&mut wl);

        let has_vp = viewport.is_some();
        let mut cur_scale_120 = effective_scale_120(&wl, has_vp);
        let (mut phys_w, mut phys_h, mut cur_dpi) = phys_dims(cur_scale_120);
        let mut renderer = NativeRenderer::new(phys_w, phys_h, cur_dpi)?;
        let full_rect = DirtyRect {
            x: 0,
            y: 0,
            w: phys_w,
            h: phys_h,
        };
        let mut shm_slots: [Option<ShmBuffer>; 2] = [
            Some(ShmBuffer::new(&shm, &qh, phys_w, phys_h, 0)?),
            None,
        ];
        let mut slot_dirty: [DirtyRect; 2] = [full_rect, full_rect];
        let mut last_frame = Instant::now();
        let mut frame_requested_at = Instant::now();
        let mut last_cap = RectF {
            x: 0.0,
            y: 0.0,
            w: 0.0,
            h: 0.0,
        };
        let mut was_visible = true;
        let mut was_input_enabled = true;
        let mut was_notch = core.ui.is_notch_mode();
        let mut last_buffer_scale = 1i32;
        let mut btn_drag_armed = false;

        loop {
            if QUIT_SIGNAL.load(Ordering::Relaxed) || core.should_quit || wl.closed {
                break;
            }
            wake.drain();
            let _ = queue.dispatch_pending(&mut wl);

            let want_scale_120 = effective_scale_120(&wl, has_vp);
            if want_scale_120 != cur_scale_120 {
                cur_scale_120 = want_scale_120;
                let (nw, nh, ndpi) = phys_dims(cur_scale_120);
                phys_w = nw;
                phys_h = nh;
                cur_dpi = ndpi;
                renderer.resize(phys_w, phys_h, cur_dpi);
                shm_slots[0] = ShmBuffer::new(&shm, &qh, phys_w, phys_h, 0).ok();
                shm_slots[1] = None;
                wl.slot_in_use = [false, false];
                let fr = DirtyRect {
                    x: 0,
                    y: 0,
                    w: phys_w,
                    h: phys_h,
                };
                slot_dirty = [fr, fr];
                core.ui.dirty = true;
            }

            let input_evs = std::mem::take(&mut wl.pending_events);
            for ev in input_evs {
                match ev {
                    WlInputEvent::Enter => core.ui.on_hover_enter(),
                    WlInputEvent::Leave => {
                        btn_drag_armed = false;
                        core.ui.on_hover_leave();
                    }
                    WlInputEvent::Motion(x, y) => {
                        let eff = core.ui.on_mouse_move(x, y);
                        core.apply_effects(eff, &mut renderer);
                    }
                    WlInputEvent::ButtonDown(btn, x, y) => {
                        if btn == 272 {
                            let (eff, can_drag) = core.ui.on_mouse_down(x, y);
                            core.apply_effects(eff, &mut renderer);
                            btn_drag_armed = can_drag;
                        } else if btn == 274 {
                            core.media_ctrl.send(MediaCommand::TogglePlay);
                        }
                    }
                    WlInputEvent::ButtonUp(btn, x, y) => {
                        if btn == 272 {
                            if btn_drag_armed {
                                btn_drag_armed = false;
                                core.handle_capsule_click(x, y);
                            } else {
                                let eff = core.ui.on_mouse_up(x);
                                core.apply_effects(eff, &mut renderer);
                            }
                        }
                    }
                    WlInputEvent::Scroll(delta) => {
                        let eff = core.ui.on_wheel(delta);
                        core.apply_effects(eff, &mut renderer);
                    }
                    WlInputEvent::KeyChar(ch) => {
                        let eff = core.ui.on_char(ch);
                        core.apply_effects(eff, &mut renderer);
                    }
                    WlInputEvent::CtrlChanged => {}
                }
            }
            let pass_through = core.ui.config.ctrl_click_through
                && wl.ctrl_held
                && wl.pointer_inside
                && !core.ui.show_studio();
            if core.ui.ctrl_passthrough != pass_through {
                core.ui.ctrl_passthrough = pass_through;
                core.ui.dirty = true;
            }

            if core.reposition_requested {
                core.reposition_requested = false;
                apply_layer_anchor(&ls, &core.ui.config);
                surface.commit();
            }
            if let Some(focusable) = core.focusable_requested.take() {
                ls.set_keyboard_interactivity(if focusable {
                    KeyboardInteractivity::OnDemand
                } else {
                    KeyboardInteractivity::None
                });
                surface.commit();
            }

            core.drain_events();

            // Pace continuous animations cleanly to compositor VSync via wl_surface::frame
            let wait_for_vsync = wl.frame_pending
                && !core.ui.dirty
                && core.ui.is_animating()
                && frame_requested_at.elapsed() < Duration::from_millis(50);

            let (rendered, mut timeout_ms) = if wait_for_vsync {
                (false, 25)
            } else {
                core.step(&mut renderer, &mut last_frame)
            };

            if core.idle_trim_triggered {
                core.idle_trim_triggered = false;
                if !wl.slot_in_use[1] && shm_slots[1].is_some() {
                    shm_slots[1] = None;
                    slot_dirty[1] = DirtyRect {
                        x: 0,
                        y: 0,
                        w: phys_w,
                        h: phys_h,
                    };
                    perf::trim_process_working_set();
                }
            }

            let cap = core.ui.capsule_rect;
            let input_enabled = !core.ui.ctrl_passthrough;
            let cur_notch = core.ui.is_notch_mode();
            let cap_changed = was_visible != core.visible
                || was_input_enabled != input_enabled
                || was_notch != cur_notch
                || (cap.x - last_cap.x).abs() > 0.5
                || (cap.y - last_cap.y).abs() > 0.5
                || (cap.w - last_cap.w).abs() > 0.5
                || (cap.h - last_cap.h).abs() > 0.5;

            if rendered || cap_changed {
                if !core.visible {
                    renderer.begin_frame("crisp");
                }
                let dirty = renderer.take_present_dirty();
                slot_dirty[0] = slot_dirty[0].union(dirty);
                slot_dirty[1] = slot_dirty[1].union(dirty);

                let slot_opt = if !wl.slot_in_use[0] {
                    Some(0)
                } else if !wl.slot_in_use[1] {
                    if shm_slots[1].is_none() {
                        if let Ok(nb) = ShmBuffer::new(&shm, &qh, phys_w, phys_h, 1) {
                            shm_slots[1] = Some(nb);
                            slot_dirty[1] = DirtyRect {
                                x: 0,
                                y: 0,
                                w: phys_w,
                                h: phys_h,
                            };
                        }
                    }
                    shm_slots[1].as_ref().map(|_| 1)
                } else {
                    None
                };

                if let Some(slot_idx) = slot_opt {
                    if let Some(ref mut buf) = shm_slots[slot_idx] {
                        let copy_rect = slot_dirty[slot_idx];
                        renderer.swizzle_rect_to_bgra(buf.as_mut_slice(), copy_rect);
                        slot_dirty[slot_idx] = DirtyRect {
                            x: 0,
                            y: 0,
                            w: 0,
                            h: 0,
                        };
                        if !has_vp {
                            let iscale = (cur_scale_120 / 120).clamp(1, 4) as i32;
                            if iscale != last_buffer_scale {
                                surface.set_buffer_scale(iscale);
                                last_buffer_scale = iscale;
                            }
                        }
                        wl.slot_in_use[slot_idx] = true;
                        surface.attach(Some(&buf.wl_buf), 0, 0);
                        let dmg = if dirty.is_empty() { copy_rect } else { dirty };
                        if !dmg.is_empty() {
                            surface.damage_buffer(
                                dmg.x as i32,
                                dmg.y as i32,
                                dmg.w as i32,
                                dmg.h as i32,
                            );
                        }
                        if cap_changed {
                            update_input_and_blur_regions(
                                &compositor,
                                &surface,
                                kde_blur.as_ref(),
                                &qh,
                                cap,
                                core.ui.hover_hit_rect(),
                                core.ui.cur_r,
                                core.visible,
                                input_enabled,
                                cur_notch,
                            );
                            last_cap = cap;
                            was_visible = core.visible;
                            was_input_enabled = input_enabled;
                            was_notch = cur_notch;
                        }
                        if core.ui.is_animating() && !wl.frame_pending {
                            let _ = surface.frame(&qh, ());
                            wl.frame_pending = true;
                            frame_requested_at = Instant::now();
                        }
                        surface.commit();
                    }
                } else {
                    core.ui.dirty = true;
                    timeout_ms = timeout_ms.min(8);
                }
            } else if core.ui.is_animating() && wl.frame_pending {
                timeout_ms = timeout_ms.min(25);
            }

            let _ = conn.flush();
            if let Some(guard) = queue.prepare_read() {
                let wl_fd = guard.connection_fd().as_raw_fd();
                let mut fds = [
                    libc::pollfd {
                        fd: wl_fd,
                        events: libc::POLLIN,
                        revents: 0,
                    },
                    libc::pollfd {
                        fd: wake.read_raw(),
                        events: libc::POLLIN,
                        revents: 0,
                    },
                ];
                let ready = unsafe { libc::poll(fds.as_mut_ptr(), 2, timeout_ms) };
                if ready > 0 && (fds[0].revents & libc::POLLIN) != 0 {
                    let _ = guard.read();
                } else {
                    drop(guard);
                }
            }
        }

        if let Some(fs) = frac_scale {
            fs.destroy();
        }
        if let Some(vp) = viewport {
            vp.destroy();
        }
        if let Some(b) = kde_blur {
            b.release();
        }
        ls.destroy();
        surface.destroy();
        let _ = conn.flush();
        Ok(())
    }
}

// =========================================================================
// Backend 2: Native X11 / XWayland Fallback (`x11rb`)
// =========================================================================
mod x11_backend {
    use super::*;
    use x11rb::connection::Connection as X11Connection;
    use x11rb::protocol::randr::ConnectionExt as RandrExt;
    use x11rb::protocol::shape::{self, ConnectionExt as ShapeExt};
    use x11rb::protocol::xproto::{
        AtomEnum, ColormapAlloc, ConfigureWindowAux, ConnectionExt, CreateGCAux, CreateWindowAux,
        EventMask, ImageFormat, PropMode, Rectangle, VisualClass, WindowClass,
    };
    use x11rb::protocol::Event;
    use x11rb::rust_connection::RustConnection;
    use x11rb::wrapper::ConnectionExt as WrapperExt;

    fn intern(conn: &RustConnection, name: &str) -> u32 {
        conn.intern_atom(false, name.as_bytes())
            .ok()
            .and_then(|c| c.reply().ok())
            .map(|r| r.atom)
            .unwrap_or(0)
    }

    fn find_argb_visual(screen: &x11rb::protocol::xproto::Screen) -> Option<(u8, u32)> {
        for depth in &screen.allowed_depths {
            if depth.depth == 32 {
                for vis in &depth.visuals {
                    if vis.class == VisualClass::TRUE_COLOR {
                        return Some((32, vis.visual_id));
                    }
                }
            }
        }
        None
    }

    fn detect_primary_monitor(
        conn: &RustConnection,
        root: u32,
        fallback_w: i32,
        fallback_h: i32,
    ) -> (i32, i32, i32, i32, u32) {
        let mut hz = 60u32;
        if let Ok(res_cookie) = conn.randr_get_screen_resources_current(root) {
            if let Ok(res) = res_cookie.reply() {
                if let Ok(out_cookie) = conn.randr_get_output_primary(root) {
                    if let Ok(primary) = out_cookie.reply() {
                        if let Ok(oi) =
                            conn.randr_get_output_info(primary.output, res.config_timestamp)
                        {
                            if let Ok(info) = oi.reply() {
                                if info.crtc != 0 {
                                    if let Ok(cc) =
                                        conn.randr_get_crtc_info(info.crtc, res.config_timestamp)
                                    {
                                        if let Ok(crtc) = cc.reply() {
                                            if let Some(mode) =
                                                res.modes.iter().find(|m| m.id == crtc.mode)
                                            {
                                                let denom =
                                                    (mode.htotal as u64) * (mode.vtotal as u64);
                                                if let Some(computed) =
                                                    (mode.dot_clock as u64 + denom / 2)
                                                        .checked_div(denom)
                                                {
                                                    let computed = computed as u32;
                                                    if (30..=500).contains(&computed) {
                                                        hz = computed;
                                                    }
                                                }
                                            }
                                            if crtc.width > 0 && crtc.height > 0 {
                                                return (
                                                    crtc.x as i32,
                                                    crtc.y as i32,
                                                    crtc.width as i32,
                                                    crtc.height as i32,
                                                    hz,
                                                );
                                            }
                                        }
                                    }
                                }
                            }
                        }
                    }
                }
            }
        }
        (0, 0, fallback_w.max(800), fallback_h.max(600), hz)
    }

    fn compute_x11_pos(
        cfg: &config::AppConfig,
        mon: (i32, i32, i32, i32),
        w: i32,
        h: i32,
    ) -> (i32, i32) {
        let (mx, my, mw, mh) = mon;
        let (x, y) = match cfg.dock_position.as_str() {
            "top-left" => (mx, my),
            "top-right" => (mx + mw - w, my),
            "taskbar-left" => (mx, my + mh - h - 8),
            "custom" if cfg.custom_screen_x.is_some() && cfg.custom_screen_y.is_some() => (
                cfg.custom_screen_x.unwrap_or(mx + (mw - w) / 2),
                cfg.custom_screen_y.unwrap_or(my),
            ),
            _ => (mx + (mw - w) / 2, my),
        };
        let cx = if mw >= w { x.clamp(mx, mx + mw - w) } else { mx };
        let cy = if mh >= h { y.clamp(my, my + mh - h) } else { my };
        (cx, cy)
    }

    fn update_xshape_input(conn: &RustConnection, win: u32, cap: RectF, visible: bool) {
        let rects = if visible && cap.w > 2.0 && cap.h > 2.0 {
            vec![Rectangle {
                x: (cap.x - 2.0).floor().max(0.0) as i16,
                y: (cap.y - 2.0).floor().max(0.0) as i16,
                width: (cap.w + 4.0).ceil() as u16,
                height: (cap.h + 4.0).ceil() as u16,
            }]
        } else {
            Vec::new()
        };
        let _ = conn.shape_rectangles(
            shape::SO::SET,
            shape::SK::INPUT,
            x11rb::protocol::xproto::ClipOrdering::UNSORTED,
            win,
            0,
            0,
            &rects,
        );
    }

    pub fn run_x11() -> Result<(), String> {
        let (conn, screen_num) = RustConnection::connect(None).map_err(|e| e.to_string())?;
        let screen = &conn.setup().roots[screen_num];
        let root = screen.root;
        let (depth, visual_id) =
            find_argb_visual(screen).unwrap_or((screen.root_depth, screen.root_visual));

        let mon = detect_primary_monitor(
            &conn,
            root,
            screen.width_in_pixels as i32,
            screen.height_in_pixels as i32,
        );
        let mon_rect = (mon.0, mon.1, mon.2, mon.3);
        let mon_hz = mon.4;

        let wake = WakePipe::new()?;
        let mut core = CoreRuntime::new(wake.write_raw(), mon_hz);

        let win_w = CANVAS_W as u16;
        let win_h = CANVAS_H as u16;
        let (mut win_x, mut win_y) =
            compute_x11_pos(&core.ui.config, mon_rect, win_w as i32, win_h as i32);

        let colormap = conn.generate_id().map_err(|e| e.to_string())?;
        conn.create_colormap(ColormapAlloc::NONE, colormap, root, visual_id)
            .map_err(|e| e.to_string())?;

        let win = conn.generate_id().map_err(|e| e.to_string())?;
        let values = CreateWindowAux::new()
            .background_pixel(0)
            .border_pixel(0)
            .colormap(colormap)
            .override_redirect(0)
            .event_mask(
                EventMask::EXPOSURE
                    | EventMask::POINTER_MOTION
                    | EventMask::ENTER_WINDOW
                    | EventMask::LEAVE_WINDOW
                    | EventMask::BUTTON_PRESS
                    | EventMask::BUTTON_RELEASE
                    | EventMask::KEY_PRESS,
            );
        conn.create_window(
            depth,
            win,
            root,
            win_x as i16,
            win_y as i16,
            win_w,
            win_h,
            0,
            WindowClass::INPUT_OUTPUT,
            visual_id,
            &values,
        )
        .map_err(|e| e.to_string())?;

        let wm_type = intern(&conn, "_NET_WM_WINDOW_TYPE");
        let wm_type_dock = intern(&conn, "_NET_WM_WINDOW_TYPE_DOCK");
        let wm_state = intern(&conn, "_NET_WM_STATE");
        let state_above = intern(&conn, "_NET_WM_STATE_ABOVE");
        let state_sticky = intern(&conn, "_NET_WM_STATE_STICKY");
        let state_skip_tb = intern(&conn, "_NET_WM_STATE_SKIP_TASKBAR");
        let state_skip_pg = intern(&conn, "_NET_WM_STATE_SKIP_PAGER");
        let _ = conn.change_property32(
            PropMode::REPLACE,
            win,
            wm_type,
            AtomEnum::ATOM,
            &[wm_type_dock],
        );
        let _ = conn.change_property32(
            PropMode::REPLACE,
            win,
            wm_state,
            AtomEnum::ATOM,
            &[state_above, state_sticky, state_skip_tb, state_skip_pg],
        );
        let _ = conn.change_property8(
            PropMode::REPLACE,
            win,
            AtomEnum::WM_NAME,
            AtomEnum::STRING,
            b"Rustamic",
        );

        let gc = conn.generate_id().map_err(|e| e.to_string())?;
        conn.create_gc(gc, win, &CreateGCAux::new())
            .map_err(|e| e.to_string())?;

        let mut renderer = NativeRenderer::new(win_w as u32, win_h as u32, 96.0)?;
        let mut strip_buf: Vec<u8> = Vec::new();
        core.ui.render(&mut renderer);
        update_xshape_input(&conn, win, core.ui.capsule_rect, true);
        conn.map_window(win).map_err(|e| e.to_string())?;
        let _ = conn.configure_window(win, &ConfigureWindowAux::new().x(win_x).y(win_y));
        let _ = conn.flush();

        let mut last_frame = Instant::now();
        let mut last_cap = core.ui.capsule_rect;
        let mut was_visible = true;
        let mut was_input_enabled = true;
        let mut drag_armed = false;
        let mut drag_active = false;
        let mut drag_start_root = (0i32, 0i32);
        let mut drag_start_win = (win_x, win_y);

        loop {
            if QUIT_SIGNAL.load(Ordering::Relaxed) || core.should_quit {
                break;
            }
            wake.drain();

            while let Ok(Some(ev)) = conn.poll_for_event() {
                match ev {
                    Event::Expose(_) => core.ui.dirty = true,
                    Event::EnterNotify(_) => core.ui.on_hover_enter(),
                    Event::LeaveNotify(_) => {
                        if !drag_active {
                            core.ui.on_hover_leave();
                        }
                    }
                    Event::MotionNotify(m) => {
                        let ctrl_held = (m.state.bits() & 4) != 0;
                        let pass = core.ui.config.ctrl_click_through
                            && ctrl_held
                            && !core.ui.show_studio();
                        if core.ui.ctrl_passthrough != pass {
                            core.ui.ctrl_passthrough = pass;
                            core.ui.dirty = true;
                        }
                        if drag_armed {
                            let dx = m.root_x as i32 - drag_start_root.0;
                            let dy = m.root_y as i32 - drag_start_root.1;
                            if !drag_active
                                && !core.ui.config.lock_position
                                && (dx.abs() + dy.abs() > 5)
                            {
                                drag_active = true;
                                core.ui.hover_open_at = None;
                            }
                            if drag_active {
                                win_x = drag_start_win.0 + dx;
                                win_y = drag_start_win.1 + dy;
                                let _ = conn.configure_window(
                                    win,
                                    &ConfigureWindowAux::new().x(win_x).y(win_y),
                                );
                                continue;
                            }
                        }
                        let eff = core.ui.on_mouse_move(m.event_x as f32, m.event_y as f32);
                        core.apply_effects(eff, &mut renderer);
                    }
                    Event::ButtonPress(b) => match b.detail {
                        1 => {
                            let (eff, can_drag) =
                                core.ui.on_mouse_down(b.event_x as f32, b.event_y as f32);
                            core.apply_effects(eff, &mut renderer);
                            if can_drag {
                                drag_armed = true;
                                drag_active = false;
                                drag_start_root = (b.root_x as i32, b.root_y as i32);
                                drag_start_win = (win_x, win_y);
                            }
                        }
                        2 => core.media_ctrl.send(MediaCommand::TogglePlay),
                        4 => {
                            let eff = core.ui.on_wheel(120);
                            core.apply_effects(eff, &mut renderer);
                        }
                        5 => {
                            let eff = core.ui.on_wheel(-120);
                            core.apply_effects(eff, &mut renderer);
                        }
                        _ => {}
                    },
                    Event::ButtonRelease(b) if b.detail == 1 => {
                        if drag_armed {
                            let was_drag = drag_active;
                            drag_armed = false;
                            drag_active = false;
                            if was_drag {
                                core.ui.config.dock_position = "custom".to_string();
                                core.ui.config.custom_screen_x = Some(win_x);
                                core.ui.config.custom_screen_y = Some(win_y);
                                let _ = config::save_config(&core.ui.config);
                            } else {
                                core.handle_capsule_click(b.event_x as f32, b.event_y as f32);
                            }
                        } else {
                            let eff = core.ui.on_mouse_up(b.event_x as f32);
                            core.apply_effects(eff, &mut renderer);
                        }
                    }
                    Event::KeyPress(k) => {
                        let evdev = (k.detail as u32).saturating_sub(8);
                        let shift = (k.state.bits() & 1) != 0;
                        if let Some(ch) = evdev_to_char(evdev, shift) {
                            let eff = core.ui.on_char(ch);
                            core.apply_effects(eff, &mut renderer);
                        }
                    }
                    _ => {}
                }
            }

            if core.reposition_requested {
                core.reposition_requested = false;
                let (nx, ny) =
                    compute_x11_pos(&core.ui.config, mon_rect, win_w as i32, win_h as i32);
                win_x = nx;
                win_y = ny;
                let _ = conn.configure_window(win, &ConfigureWindowAux::new().x(win_x).y(win_y));
            }

            if core.ui.ctrl_passthrough {
                if let Ok(cookie) = conn.query_pointer(root) {
                    if let Ok(rep) = cookie.reply() {
                        let ctrl_held = (rep.mask.bits() & 4) != 0;
                        if !ctrl_held || !core.ui.config.ctrl_click_through || core.ui.show_studio() {
                            core.ui.ctrl_passthrough = false;
                            core.ui.dirty = true;
                        }
                    }
                }
            }

            let (rendered, mut timeout_ms) = core.step(&mut renderer, &mut last_frame);
            if core.ui.ctrl_passthrough {
                timeout_ms = if timeout_ms < 0 { 50 } else { timeout_ms.min(50) };
            }
            if core.idle_trim_triggered {
                core.idle_trim_triggered = false;
                strip_buf.clear();
                strip_buf.shrink_to_fit();
            }

            let cap = core.ui.capsule_rect;
            let input_enabled = !core.ui.ctrl_passthrough;
            let cap_changed = was_visible != core.visible
                || was_input_enabled != input_enabled
                || (cap.x - last_cap.x).abs() > 0.5
                || (cap.y - last_cap.y).abs() > 0.5
                || (cap.w - last_cap.w).abs() > 0.5
                || (cap.h - last_cap.h).abs() > 0.5;

            if rendered || cap_changed {
                if !core.visible {
                    renderer.begin_frame("crisp");
                }
                let (_, rh) = renderer.size();
                let dirty = renderer.take_present_dirty();
                let y_start = dirty.y.min(rh);
                let y_end = (dirty.y + dirty.h).min(rh);
                let strip_rows = 64u32;
                let mut y = y_start;
                while y < y_end {
                    let rows = strip_rows.min(y_end - y);
                    let sub = DirtyRect {
                        x: dirty.x,
                        y,
                        w: dirty.w,
                        h: rows,
                    };
                    let (cw, ch) = renderer.swizzle_rect_compact_to_bgra(sub, &mut strip_buf);
                    if cw > 0 && ch > 0 {
                        let _ = conn.put_image(
                            ImageFormat::Z_PIXMAP,
                            win,
                            gc,
                            cw as u16,
                            ch as u16,
                            sub.x as i16,
                            sub.y as i16,
                            0,
                            depth,
                            &strip_buf,
                        );
                    }
                    y += rows;
                }
                if cap_changed {
                    update_xshape_input(
                        &conn,
                        win,
                        core.ui.hover_hit_rect(),
                        core.visible && input_enabled,
                    );
                    last_cap = cap;
                    was_visible = core.visible;
                    was_input_enabled = input_enabled;
                }
                let _ = conn.flush();
            }

            let x_fd = conn.stream().as_raw_fd();
            let mut fds = [
                libc::pollfd {
                    fd: x_fd,
                    events: libc::POLLIN,
                    revents: 0,
                },
                libc::pollfd {
                    fd: wake.read_raw(),
                    events: libc::POLLIN,
                    revents: 0,
                },
            ];
            let _ = unsafe { libc::poll(fds.as_mut_ptr(), 2, timeout_ms) };
        }

        let _ = conn.destroy_window(win);
        let _ = conn.free_gc(gc);
        let _ = conn.free_colormap(colormap);
        let _ = conn.flush();
        Ok(())
    }
}
