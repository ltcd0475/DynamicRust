use crate::audio::{self, AudioDevice, VolumeState};
use crate::config::{self, AppConfig};
use crate::i18n;
use crate::lyrics::{self, LyricsController};
use crate::media::{self, MediaCommand, MediaController};
use crate::notifications::{self, NotifWake, NotificationController};
use crate::perf::{self, PerfState};
use crate::renderer::NativeRenderer;
use crate::system::{self, SystemController};
use crate::tray::{CMD_OPEN_STUDIO, CMD_QUIT, CMD_TOGGLE_VISIBLE};
use crate::ui::{SystemHudKind, UiEffect, UiState, CANVAS_H, CANVAS_W};
use objc2::rc::Retained;
use objc2::runtime::AnyObject;
use objc2::{define_class, msg_send, sel, MainThreadMarker, MainThreadOnly};
use objc2_app_kit::{
    NSApplication, NSApplicationActivationPolicy, NSBackingStoreType, NSColor, NSEvent,
    NSEventModifierFlags, NSMenu, NSMenuItem, NSPanel, NSScreen, NSStatusBar, NSStatusItem,
    NSVariableStatusItemLength, NSView, NSWindowCollectionBehavior, NSWindowSharingType,
    NSWindowStyleMask, NSMainMenuWindowLevel,
};
use objc2_core_foundation::{CFData, CFRetained, CGPoint, CGRect, CGSize};
use objc2_core_graphics::{
    CGBitmapInfo, CGColorRenderingIntent, CGColorSpace, CGDataProvider, CGImage, CGImageAlphaInfo,
};
use objc2_foundation::{NSObject, NSObjectProtocol, NSRunLoop, NSString, NSTimer};
use objc2_quartz_core::{CALayer, CATransaction};
use std::cell::RefCell;
use std::fs::{File, OpenOptions};
use std::os::fd::AsRawFd;
use std::path::PathBuf;
use std::sync::atomic::Ordering;
use std::sync::mpsc::{self, Receiver, Sender};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

enum AppEvent {
    MediaUpdated,
    LyricsUpdated,
    VolumeUpdated(bool),
    AudioDevicesUpdated,
    StatsUpdated,
    NotifUpdated,
    TrayCmd(u32),
}

struct SingleInstanceLock {
    _file: File,
}

impl SingleInstanceLock {
    fn acquire() -> Option<Self> {
        let uid = unsafe { libc::getuid() };
        let path = PathBuf::from(format!("/tmp/rustamic-{uid}.lock"));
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

#[derive(Default)]
struct DragState {
    armed: bool,
    active: bool,
    start_mouse: (f64, f64),
    start_origin: (f64, f64),
}

struct MacApp {
    panel: Retained<RustamicPanel>,
    layer: Retained<CALayer>,
    _status_item: Retained<NSStatusItem>,
    _menu_target: Retained<RustamicMenuTarget>,
    renderer: NativeRenderer,
    ui: UiState,
    perf: PerfState,
    media_ctrl: MediaController,
    lyrics_ctrl: LyricsController,
    notif_ctrl: NotificationController,
    sys_ctrl: SystemController,
    volume_latest: Arc<Mutex<VolumeState>>,
    audio_devices_latest: Arc<Mutex<Vec<AudioDevice>>>,
    audio_devices_seeded: bool,
    color_space: Option<CFRetained<CGColorSpace>>,
    scroll_accum_y: f32,
    ev_rx: Receiver<AppEvent>,
    ev_tx: Sender<AppEvent>,
    visible: bool,
    click_through: bool,
    can_focus_key: bool,
    drag: DragState,
    last_capsule_click: Option<(Instant, (f32, f32), bool)>,
    last_frame: Instant,
    last_clock_minute: u64,
    last_trim_at: Instant,
    last_cursor: Option<(f64, f64)>,
    last_hover_check: Instant,
    scale_factor: f64,
    win_origin: (f64, f64),
}

thread_local! {
    static MAC_APP: RefCell<Option<MacApp>> = const { RefCell::new(None) };
}

fn with_app<R>(f: impl FnOnce(&mut MacApp) -> R) -> Option<R> {
    MAC_APP.with(|cell| {
        if let Ok(mut guard) = cell.try_borrow_mut() {
            guard.as_mut().map(f)
        } else {
            None
        }
    })
}

define_class!(
    #[unsafe(super(NSPanel))]
    #[thread_kind = MainThreadOnly]
    #[name = "RustamicPanel"]
    struct RustamicPanel;

    impl RustamicPanel {
        #[unsafe(method(canBecomeKeyWindow))]
        fn can_become_key_window(&self) -> bool {
            MAC_APP
                .with(|cell| {
                    cell.try_borrow()
                        .ok()
                        .and_then(|g| g.as_ref().map(|a| a.can_focus_key))
                        .unwrap_or(false)
                })
        }

        #[unsafe(method(canBecomeMainWindow))]
        fn can_become_main_window(&self) -> bool {
            false
        }
    }
);

impl RustamicPanel {
    fn new(mtm: MainThreadMarker, frame: CGRect) -> Retained<Self> {
        let style = NSWindowStyleMask::Borderless | NSWindowStyleMask::NonactivatingPanel;
        let alloc = mtm.alloc::<Self>();
        unsafe {
            msg_send![
                alloc,
                initWithContentRect: frame,
                styleMask: style,
                backing: NSBackingStoreType::Buffered,
                defer: false
            ]
        }
    }
}

define_class!(
    #[unsafe(super(NSView))]
    #[thread_kind = MainThreadOnly]
    #[name = "RustamicView"]
    struct RustamicView;

    impl RustamicView {
        #[unsafe(method(acceptsFirstMouse:))]
        fn accepts_first_mouse(&self, _event: Option<&NSEvent>) -> bool {
            true
        }

        #[unsafe(method(mouseDown:))]
        fn mouse_down(&self, event: &NSEvent) {
            let pt = event.locationInWindow();
            let x = pt.x as f32;
            let y = CANVAS_H - pt.y as f32;
            let screen_pt = NSEvent::mouseLocation();
            with_app(|app| {
                let (eff, can_drag) = app.ui.on_mouse_down(x, y);
                app.apply_effects(eff);
                if can_drag {
                    app.drag = DragState {
                        armed: true,
                        active: false,
                        start_mouse: (screen_pt.x, screen_pt.y),
                        start_origin: app.win_origin,
                    };
                }
                app.render_if_needed(true);
            });
        }

        #[unsafe(method(mouseDragged:))]
        fn mouse_dragged(&self, event: &NSEvent) {
            let pt = event.locationInWindow();
            let x = pt.x as f32;
            let y = CANVAS_H - pt.y as f32;
            let screen_pt = NSEvent::mouseLocation();
            with_app(|app| {
                if app.drag.armed {
                    let dx = screen_pt.x - app.drag.start_mouse.0;
                    let dy = screen_pt.y - app.drag.start_mouse.1;
                    if !app.drag.active
                        && !app.ui.config.lock_position
                        && (dx.abs() + dy.abs() > 5.0)
                    {
                        app.drag.active = true;
                        app.ui.hover_open_at = None;
                    }
                    if app.drag.active {
                        let nx = app.drag.start_origin.0 + dx;
                        let ny = app.drag.start_origin.1 + dy;
                        app.win_origin = (nx, ny);
                        let frame = CGRect::new(
                            CGPoint::new(nx, ny),
                            CGSize::new(CANVAS_W as f64, CANVAS_H as f64),
                        );
                        app.panel.setFrame_display(frame, false);
                        return;
                    }
                }
                let eff = app.ui.on_mouse_move(x, y);
                app.apply_effects(eff);
                app.render_if_needed(false);
            });
        }

        #[unsafe(method(mouseUp:))]
        fn mouse_up(&self, event: &NSEvent) {
            let pt = event.locationInWindow();
            let x = pt.x as f32;
            let y = CANVAS_H - pt.y as f32;
            with_app(|app| {
                if app.drag.armed {
                    let was_dragging = app.drag.active;
                    app.drag = DragState::default();
                    if was_dragging {
                        app.last_capsule_click = None;
                        app.finalize_drag_drop();
                    } else {
                        app.handle_capsule_click(x, y);
                    }
                }
                let eff = app.ui.on_mouse_up(x);
                app.apply_effects(eff);
                app.render_if_needed(true);
            });
        }

        #[unsafe(method(mouseMoved:))]
        fn mouse_moved(&self, event: &NSEvent) {
            let pt = event.locationInWindow();
            let x = pt.x as f32;
            let y = CANVAS_H - pt.y as f32;
            with_app(|app| {
                let eff = app.ui.on_mouse_move(x, y);
                app.apply_effects(eff);
                app.render_if_needed(false);
            });
        }

        #[unsafe(method(otherMouseDown:))]
        fn other_mouse_down(&self, _event: &NSEvent) {
            with_app(|app| {
                app.media_ctrl.send(MediaCommand::TogglePlay);
            });
        }

        #[unsafe(method(scrollWheel:))]
        fn scroll_wheel(&self, event: &NSEvent) {
            let dy = event.scrollingDeltaY() as f32;
            if dy.abs() < 0.01 {
                return;
            }
            let precise = event.hasPreciseScrollingDeltas();
            with_app(|app| {
                if precise {
                    app.scroll_accum_y += dy;
                    let step = if app.ui.show_studio() || app.ui.audio_picker_open {
                        8.0
                    } else {
                        26.0
                    };
                    let mut fired = false;
                    while app.scroll_accum_y >= step {
                        app.scroll_accum_y -= step;
                        let eff = app.ui.on_wheel(120);
                        app.apply_effects(eff);
                        fired = true;
                    }
                    while app.scroll_accum_y <= -step {
                        app.scroll_accum_y += step;
                        let eff = app.ui.on_wheel(-120);
                        app.apply_effects(eff);
                        fired = true;
                    }
                    if fired {
                        app.render_if_needed(true);
                    }
                } else {
                    let wheel_units = (dy.clamp(-3.0, 3.0) * 120.0).round() as i32;
                    let eff = app.ui.on_wheel(wheel_units);
                    app.apply_effects(eff);
                    app.render_if_needed(true);
                }
            });
        }

        #[unsafe(method(keyDown:))]
        fn key_down(&self, event: &NSEvent) {
            let key_code = event.keyCode();
            with_app(|app| {
                let eff = match key_code {
                    51 => app.ui.on_char('\x08'), // Backspace
                    36 | 76 => app.ui.on_char('\r'), // Return / Enter
                    53 => app.ui.on_char('\x1b'), // Escape
                    _ => {
                        if let Some(chars) = event.characters() {
                            let s = chars.to_string();
                            let mut out = Vec::new();
                            for ch in s.chars() {
                                out.extend(app.ui.on_char(ch));
                            }
                            out
                        } else {
                            Vec::new()
                        }
                    }
                };
                app.apply_effects(eff);
                app.render_if_needed(true);
            });
        }
    }
);

impl RustamicView {
    fn new(mtm: MainThreadMarker, frame: CGRect) -> Retained<Self> {
        let alloc = mtm.alloc::<Self>();
        unsafe { msg_send![alloc, initWithFrame: frame] }
    }
}

define_class!(
    #[unsafe(super(NSObject))]
    #[thread_kind = MainThreadOnly]
    #[name = "RustamicMenuTarget"]
    struct RustamicMenuTarget;

    unsafe impl NSObjectProtocol for RustamicMenuTarget {}

    impl RustamicMenuTarget {
        #[unsafe(method(toggleVisible:))]
        fn toggle_visible(&self, _sender: Option<&AnyObject>) {
            with_app(|app| {
                let _ = app.ev_tx.send(AppEvent::TrayCmd(CMD_TOGGLE_VISIBLE));
            });
        }

        #[unsafe(method(openStudio:))]
        fn open_studio(&self, _sender: Option<&AnyObject>) {
            with_app(|app| {
                let _ = app.ev_tx.send(AppEvent::TrayCmd(CMD_OPEN_STUDIO));
            });
        }

        #[unsafe(method(quitApp:))]
        fn quit_app(&self, _sender: Option<&AnyObject>) {
            with_app(|app| {
                let _ = app.ev_tx.send(AppEvent::TrayCmd(CMD_QUIT));
            });
        }

        #[unsafe(method(onTimerTick:))]
        fn on_timer_tick(&self, _timer: Option<&NSTimer>) {
            let should_quit = with_app(|app| app.tick_frame()).unwrap_or(false);
            if should_quit {
                if let Some(mtm) = MainThreadMarker::new() {
                    let ns_app = NSApplication::sharedApplication(mtm);
                    ns_app.terminate(None);
                }
            }
        }
    }
);

impl RustamicMenuTarget {
    fn new(mtm: MainThreadMarker) -> Retained<Self> {
        let alloc = mtm.alloc::<Self>();
        unsafe { msg_send![alloc, init] }
    }
}

fn current_unix_minute() -> u64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .unwrap_or_default()
        .as_secs()
        / 60
}

fn screen_geometry(mtm: MainThreadMarker) -> (CGRect, f64) {
    let screens = NSScreen::screens(mtm);
    if let Some(screen) = screens.firstObject().or_else(|| NSScreen::mainScreen(mtm)) {
        return (screen.frame(), screen.backingScaleFactor());
    }
    (
        CGRect::new(CGPoint::new(0.0, 0.0), CGSize::new(1440.0, 900.0)),
        2.0,
    )
}

fn compute_window_origin(cfg: &AppConfig, screen_frame: CGRect) -> ((f64, f64), bool, u8) {
    let sx = screen_frame.origin.x;
    let sy = screen_frame.origin.y;
    let sw = screen_frame.size.width;
    let sh = screen_frame.size.height;
    let cw = CANVAS_W as f64;
    let ch = CANVAS_H as f64;

    match cfg.dock_position.as_str() {
        "taskbar-left" => ((sx, sy + 6.0), true, 0),
        "top-left" => ((sx, sy + sh - ch), false, 0),
        "top-right" => ((sx + sw - cw, sy + sh - ch), false, 2),
        "custom" if cfg.custom_x >= 0 && cfg.custom_y >= 0 => {
            let cx = (cfg.custom_x as f64).clamp(4.0, (sw - 4.0).max(4.0));
            let cy_top = (cfg.custom_y as f64).clamp(4.0, (sh - 4.0).max(4.0));
            let expand_up = cy_top > sh * 0.5;
            let align = if cx < sw * 0.34 {
                0
            } else if cx > sw * 0.66 {
                2
            } else {
                1
            };
            let ox = match align {
                0 => sx + (cx - 12.0),
                2 => sx + (cx - (cw - 12.0)),
                _ => sx + (cx - cw * 0.5),
            }
            .clamp(sx, (sx + sw - cw).max(sx));
            let oy = if expand_up {
                sy + sh - cy_top - 5.0
            } else {
                sy + sh - cy_top - (ch - 12.0)
            }
            .clamp(sy, (sy + sh - ch).max(sy));
            ((ox, oy), expand_up, align)
        }
        _ => ((sx + (sw - cw) * 0.5, sy + sh - ch), false, 1),
    }
}

impl MacApp {
    fn reposition_window(&mut self) {
        let Some(mtm) = MainThreadMarker::new() else {
            return;
        };
        let (screen_frame, scale) = screen_geometry(mtm);
        self.scale_factor = scale.max(1.0);
        let (origin, expand_up, align) = compute_window_origin(&self.ui.config, screen_frame);
        self.win_origin = origin;
        self.ui.set_anchor(expand_up, align);
        let frame = CGRect::new(
            CGPoint::new(origin.0, origin.1),
            CGSize::new(CANVAS_W as f64, CANVAS_H as f64),
        );
        self.panel.setFrame_display(frame, false);
        let phys_w = (CANVAS_W as f64 * self.scale_factor).round() as u32;
        let phys_h = (CANVAS_H as f64 * self.scale_factor).round() as u32;
        self.renderer
            .resize(phys_w, phys_h, (96.0 * self.scale_factor) as f32);
        self.layer.setContentsScale(self.scale_factor);
    }

    fn finalize_drag_drop(&mut self) {
        let Some(mtm) = MainThreadMarker::new() else {
            return;
        };
        let (screen_frame, _) = screen_geometry(mtm);
        let sx = screen_frame.origin.x;
        let sy = screen_frame.origin.y;
        let sw = screen_frame.size.width;
        let sh = screen_frame.size.height;

        let cap = self.ui.capsule_rect;
        let cap_cx = (self.win_origin.0 - sx) + (cap.x + cap.w * 0.5) as f64;
        let cap_cy_top = (sy + sh) - (self.win_origin.1 + (CANVAS_H - (cap.y + cap.h * 0.5)) as f64);

        let expand_up = cap_cy_top > sh * 0.5;
        let align = if cap_cx < sw * 0.34 {
            0
        } else if cap_cx > sw * 0.66 {
            2
        } else {
            1
        };

        self.ui.config.dock_position = "custom".to_string();
        self.ui.config.custom_x = cap_cx.round() as i32;
        self.ui.config.custom_y = cap_cy_top.round() as i32;
        let _ = config::save_config(&self.ui.config);
        self.ui.set_anchor(expand_up, align);
        self.ui.dirty = true;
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

    fn drain_events(&mut self) -> bool {
        let mut quit = false;
        while let Ok(ev) = self.ev_rx.try_recv() {
            match ev {
                AppEvent::MediaUpdated => {
                    if let Ok(info) = self.media_ctrl.latest.lock() {
                        self.ui.on_media_update(info.clone());
                    }
                    self.sync_lyrics_request();
                }
                AppEvent::LyricsUpdated => {
                    if let Ok(lyr) = self.lyrics_ctrl.latest.lock() {
                        self.ui.on_lyrics_update(lyr.clone());
                    }
                }
                AppEvent::VolumeUpdated(silent) => {
                    if let Ok(vol) = self.volume_latest.lock() {
                        if silent {
                            self.ui.volume = *vol;
                            self.ui.dirty = true;
                        } else {
                            self.ui.on_volume_external(*vol);
                        }
                    }
                }
                AppEvent::AudioDevicesUpdated => {
                    if let Ok(devs) = self.audio_devices_latest.lock() {
                        let next = devs.clone();
                        drop(devs);
                        if self.audio_devices_seeded {
                            for d in &next {
                                if !self.ui.audio_devices.iter().any(|p| p.id == d.id) {
                                    self.ui
                                        .on_system_hud(SystemHudKind::DeviceConnected(d.name.clone()));
                                    break;
                                }
                            }
                            for p in &self.ui.audio_devices {
                                if !next.iter().any(|d| d.id == p.id) {
                                    self.ui.on_system_hud(SystemHudKind::DeviceDisconnected(
                                        p.name.clone(),
                                    ));
                                    break;
                                }
                            }
                        }
                        self.audio_devices_seeded = true;
                        self.ui.audio_devices = next;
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
                        if self.visible {
                            self.panel.orderFrontRegardless();
                            self.ui.dirty = true;
                        } else {
                            self.panel.orderOut(None);
                        }
                    }
                    CMD_OPEN_STUDIO => {
                        self.visible = true;
                        self.panel.orderFrontRegardless();
                        self.ui.expanded = true;
                        self.ui.settings_open = true;
                        self.ui.audio_picker_open = false;
                        self.ui.hardware = self.perf.profile(&self.ui.config);
                        self.ui.dirty = true;
                    }
                    CMD_QUIT => {
                        quit = true;
                    }
                    _ => {}
                },
            }
        }
        quit
    }

    fn apply_effects(&mut self, effects: Vec<UiEffect>) {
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
                    self.reposition_window();
                    self.ui.dirty = true;
                }
                UiEffect::SetFocusable(f) => {
                    self.can_focus_key = f;
                    if f {
                        self.panel.makeKeyAndOrderFront(None);
                    }
                }
                UiEffect::MediaCmd(cmd) => self.media_ctrl.send(cmd),
                UiEffect::SetVolume(lvl) => {
                    if let Ok(v) = audio::set_volume(lvl) {
                        self.ui.volume = v;
                        self.ui.dirty = true;
                    }
                }
                UiEffect::AdjustVolume(delta) => {
                    if let Ok(v) = audio::adjust_volume(delta) {
                        self.ui.on_volume_external(v);
                    }
                }
                UiEffect::ToggleMute => {
                    if let Ok(v) = audio::toggle_mute() {
                        self.ui.volume = v;
                        self.ui.dirty = true;
                    }
                }
                UiEffect::RefreshAudioDevices => {
                    self.ui.audio_devices = audio::list_output_devices();
                    self.ui.dirty = true;
                }
                UiEffect::SetAudioOutputDevice(id) => {
                    if audio::set_default_output_device(&id) {
                        self.ui.audio_devices = audio::list_output_devices();
                        if let Ok(v) = audio::get_volume() {
                            self.ui.volume = v;
                        }
                        self.ui.dirty = true;
                    }
                }
                UiEffect::ApplyGhostMode(ghost) => {
                    let sharing = if ghost {
                        NSWindowSharingType::None
                    } else {
                        NSWindowSharingType::ReadOnly
                    };
                    self.panel.setSharingType(sharing);
                }
                UiEffect::ApplyStartWithWindows(enable) => {
                    if system::set_start_with_windows(enable).is_ok() {
                        self.ui.config.start_with_windows = enable;
                        let _ = config::save_config(&self.ui.config);
                    }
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
                    self.renderer.trim_gpu_memory();
                    perf::trim_process_working_set();
                    self.ui.hardware.app_ram_mb = perf::read_app_ram_mb();
                    self.ui.dirty = self.ui.expanded;
                }
                UiEffect::ResetConfig => {
                    let mut def = AppConfig::default();
                    let _ = system::set_start_with_windows(false);
                    def.start_with_windows = false;
                    let _ = config::save_config(&def);
                    self.ui.config = def;
                    self.panel.setSharingType(NSWindowSharingType::ReadOnly);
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
                    self.reposition_window();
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

    fn update_hover_and_click_through(&mut self) {
        if !self.visible {
            return;
        }
        if self.drag.armed || self.drag.active {
            if self.click_through {
                self.panel.setIgnoresMouseEvents(false);
                self.click_through = false;
            }
            return;
        }
        let now = Instant::now();
        let min_ms = if self.ui.hovered || self.ui.expanded {
            16
        } else {
            65
        };
        if now.duration_since(self.last_hover_check).as_millis() < min_ms {
            return;
        }
        self.last_hover_check = now;

        let pt = NSEvent::mouseLocation();
        let moved = self.last_cursor != Some((pt.x, pt.y));
        self.last_cursor = Some((pt.x, pt.y));

        let lx = (pt.x - self.win_origin.0) as f32;
        let ly = CANVAS_H - (pt.y - self.win_origin.1) as f32;
        let cap = self.ui.hover_hit_rect();
        let pad = 3.0;
        let inside = lx >= cap.x - pad
            && lx <= cap.x + cap.w + pad
            && ly >= cap.y - pad
            && ly <= cap.y + cap.h + pad;

        let ctrl_held = NSEvent::modifierFlags_class().contains(NSEventModifierFlags::Control);
        let pass_through =
            self.ui.config.ctrl_click_through && ctrl_held && inside && !self.ui.show_studio();
        if self.ui.ctrl_passthrough != pass_through {
            self.ui.ctrl_passthrough = pass_through;
            self.ui.dirty = true;
        }

        let should_ignore = !inside || pass_through;
        if self.click_through != should_ignore {
            self.panel.setIgnoresMouseEvents(should_ignore);
            self.click_through = should_ignore;
            if inside && !pass_through {
                self.ui.on_hover_enter();
            } else {
                self.ui.on_hover_leave();
            }
        } else if inside && !pass_through && moved {
            let eff = self.ui.on_mouse_move(lx, ly);
            self.apply_effects(eff);
        }
    }

    fn present_layer(&mut self) {
        let (w, h) = self.renderer.size();
        if w == 0 || h == 0 {
            return;
        }
        let _ = self.renderer.take_present_dirty();
        let color_space = self.color_space.as_deref();
        // kCGBitmapByteOrder32Big (0x4000) | kCGImageAlphaPremultipliedLast -> native tiny-skia RGBA8 premul (ZERO swizzle!)
        let bitmap_info = CGBitmapInfo(0x4000 | CGImageAlphaInfo::PremultipliedLast.0);
        let cg_img = self.renderer.with_rgba_premul(|bytes| {
            let cf_data = CFData::from_bytes(bytes);
            let provider = CGDataProvider::with_cf_data(Some(&cf_data));
            unsafe {
                CGImage::new(
                    w as usize,
                    h as usize,
                    8,
                    32,
                    (w as usize) * 4,
                    color_space,
                    bitmap_info,
                    provider.as_deref(),
                    std::ptr::null(),
                    false,
                    CGColorRenderingIntent::RenderingIntentDefault,
                )
            }
        }).flatten();
        if let Some(img) = cg_img {
            CATransaction::begin();
            CATransaction::setDisableActions(true);
            unsafe {
                let raw: *const CGImage = &*img;
                let obj: &AnyObject = &*(raw as *const AnyObject);
                self.layer.setContents(Some(obj));
            }
            CATransaction::commit();
        }
    }

    fn render_if_needed(&mut self, force_render: bool) {
        if !self.visible {
            return;
        }
        let want_sys = self.ui.wants_live_sys_stats();
        if self.sys_ctrl.active_flag.swap(want_sys, Ordering::Relaxed) != want_sys && want_sys {
            self.ui.hardware.app_ram_mb = perf::read_app_ram_mb();
            self.sys_ctrl.trigger_refresh();
        }
        let animating = self.ui.is_animating();
        let deadline_due = self
            .ui
            .next_deadline_us()
            .map(|us| us <= 1_500)
            .unwrap_or(false);

        if force_render || animating || self.ui.dirty || deadline_due {
            let now = Instant::now();
            if animating && !force_render && !self.ui.dirty {
                let target_hz = perf::resolve_fps_target(
                    self.perf.detected_refresh_hz,
                    self.ui.config.target_fps,
                );
                let budget_us = self.ui.desired_frame_us(target_hz);
                if (now.duration_since(self.last_frame).as_micros() as u64) < budget_us {
                    return;
                }
            }
            let dt = if animating {
                now.duration_since(self.last_frame)
                    .as_secs_f32()
                    .clamp(0.001, 0.033)
            } else {
                1.0 / 120.0
            };
            self.last_frame = now;

            let effects = self.ui.tick(dt);
            self.apply_effects(effects);

            if force_render || animating || self.ui.dirty {
                self.ui.render(&mut self.renderer);
                self.present_layer();
            }
        }
    }

    fn tick_frame(&mut self) -> bool {
        if self.drain_events() {
            return true;
        }

        let cur_min = current_unix_minute();
        if cur_min != self.last_clock_minute {
            self.last_clock_minute = cur_min;
            if self.ui.config.show_clock {
                self.ui.dirty = true;
            }
        }

        if self.last_trim_at.elapsed() >= Duration::from_secs(60) {
            self.last_trim_at = Instant::now();
            if self.ui.media.is_playing {
                self.renderer.trim_transient_caches();
            } else {
                self.renderer.trim_gpu_memory();
                perf::trim_process_working_set();
            }
            self.ui.hardware.app_ram_mb = perf::read_app_ram_mb();
        }

        self.update_hover_and_click_through();
        self.render_if_needed(false);
        false
    }
}

fn build_status_item(
    mtm: MainThreadMarker,
    target: &RustamicMenuTarget,
    lang: i18n::Lang,
) -> Retained<NSStatusItem> {
    let tr = i18n::tr(lang);
    let bar = NSStatusBar::systemStatusBar();
    let item = bar.statusItemWithLength(NSVariableStatusItemLength);
    if let Some(btn) = item.button(mtm) {
        let title = NSString::from_str("●");
        btn.setTitle(&title);
        let tip = NSString::from_str("Rustamic — Dynamic Island");
        btn.setToolTip(Some(&tip));
    }

    let menu = NSMenu::new(mtm);
    let add_item = |label: &str, action: objc2::runtime::Sel| {
        let title = NSString::from_str(label);
        let key = NSString::from_str("");
        let mi = unsafe {
            NSMenuItem::initWithTitle_action_keyEquivalent(
                mtm.alloc(),
                &title,
                Some(action),
                &key,
            )
        };
        unsafe {
            mi.setTarget(Some(target));
        }
        menu.addItem(&mi);
    };

    add_item(tr.tray_toggle, sel!(toggleVisible:));
    add_item(tr.tray_studio, sel!(openStudio:));
    menu.addItem(&NSMenuItem::separatorItem(mtm));
    add_item(tr.tray_quit, sel!(quitApp:));
    item.setMenu(Some(&menu));
    item
}

pub fn run() {
    let Some(_single_instance) = SingleInstanceLock::acquire() else {
        return;
    };
    let Some(mtm) = MainThreadMarker::new() else {
        return;
    };

    let ns_app = NSApplication::sharedApplication(mtm);
    ns_app.setActivationPolicy(NSApplicationActivationPolicy::Accessory);

    let mut cfg = config::load_config();
    cfg.start_with_windows = system::is_start_with_windows();
    let perf = PerfState::new(&cfg);
    let hw = perf.profile(&cfg);

    let (screen_frame, raw_scale) = screen_geometry(mtm);
    let scale = raw_scale.max(1.0);
    let (origin, init_expand_up, init_align) = compute_window_origin(&cfg, screen_frame);
    let frame = CGRect::new(
        CGPoint::new(origin.0, origin.1),
        CGSize::new(CANVAS_W as f64, CANVAS_H as f64),
    );

    let panel = RustamicPanel::new(mtm, frame);
    panel.setFloatingPanel(true);
    panel.setLevel(NSMainMenuWindowLevel + 3);
    panel.setCollectionBehavior(
        NSWindowCollectionBehavior::CanJoinAllSpaces
            | NSWindowCollectionBehavior::FullScreenAuxiliary
            | NSWindowCollectionBehavior::Stationary
            | NSWindowCollectionBehavior::IgnoresCycle,
    );
    panel.setOpaque(false);
    let clear = NSColor::clearColor();
    panel.setBackgroundColor(Some(&clear));
    panel.setHasShadow(false);
    panel.setMovable(false);
    unsafe {
        panel.setReleasedWhenClosed(false);
    }
    panel.setIgnoresMouseEvents(true);
    if cfg.ghost_mode {
        panel.setSharingType(NSWindowSharingType::None);
    }

    let content_rect = CGRect::new(
        CGPoint::new(0.0, 0.0),
        CGSize::new(CANVAS_W as f64, CANVAS_H as f64),
    );
    let view = RustamicView::new(mtm, content_rect);
    view.setWantsLayer(true);
    let layer = view.layer().unwrap_or_else(CALayer::layer);
    layer.setContentsScale(scale);
    view.setLayer(Some(&layer));
    panel.setContentView(Some(&view));

    let phys_w = (CANVAS_W as f64 * scale).round() as u32;
    let phys_h = (CANVAS_H as f64 * scale).round() as u32;
    let renderer = NativeRenderer::new(phys_w, phys_h, (96.0 * scale) as f32)
        .expect("Failed to initialize Rustamic macOS renderer");

    let (ev_tx, ev_rx) = mpsc::channel::<AppEvent>();
    let make_wake = |tx: Sender<AppEvent>, ev_fn: fn() -> AppEvent| -> Arc<dyn Fn() + Send + Sync> {
        Arc::new(move || {
            let _ = tx.send(ev_fn());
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
    let sys_ctrl = system::start_system_monitor(
        make_wake(ev_tx.clone(), || AppEvent::StatsUpdated),
        cfg.show_sys_stats,
        cfg.show_battery,
        cfg.show_privacy_dots,
    );

    let volume_latest = Arc::new(Mutex::new(VolumeState::default()));
    let audio_devices_latest = Arc::new(Mutex::new(Vec::<AudioDevice>::new()));
    let tx_vol = ev_tx.clone();
    let wake_vol: Arc<dyn Fn(bool) + Send + Sync> = Arc::new(move |silent| {
        let _ = tx_vol.send(AppEvent::VolumeUpdated(silent));
    });
    audio::start_volume_monitor(
        wake_vol,
        make_wake(ev_tx.clone(), || AppEvent::AudioDevicesUpdated),
        volume_latest.clone(),
        audio_devices_latest.clone(),
    );

    let lang = i18n::Lang::from_code(&cfg.language);
    let menu_target = RustamicMenuTarget::new(mtm);
    let status_item = build_status_item(mtm, &menu_target, lang);

    let mut ui = UiState::new(cfg, hw);
    ui.set_anchor(init_expand_up, init_align);

    let mut app = MacApp {
        panel,
        layer,
        _status_item: status_item,
        _menu_target: menu_target.clone(),
        renderer,
        ui,
        perf,
        media_ctrl,
        lyrics_ctrl,
        notif_ctrl,
        sys_ctrl,
        volume_latest,
        audio_devices_latest,
        audio_devices_seeded: false,
        color_space: CGColorSpace::new_device_rgb(),
        scroll_accum_y: 0.0,
        ev_rx,
        ev_tx,
        visible: true,
        click_through: true,
        can_focus_key: false,
        drag: DragState::default(),
        last_capsule_click: None,
        last_frame: Instant::now(),
        last_clock_minute: current_unix_minute(),
        last_trim_at: Instant::now(),
        last_cursor: None,
        last_hover_check: Instant::now() - Duration::from_secs(1),
        scale_factor: scale,
        win_origin: origin,
    };

    // Initial render before ordering panel front (zero flash!)
    app.render_if_needed(true);
    app.panel.orderFrontRegardless();

    MAC_APP.with(|cell| {
        *cell.borrow_mut() = Some(app);
    });

    // Lightweight 60Hz runloop timer (skips render completely unless animating/dirty -> ~0.1% idle CPU!)
    let timer = unsafe {
        NSTimer::scheduledTimerWithTimeInterval_target_selector_userInfo_repeats(
            1.0 / 60.0,
            &menu_target,
            sel!(onTimerTick:),
            None,
            true,
        )
    };
    let run_loop = NSRunLoop::mainRunLoop();
    let mode = NSString::from_str("NSRunLoopCommonModes");
    unsafe {
        run_loop.addTimer_forMode(&timer, &mode);
    }

    ns_app.run();
    timer.invalidate();
    MAC_APP.with(|cell| {
        *cell.borrow_mut() = None;
    });
}
