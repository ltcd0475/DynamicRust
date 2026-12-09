use crate::{audio, config, i18n, lyrics, media, notifications, perf, search, system, tray};
use crate::audio::{AudioDevice, AudioSpectrum, VolumeState};
use crate::config::AppConfig;
use crate::lyrics::LyricsController;
use crate::media::{MediaCommand, MediaController};
use crate::notifications::{NotifWake, NotificationController};
use crate::perf::{HighResTimer, PerfState};
use crate::renderer::NativeRenderer;
use crate::search::MusicSearchController;
use std::cell::RefCell;
use std::sync::atomic::Ordering;
use std::sync::{Arc, Mutex};
use std::time::Instant;
use crate::system::SystemController;
use crate::tray::{TrayIcon, CMD_OPEN_STUDIO, CMD_QUIT, CMD_TOGGLE_VISIBLE};
use crate::ui::{SystemHudKind, UiEffect, UiState, BOTTOM_PAD, CANVAS_H, CANVAS_W};
use windows::core::{w, PCWSTR};
use windows::Win32::Foundation::{
    CloseHandle, GetLastError, BOOL, ERROR_ALREADY_EXISTS, HANDLE, HWND, LPARAM, LRESULT, POINT,
    RECT, WPARAM,
};
use windows::Win32::Graphics::Dwm::{
    DwmExtendFrameIntoClientArea, DwmSetWindowAttribute, DWMWA_USE_HOSTBACKDROPBRUSH,
};
use windows::Win32::Graphics::Gdi::{
    GetMonitorInfoW, MonitorFromPoint, MonitorFromWindow, HMONITOR, MONITORINFO,
    MONITOR_DEFAULTTONEAREST, MONITOR_DEFAULTTOPRIMARY,
};
use windows::Win32::System::Ole::{OleInitialize, OleUninitialize};
use windows::Win32::System::LibraryLoader::GetModuleHandleW;
use windows::Win32::System::SystemInformation::GetLocalTime;
use windows::Win32::System::Threading::{CreateMutexW, INFINITE};
use windows::Win32::UI::Accessibility::{SetWinEventHook, UnhookWinEvent, HWINEVENTHOOK};
use windows::Win32::UI::Controls::MARGINS;
use windows::Win32::UI::HiDpi::{
    GetDpiForMonitor, GetDpiForWindow, SetProcessDpiAwarenessContext,
    DPI_AWARENESS_CONTEXT_PER_MONITOR_AWARE_V2, MDT_EFFECTIVE_DPI,
};
use windows::Win32::UI::Input::{
    RegisterRawInputDevices, RAWINPUTDEVICE, RIDEV_INPUTSINK, RIDEV_REMOVE,
};
use windows::Win32::UI::Input::KeyboardAndMouse::{
    GetAsyncKeyState, GetKeyState, RegisterHotKey, ReleaseCapture, SetCapture, UnregisterHotKey,
    MOD_ALT, MOD_CONTROL, MOD_NOREPEAT, MOD_SHIFT, VK_CAPITAL, VK_CONTROL, VK_NUMLOCK, VK_SHIFT,
    VK_SPACE,
};
use windows::Win32::UI::Shell::{DragAcceptFiles, DragFinish, DragQueryFileW, HDROP};
use windows::Win32::UI::WindowsAndMessaging::{
    CreateWindowExW, DefWindowProcW, DestroyWindow, DispatchMessageW, FindWindowExW, FindWindowW,
    GetClassNameW, GetCursorPos, GetForegroundWindow, GetSystemMetrics, GetWindow,
    GetWindowLongW, GetWindowRect, IsWindow, IsWindowVisible, KillTimer, LoadCursorW, LoadIconW,
    MsgWaitForMultipleObjectsEx, PeekMessageW, PostMessageW, PostQuitMessage, RegisterClassExW,
    RegisterWindowMessageW, SetForegroundWindow, SetTimer, SetWindowDisplayAffinity,
    SetWindowLongW, SetWindowPos, ShowWindow, TranslateMessage, CS_HREDRAW, CS_VREDRAW,
    EVENT_SYSTEM_FOREGROUND, EVENT_SYSTEM_MENUPOPUPEND, GWLP_HWNDPARENT, GWL_EXSTYLE,
    GW_HWNDPREV, HWND_TOPMOST, IDC_ARROW, MSG, MWMO_INPUTAVAILABLE, PBT_APMPOWERSTATUSCHANGE,
    PM_REMOVE, QS_ALLINPUT, SM_CXSCREEN, SWP_FRAMECHANGED, SWP_NOACTIVATE, SWP_NOMOVE,
    SWP_NOOWNERZORDER, SWP_NOSENDCHANGING, SWP_NOSIZE, SW_HIDE, SW_SHOWNOACTIVATE,
    WDA_EXCLUDEFROMCAPTURE, WDA_NONE, WINEVENT_OUTOFCONTEXT, WINEVENT_SKIPOWNPROCESS, WM_ACTIVATE,
    WM_APP, WM_CAPTURECHANGED, WM_CHAR, WM_COMMAND, WM_DESTROY, WM_DEVICECHANGE, WM_DISPLAYCHANGE,
    WM_DPICHANGED, WM_DROPFILES, WM_HOTKEY, WM_INPUT, WM_KEYDOWN, WM_LBUTTONDOWN, WM_LBUTTONUP,
    WM_MBUTTONDOWN, WM_MOUSEMOVE, WM_MOUSEWHEEL, WM_POWERBROADCAST, WM_RBUTTONUP, WM_TIMER,
    WM_WINDOWPOSCHANGED, WNDCLASSEXW, WS_EX_APPWINDOW, WS_EX_LAYERED, WS_EX_NOACTIVATE,
    WS_EX_NOREDIRECTIONBITMAP, WS_EX_TOOLWINDOW, WS_EX_TOPMOST, WS_EX_TRANSPARENT, WS_POPUP,
};
#[cfg(target_pointer_width = "64")]
use windows::Win32::UI::WindowsAndMessaging::SetWindowLongPtrW;

const WM_APP_MEDIA: u32 = WM_APP + 1;
const WM_APP_VOLUME: u32 = WM_APP + 2;
const WM_APP_STATS: u32 = WM_APP + 3;
const WM_APP_TRAY: u32 = WM_APP + 5;
const WM_APP_AUDIO_DEVICES: u32 = WM_APP + 6;
const WM_APP_NOTIFICATION: u32 = WM_APP + 7;
const WM_APP_LYRICS: u32 = WM_APP + 8;
const WM_APP_REVEAL: u32 = WM_APP + 9;
const WM_APP_TRAY_MENU: u32 = WM_APP + 10;
const WM_APP_FOREGROUND_CHECK: u32 = WM_APP + 11;
const WM_APP_SPOTIFY_AUTH: u32 = WM_APP + 12;
const WM_APP_SEARCH: u32 = WM_APP + 13;
const WM_APP_EXT_BRIDGE: u32 = WM_APP + 14;
const WM_APP_EXT_TRACK_ENDED: u32 = WM_APP + 15;
const HOTKEY_SEARCH_ID: i32 = 1;
const WM_CONTEXTMENU: u32 = 0x007B;

const SINGLE_INSTANCE_MUTEX_NAME: PCWSTR = w!("Local\\Rustamic_DynamicRust_SingleInstance_v1");

/// Process-wide named mutex guard ensuring strictly ONE Rustamic Island instance runs at a time.
struct SingleInstanceGuard(HANDLE);

impl SingleInstanceGuard {
    fn acquire_named(mutex_name: PCWSTR) -> Option<Self> {
        unsafe {
            let handle = CreateMutexW(None, false, mutex_name).ok()?;
            if GetLastError() == ERROR_ALREADY_EXISTS {
                let _ = CloseHandle(handle);
                return None;
            }
            Some(Self(handle))
        }
    }
}

impl Drop for SingleInstanceGuard {
    fn drop(&mut self) {
        if !self.0.is_invalid() {
            unsafe {
                let _ = CloseHandle(self.0);
            }
            self.0 = HANDLE::default();
        }
    }
}

/// Closes any leftover pre-mutex Rustamic windows from older versions (which share the same
/// window class and exit cleanly on `WM_COMMAND(CMD_QUIT)`), preventing duplicate Islands on upgrade.
fn close_legacy_duplicate_windows(class_name: PCWSTR) {
    let mut found_any = false;
    let mut prev = HWND::default();
    for _ in 0..16 {
        let next = unsafe {
            FindWindowExW(
                HWND::default(),
                prev,
                class_name,
                PCWSTR::null(),
            )
        };
        let Ok(h) = next else {
            break;
        };
        if h.is_invalid() || h == prev {
            break;
        }
        found_any = true;
        unsafe {
            let _ = PostMessageW(h, WM_COMMAND, WPARAM(CMD_QUIT as usize), LPARAM(0));
        }
        prev = h;
    }
    if found_any {
        std::thread::sleep(std::time::Duration::from_millis(180));
    }
}

/// Clamps the DirectComposition canvas `HWND` strictly within its single target monitor's physical
/// bounds (whenever the monitor is at least as large as the canvas) so `WS_EX_NOREDIRECTIONBITMAP`
/// never straddles bezels across 2- or 3-monitor layouts.
fn clamp_window_to_monitor(x: i32, y: i32, w: i32, h: i32, mon: RECT) -> (i32, i32) {
    let mon_w = mon.right - mon.left;
    let mon_h = mon.bottom - mon.top;
    let cx = if mon_w >= w {
        x.clamp(mon.left, mon.right - w)
    } else {
        mon.left + (mon_w - w) / 2
    };
    let cy = if mon_h >= h {
        y.clamp(mon.top, mon.bottom - h)
    } else {
        mon.top + (mon_h - h) / 2
    };
    (cx, cy)
}

fn extend_dwm_glass_frame(hwnd: HWND) {
    unsafe {
        let use_host_backdrop = BOOL(1);
        let _ = DwmSetWindowAttribute(
            hwnd,
            DWMWA_USE_HOSTBACKDROPBRUSH,
            &use_host_backdrop as *const _ as *const _,
            std::mem::size_of::<BOOL>() as u32,
        );
        let margins = MARGINS {
            cxLeftWidth: -1,
            cxRightWidth: -1,
            cyTopHeight: -1,
            cyBottomHeight: -1,
        };
        let _ = DwmExtendFrameIntoClientArea(hwnd, &margins);
    }
}

const TIMER_CLOCK_ID: usize = 1;
const TIMER_STUDIO_HW_ID: usize = 2;
const TIMER_TOPMOST_ID: usize = 3;
const TIMER_STARTUP_TRIM_ID: usize = 4;
const TIMER_FULLSCREEN_ID: usize = 5;
const TIMER_FALLBACK_HIT_ID: usize = 6;
const TIMER_RAM_TRIM_ID: usize = 7;
const TIMER_TOPMOST_BURST_ID: usize = 8;
const TIMER_BRIGHTNESS_ID: usize = 9;
const DBT_DEVICEARRIVAL: usize = 0x8000;
const DBT_DEVICEREMOVECOMPLETE: usize = 0x8004;

/// Returns `true` for primary and secondary Windows Taskbar window classes.
#[cfg_attr(not(test), allow(dead_code))]
fn is_taskbar_class(class_name: &str) -> bool {
    matches!(class_name, "Shell_TrayWnd" | "Shell_SecondaryTrayWnd")
}

/// Finds the Windows Taskbar (`Shell_TrayWnd` or `Shell_SecondaryTrayWnd`) residing on the same
/// monitor as `hwnd`.
fn find_taskbar_for_window(hwnd: HWND) -> Option<HWND> {
    unsafe {
        let target_mon = MonitorFromWindow(hwnd, MONITOR_DEFAULTTONEAREST);
        if let Ok(primary) = FindWindowW(w!("Shell_TrayWnd"), PCWSTR::null()) {
            if !primary.is_invalid()
                && MonitorFromWindow(primary, MONITOR_DEFAULTTONEAREST) == target_mon
            {
                return Some(primary);
            }
        }
        let mut prev = HWND::default();
        for _ in 0..16 {
            let Ok(sec) = FindWindowExW(
                HWND::default(),
                prev,
                w!("Shell_SecondaryTrayWnd"),
                PCWSTR::null(),
            ) else {
                break;
            };
            if sec.is_invalid() || sec == prev {
                break;
            }
            if MonitorFromWindow(sec, MONITOR_DEFAULTTONEAREST) == target_mon {
                return Some(sec);
            }
            prev = sec;
        }
    }
    None
}

/// Sets or clears the Win32 owner (`GWLP_HWNDPARENT`) of a top-level `WS_POPUP` window.
/// Because the window remains a top-level popup (not `WS_CHILD`), Windows does NOT clip it to the
/// Taskbar's 48px rect, while automatically keeping it strictly above its Taskbar owner even when
/// Windows 11 promotes `Shell_TrayWnd` to `ZBID_IMMERSIVE_MOGO` (Start Menu / Task View).
fn set_window_owner(hwnd: HWND, owner: HWND) {
    unsafe {
        #[cfg(target_pointer_width = "64")]
        let _ = SetWindowLongPtrW(hwnd, GWLP_HWNDPARENT, owner.0 as isize);
        #[cfg(target_pointer_width = "32")]
        let _ = SetWindowLongW(hwnd, GWLP_HWNDPARENT, owner.0 as i32);
    }
}

/// Attaches the current monitor's Taskbar as owner while bottom-docked and visible (and detaches
/// whenever top-docked, dragging, hidden by fullscreen, or closing).
fn sync_taskbar_owner(ctx: &mut AppContext) {
    let want_owner = if ctx.ui.expand_up
        && ctx.visible
        && !ctx.hidden_by_fullscreen
        && !ctx.drag.active
    {
        find_taskbar_for_window(ctx.hwnd).unwrap_or_default()
    } else {
        HWND::default()
    };

    let current_valid =
        !ctx.taskbar_owner.is_invalid() && unsafe { IsWindow(ctx.taskbar_owner).as_bool() };
    let effective_current = if current_valid {
        ctx.taskbar_owner
    } else {
        HWND::default()
    };

    if effective_current != want_owner {
        set_window_owner(ctx.hwnd, want_owner);
        ctx.taskbar_owner = want_owner;
        if !want_owner.is_invalid() {
            ensure_above_taskbar(ctx.hwnd, true);
        }
    }
}

#[inline]
fn wide_eq_ascii(wide: &[u16], ascii: &str) -> bool {
    let b = ascii.as_bytes();
    if wide.len() != b.len() {
        return false;
    }
    for (&w, &c) in wide.iter().zip(b.iter()) {
        if w != c as u16 {
            return false;
        }
    }
    true
}

/// Checks whether a visible Windows Taskbar (`Shell_TrayWnd` / `Shell_SecondaryTrayWnd`) on the
/// SAME monitor currently sits above `hwnd` in the Z-order. Walks up to 96 sibling handles (`<10 µs`).
fn is_taskbar_above(hwnd: HWND) -> bool {
    unsafe {
        let target_mon = MonitorFromWindow(hwnd, MONITOR_DEFAULTTONEAREST);
        let mut cur = hwnd;
        let mut buf = [0u16; 64];
        for _ in 0..96 {
            let Ok(prev) = GetWindow(cur, GW_HWNDPREV) else {
                break;
            };
            if prev.is_invalid() || prev == cur {
                break;
            }
            cur = prev;
            if !IsWindowVisible(cur).as_bool() {
                continue;
            }
            let len = GetClassNameW(cur, &mut buf) as usize;
            if len == 0 || len >= buf.len() {
                continue;
            }
            let is_tb = wide_eq_ascii(&buf[..len], "Shell_TrayWnd")
                || wide_eq_ascii(&buf[..len], "Shell_SecondaryTrayWnd");
            if is_tb && MonitorFromWindow(cur, MONITOR_DEFAULTTONEAREST) == target_mon {
                return true;
            }
        }
    }
    false
}

/// Re-asserts `HWND_TOPMOST` above the Windows Taskbar without activating the window or moving
/// the owner Taskbar's own Z-order (`SWP_NOOWNERZORDER`).
/// When `force` is `false`, performs a zero-DWM-cost Z-order check first and skips `SetWindowPos`
/// if no Taskbar sits above `hwnd`.
fn ensure_above_taskbar(hwnd: HWND, force: bool) {
    if !force && !is_taskbar_above(hwnd) {
        return;
    }
    unsafe {
        let _ = SetWindowPos(
            hwnd,
            HWND_TOPMOST,
            0,
            0,
            0,
            0,
            SWP_NOMOVE | SWP_NOSIZE | SWP_NOACTIVATE | SWP_NOSENDCHANGING | SWP_NOOWNERZORDER,
        );
    }
}

/// Arms a short 6×75ms (~450ms) self-cancelling burst timer when docked near the Taskbar.
/// Pressing the `Win` key or clicking the Taskbar causes `explorer.exe` to re-raise `Shell_TrayWnd`
/// 50–250ms *after* `EVENT_SYSTEM_FOREGROUND`; this burst catches the delayed raise and then stops
/// completely to keep idle CPU at 0.00%.
fn arm_topmost_burst(ctx: &mut AppContext) {
    if !ctx.ui.expand_up || !ctx.visible || ctx.hidden_by_fullscreen || ctx.drag.active {
        return;
    }
    ctx.topmost_burst_left = 6;
    unsafe {
        let _ = SetTimer(ctx.hwnd, TIMER_TOPMOST_BURST_ID, 75, None);
    }
}

#[derive(Default)]
struct DragState {
    armed: bool,
    active: bool,
    start_cursor: POINT,
    start_win_x: i32,
    start_win_y: i32,
}

struct AppContext {
    hwnd: HWND,
    dpi: f32,
    win_rect: RECT,
    ui: UiState,
    perf: PerfState,
    media_ctrl: MediaController,
    lyrics_ctrl: LyricsController,
    notif_ctrl: NotificationController,
    sys_ctrl: SystemController,
    search_ctrl: MusicSearchController,
    prev_foreground_hwnd: HWND,
    hotkey_registered: bool,
    volume_latest: Arc<Mutex<VolumeState>>,
    audio_devices_latest: Arc<Mutex<Vec<AudioDevice>>>,
    spectrum: AudioSpectrum,
    caps_lock_on: bool,
    num_lock_on: bool,
    ctrl_held: bool,
    has_laptop_lcd: bool,
    last_brightness: Option<u8>,
    brightness_timer_on: bool,
    last_device_hud_at: Instant,
    prev_bt_names: Vec<String>,
    pending_drag_out_path: Option<String>,
    drag: DragState,
    last_capsule_click: Option<(Instant, POINT, bool)>,
    click_through: bool,
    cursor_in_halo: bool,
    last_cursor_pt: Option<(i32, i32)>,
    last_hit_check: Instant,
    last_raw_input_at: Instant,
    hover_guard_ms: u32,
    studio_timer_on: bool,
    topmost_timer_on: bool,
    topmost_burst_left: u8,
    last_topmost_bump: Instant,
    taskbar_owner: HWND,
    wm_taskbar_created: u32,
    fullscreen_timer_on: bool,
    clock_timer_on: bool,
    pending_gpu_trim: bool,
    pending_manual_trim: bool,
    idle_trimmed: bool,
    startup_trimmed: bool,
    raw_mouse_registered: bool,
    last_tray_menu_at: Instant,
    pending_tray_pt: Option<POINT>,
    tray: TrayIcon,
    visible: bool,
    hidden_by_fullscreen: bool,
}

thread_local! {
    static APP_CTX: RefCell<Option<AppContext>> = const { RefCell::new(None) };
}

/// Re-entrancy-safe `APP_CTX` accessor: uses `try_borrow_mut()` so nested Win32 callbacks
/// (e.g. `EVENT_SYSTEM_FOREGROUND`, `WM_INPUT`, `WM_TIMER` firing inside modal loops) can
/// NEVER panic/abort with `RefCell::BorrowMutError`.
fn with_ctx<R>(f: impl FnOnce(&mut AppContext) -> R) -> Option<R> {
    APP_CTX.with(|cell| {
        if let Ok(mut guard) = cell.try_borrow_mut() {
            guard.as_mut().map(f)
        } else {
            None
        }
    })
}

fn get_monitor_info_from_handle(hmon: HMONITOR, fallback_dpi: f32) -> (RECT, RECT, f32) {
    unsafe {
        let mut info = MONITORINFO {
            cbSize: std::mem::size_of::<MONITORINFO>() as u32,
            ..Default::default()
        };
        let mut dpi = if fallback_dpi >= 72.0 {
            fallback_dpi
        } else {
            96.0
        };
        let mut dpi_x: u32 = 0;
        let mut dpi_y: u32 = 0;
        if GetDpiForMonitor(hmon, MDT_EFFECTIVE_DPI, &mut dpi_x, &mut dpi_y).is_ok()
            && dpi_x >= 72
        {
            dpi = dpi_x as f32;
        }
        if GetMonitorInfoW(hmon, &mut info).as_bool() {
            let w = info.rcMonitor.right - info.rcMonitor.left;
            let h = info.rcMonitor.bottom - info.rcMonitor.top;
            if w > 0 && h > 0 {
                return (info.rcMonitor, info.rcWork, dpi);
            }
        }
        let w = GetSystemMetrics(SM_CXSCREEN).max(1280);
        let mon = RECT {
            left: 0,
            top: 0,
            right: w,
            bottom: 1080,
        };
        let work = RECT {
            left: 0,
            top: 0,
            right: w,
            bottom: 1032,
        };
        (mon, work, dpi)
    }
}

fn get_primary_monitor_info(fallback_dpi: f32) -> (RECT, RECT, f32) {
    let hmon = unsafe { MonitorFromPoint(POINT { x: 0, y: 0 }, MONITOR_DEFAULTTOPRIMARY) };
    get_monitor_info_from_handle(hmon, fallback_dpi)
}

fn get_monitor_info_for_point(pt: POINT, fallback_dpi: f32) -> (RECT, RECT, f32) {
    let hmon = unsafe { MonitorFromPoint(pt, MONITOR_DEFAULTTONEAREST) };
    get_monitor_info_from_handle(hmon, fallback_dpi)
}

fn refresh_monitor_hz(ctx: &mut AppContext) {
    let hz = perf::detect_monitor_refresh_hz_for_window(ctx.hwnd);
    if hz != ctx.perf.detected_refresh_hz {
        ctx.perf.detected_refresh_hz = hz;
        ctx.perf.update_from_config(&ctx.ui.config);
        ctx.ui.hardware = ctx.perf.profile(&ctx.ui.config);
    }
}

/// Computes exact milliseconds until the next local minute boundary (:00) so the clock timer
/// wakes ONCE per minute instead of polling every 15s!
fn ms_until_next_minute() -> u32 {
    unsafe {
        let st = GetLocalTime();
        let rem_sec = 59u32.saturating_sub(st.wSecond as u32);
        let rem_ms = 1000u32.saturating_sub(st.wMilliseconds as u32);
        (rem_sec * 1000 + rem_ms + 60).clamp(500, 61_000)
    }
}

fn sync_timers(ctx: &mut AppContext) {
    sync_taskbar_owner(ctx);
    let want_sys = ctx.ui.wants_live_sys_stats();
    let prev_sys = ctx.sys_ctrl.active_flag.swap(want_sys, Ordering::Relaxed);
    if want_sys && !prev_sys {
        ctx.ui.hardware.app_ram_mb = perf::read_app_ram_mb();
        ctx.sys_ctrl.trigger_refresh();
    }
    unsafe {
        // 1. Minute-aligned clock timer (only active when show_clock is enabled!)
        if ctx.ui.config.show_clock {
            if !ctx.clock_timer_on {
                let _ = SetTimer(ctx.hwnd, TIMER_CLOCK_ID, ms_until_next_minute(), None);
                ctx.clock_timer_on = true;
            }
        } else if ctx.clock_timer_on {
            let _ = KillTimer(ctx.hwnd, TIMER_CLOCK_ID);
            ctx.clock_timer_on = false;
        }

        // 2. Studio HW stats timer (ONLY armed while Settings Studio is open!)
        let want_studio = ctx.ui.show_studio();
        if want_studio && !ctx.studio_timer_on {
            let _ = SetTimer(ctx.hwnd, TIMER_STUDIO_HW_ID, 2_000, None);
            ctx.studio_timer_on = true;
        } else if !want_studio && ctx.studio_timer_on {
            let _ = KillTimer(ctx.hwnd, TIMER_STUDIO_HW_ID);
            ctx.studio_timer_on = false;
        }

        // 3. Taskbar topmost fallback timer (ONLY when expand_up / bottom-docked; checks Z-order
        // first so zero DWM/SetWindowPos work happens unless Shell_TrayWnd actually slipped above us)
        let want_topmost = ctx.ui.expand_up && ctx.visible && !ctx.hidden_by_fullscreen;
        if want_topmost && !ctx.topmost_timer_on {
            let _ = SetTimer(ctx.hwnd, TIMER_TOPMOST_ID, 1_500, None);
            ctx.topmost_timer_on = true;
        } else if !want_topmost {
            if ctx.topmost_timer_on {
                let _ = KillTimer(ctx.hwnd, TIMER_TOPMOST_ID);
                ctx.topmost_timer_on = false;
            }
            if ctx.topmost_burst_left > 0 {
                let _ = KillTimer(ctx.hwnd, TIMER_TOPMOST_BURST_ID);
                ctx.topmost_burst_left = 0;
            }
        }

        // 4. Fullscreen safety fallback timer (EVENT_SYSTEM_FOREGROUND handles app switch in <1ms;
        // sparse 2.5s check catches in-window fullscreen toggles like YouTube 'F' key)
        let want_fs = ctx.ui.config.fullscreen_auto_hide && ctx.visible;
        if want_fs && !ctx.fullscreen_timer_on {
            let _ = SetTimer(ctx.hwnd, TIMER_FULLSCREEN_ID, 2_500, None);
            ctx.fullscreen_timer_on = true;
        } else if !want_fs && ctx.fullscreen_timer_on {
            let _ = KillTimer(ctx.hwnd, TIMER_FULLSCREEN_ID);
            ctx.fullscreen_timer_on = false;
        }

        // 5. Hybrid in-game / elevated-app hover watchdog (handles games & Admin windows that block
        // WM_INPUT via UIPI or exclusive Raw Input â€” 120ms when idle -> 0.00% CPU, 16ms when active!)
        let want_guard_ms = if ctx.visible && !ctx.hidden_by_fullscreen {
            if ctx.hover_guard_ms == 16 { 16 } else { 120 }
        } else {
            0
        };
        if want_guard_ms == 0 {
            if ctx.hover_guard_ms != 0 {
                let _ = KillTimer(ctx.hwnd, TIMER_FALLBACK_HIT_ID);
                ctx.hover_guard_ms = 0;
            }
        } else if ctx.hover_guard_ms != want_guard_ms {
            let _ = SetTimer(ctx.hwnd, TIMER_FALLBACK_HIT_ID, want_guard_ms, None);
            ctx.hover_guard_ms = want_guard_ms;
        }

        // 5b. Unregister global mouse Raw Input when hidden/fullscreen so 1000-4000Hz gaming mice
        // never wake our UI thread while the Island is hidden!
        let want_raw_mouse = ctx.visible && !ctx.hidden_by_fullscreen;
        if want_raw_mouse != ctx.raw_mouse_registered {
            let rid = RAWINPUTDEVICE {
                usUsagePage: 0x01,
                usUsage: 0x02,
                dwFlags: if want_raw_mouse {
                    RIDEV_INPUTSINK
                } else {
                    RIDEV_REMOVE
                },
                hwndTarget: if want_raw_mouse {
                    ctx.hwnd
                } else {
                    HWND::default()
                },
            };
            if RegisterRawInputDevices(&[rid], std::mem::size_of::<RAWINPUTDEVICE>() as u32).is_ok()
            {
                ctx.raw_mouse_registered = want_raw_mouse;
            }
        }

        // 6. Laptop LCD brightness HUD monitor (ONLY on laptops with \\.\LCD + show_system_huds; 0 timers on desktops!)
        let want_bright = ctx.has_laptop_lcd && ctx.ui.config.show_system_huds && ctx.visible;
        if want_bright && !ctx.brightness_timer_on {
            let _ = SetTimer(ctx.hwnd, TIMER_BRIGHTNESS_ID, 450, None);
            ctx.brightness_timer_on = true;
        } else if !want_bright && ctx.brightness_timer_on {
            let _ = KillTimer(ctx.hwnd, TIMER_BRIGHTNESS_ID);
            ctx.brightness_timer_on = false;
        }
    }
}

/// Positions the native canvas window for preset or custom free-drag coordinates on any monitor.
/// Returns `(phys_w, phys_h, expand_up, anchor_align, win_rect, monitor_dpi)`.
fn position_window(hwnd: HWND, cfg: &AppConfig, fallback_dpi: f32) -> (u32, u32, bool, u8, RECT, f32) {
    let (mon, work, mon_dpi) = if cfg.dock_position == "custom" {
        if let (Some(sx), Some(sy)) = (cfg.custom_screen_x, cfg.custom_screen_y) {
            get_monitor_info_for_point(POINT { x: sx, y: sy }, fallback_dpi)
        } else {
            get_primary_monitor_info(fallback_dpi)
        }
    } else if let (Some(mx), Some(my)) = (cfg.monitor_anchor_x, cfg.monitor_anchor_y) {
        get_monitor_info_for_point(POINT { x: mx, y: my }, fallback_dpi)
    } else {
        get_primary_monitor_info(fallback_dpi)
    };

    let scale = (mon_dpi / 96.0).max(1.0);
    let phys_w = (CANVAS_W * scale).round() as i32;
    let phys_h = (CANVAS_H * scale).round() as i32;
    let mon_w = mon.right - mon.left;
    let mon_h = mon.bottom - mon.top;
    let mon_w_dip = (mon_w as f32 / scale).max(320.0);
    let mon_h_dip = (mon_h as f32 / scale).max(320.0);

    let taskbar_h = (mon.bottom - work.bottom).max((48.0 * scale).round() as i32);
    let pill_h_px = (36.0 * cfg.scale.clamp(0.85, 1.25) * scale).round() as i32;
    let pad_top_px = (12.0 * scale).round() as i32;
    let bottom_anchor_px = ((CANVAS_H - BOTTOM_PAD) * scale).round() as i32;

    let top_y_px = if cfg.island_shape == "notch" {
        mon.top
    } else {
        mon.top + (10.0 * scale).round() as i32 - pad_top_px
    };

    let (final_x, final_y, expand_up, anchor_align) = match cfg.dock_position.as_str() {
        "taskbar-left" => {
            let taskbar_top = mon.bottom - taskbar_h;
            let pill_bottom = taskbar_top + (taskbar_h + pill_h_px) / 2;
            (mon.left, pill_bottom - bottom_anchor_px, true, 0u8)
        }
        "top-left" => (mon.left, top_y_px, false, 0u8),
        "top-right" => (mon.right - phys_w, top_y_px, false, 2u8),
        "custom"
            if (cfg.custom_screen_x.is_some() && cfg.custom_screen_y.is_some())
                || (cfg.custom_x >= 0 && cfg.custom_y >= 0) =>
        {
            let (raw_cx_dip, raw_cy_dip) =
                if let (Some(sx), Some(sy)) = (cfg.custom_screen_x, cfg.custom_screen_y) {
                    (
                        (sx - mon.left) as f32 / scale,
                        (sy - mon.top) as f32 / scale,
                    )
                } else {
                    (cfg.custom_x as f32, cfg.custom_y as f32)
                };
            let cx_dip = raw_cx_dip.clamp(4.0, (mon_w_dip - 4.0).max(4.0));
            let cy_dip = raw_cy_dip.clamp(4.0, (mon_h_dip - 4.0).max(4.0));
            let expand_up = cy_dip > (mon_h_dip * 0.5);
            let align = if cx_dip < mon_w_dip * 0.34 {
                0u8
            } else if cx_dip > mon_w_dip * 0.66 {
                2u8
            } else {
                1u8
            };
            let wx = match align {
                0 => mon.left + ((cx_dip - 12.0) * scale).round() as i32,
                2 => mon.left + ((cx_dip - (CANVAS_W - 12.0)) * scale).round() as i32,
                _ => mon.left + ((cx_dip - CANVAS_W * 0.5) * scale).round() as i32,
            };
            let wy = if expand_up {
                mon.top + ((cy_dip - (CANVAS_H - BOTTOM_PAD)) * scale).round() as i32
            } else {
                mon.top + ((cy_dip - 12.0) * scale).round() as i32
            };
            (wx, wy, expand_up, align)
        }
        _ => (mon.left + (mon_w - phys_w) / 2, top_y_px, false, 1u8),
    };

    let (final_x, final_y) = clamp_window_to_monitor(final_x, final_y, phys_w, phys_h, mon);

    unsafe {
        let _ = SetWindowPos(
            hwnd,
            HWND_TOPMOST,
            final_x,
            final_y,
            phys_w,
            phys_h,
            SWP_NOACTIVATE | SWP_FRAMECHANGED | SWP_NOOWNERZORDER,
        );
    }
    let rect = RECT {
        left: final_x,
        top: final_y,
        right: final_x + phys_w,
        bottom: final_y + phys_h,
    };
    (phys_w as u32, phys_h as u32, expand_up, anchor_align, rect, mon_dpi)
}

/// Finalizes a free-drag drop across any connected monitor (including negative virtual coordinates,
/// portrait monitors, and mixed-DPI setups): saves the exact virtual-screen anchor to config.json,
/// adapts DPI & refresh rate for the target monitor, and updates expand direction without jumping.
fn finalize_drag_drop(ctx: &mut AppContext) {
    let old_scale = (ctx.dpi / 96.0).max(1.0);
    let mut rc = RECT::default();
    unsafe {
        if GetWindowRect(ctx.hwnd, &mut rc).is_err() {
            return;
        }
    }

    let cap = ctx.ui.capsule_rect;
    let cap_cx_px = rc.left as f32 + (cap.x + cap.w * 0.5) * old_scale;
    let cap_cy_px = rc.top as f32 + (cap.y + cap.h * 0.5) * old_scale;
    let target_pt = POINT {
        x: cap_cx_px.round() as i32,
        y: cap_cy_px.round() as i32,
    };

    let (mon, work, new_dpi) = get_monitor_info_for_point(target_pt, ctx.dpi);
    let new_scale = (new_dpi / 96.0).max(1.0);
    let mon_w_dip = ((mon.right - mon.left) as f32 / new_scale).max(320.0);
    let mon_h_dip = ((mon.bottom - mon.top) as f32 / new_scale).max(320.0);
    let work_bottom_dip = ((work.bottom - mon.top) as f32 / new_scale).clamp(120.0, mon_h_dip);

    let cap_cx_dip = (cap_cx_px - mon.left as f32) / new_scale;
    let cap_cy_dip = (cap_cy_px - mon.top as f32) / new_scale;
    let cap_left = cap_cx_dip - cap.w * 0.5;
    let cap_top = cap_cy_dip - cap.h * 0.5;

    let mut c_left = cap_left.clamp(4.0, (mon_w_dip - cap.w - 4.0).max(4.0));
    let mut c_top = cap_top.clamp(4.0, (mon_h_dip - cap.h - 4.0).max(4.0));

    let shift_held = unsafe { GetAsyncKeyState(VK_SHIFT.0 as i32) } < 0;
    if ctx.ui.config.magnetic_snap && !shift_held {
        let snap = crate::ui::compute_magnetic_snap(
            c_left,
            c_top,
            cap.w,
            cap.h,
            mon_w_dip,
            mon_h_dip,
            work_bottom_dip,
            ctx.ui.config.island_shape == "notch",
            24.0,
        );
        if let Some(preset) = snap.preset {
            ctx.ui.config.dock_position = preset.to_string();
            ctx.ui.config.monitor_anchor_x = Some((mon.left + mon.right) / 2);
            ctx.ui.config.monitor_anchor_y = Some((mon.top + mon.bottom) / 2);
            let _ = config::save_config(&ctx.ui.config);

            let (_, _, expand_up, align, rect, actual_dpi) =
                position_window(ctx.hwnd, &ctx.ui.config, new_dpi);
            ctx.dpi = actual_dpi;
            ctx.win_rect = rect;
            ctx.ui.set_anchor(expand_up, align);
            refresh_monitor_hz(ctx);
            sync_timers(ctx);
            return;
        }
        c_left = snap.left.clamp(4.0, (mon_w_dip - cap.w - 4.0).max(4.0));
        c_top = snap.top.clamp(0.0, (mon_h_dip - cap.h - 2.0).max(4.0));
    }
    let c_right = c_left + cap.w;
    let c_bottom = c_top + cap.h;
    let c_cx = c_left + cap.w * 0.5;
    let c_cy = c_top + cap.h * 0.5;

    let expand_up = c_cy > mon_h_dip * 0.5;
    let align = if c_cx < mon_w_dip * 0.34 {
        0u8
    } else if c_cx > mon_w_dip * 0.66 {
        2u8
    } else {
        1u8
    };

    let anchor_x_dip = match align {
        0 => c_left,
        2 => c_right,
        _ => c_cx,
    };
    let anchor_y_dip = if expand_up { c_bottom } else { c_top };
    let anchor_x_px = mon.left + (anchor_x_dip * new_scale).round() as i32;
    let anchor_y_px = mon.top + (anchor_y_dip * new_scale).round() as i32;

    ctx.ui.config.dock_position = "custom".to_string();
    ctx.ui.config.custom_x = anchor_x_dip.round() as i32;
    ctx.ui.config.custom_y = anchor_y_dip.round() as i32;
    ctx.ui.config.custom_screen_x = Some(anchor_x_px);
    ctx.ui.config.custom_screen_y = Some(anchor_y_px);
    ctx.ui.config.monitor_anchor_x = Some((mon.left + mon.right) / 2);
    ctx.ui.config.monitor_anchor_y = Some((mon.top + mon.bottom) / 2);
    let _ = config::save_config(&ctx.ui.config);

    ctx.dpi = new_dpi;
    ctx.ui.set_anchor(expand_up, align);
    let new_cap = ctx.ui.capsule_rect;
    let new_win_x = mon.left + ((c_left - new_cap.x) * new_scale).round() as i32;
    let new_win_y = mon.top + ((c_top - new_cap.y) * new_scale).round() as i32;
    let new_phys_w = (CANVAS_W * new_scale).round() as i32;
    let new_phys_h = (CANVAS_H * new_scale).round() as i32;
    let (new_win_x, new_win_y) =
        clamp_window_to_monitor(new_win_x, new_win_y, new_phys_w, new_phys_h, mon);
    unsafe {
        let _ = SetWindowPos(
            ctx.hwnd,
            HWND_TOPMOST,
            new_win_x,
            new_win_y,
            new_phys_w,
            new_phys_h,
            SWP_NOACTIVATE | SWP_NOOWNERZORDER,
        );
    }
    ctx.win_rect = RECT {
        left: new_win_x,
        top: new_win_y,
        right: new_win_x + new_phys_w,
        bottom: new_win_y + new_phys_h,
    };
    refresh_monitor_hz(ctx);
    sync_timers(ctx);
}

fn set_click_through(hwnd: HWND, ignore: bool) {
    unsafe {
        let ex = GetWindowLongW(hwnd, GWL_EXSTYLE);
        let base = (ex & !(WS_EX_APPWINDOW.0 as i32))
            | (WS_EX_TOOLWINDOW.0 as i32)
            | (WS_EX_TOPMOST.0 as i32)
            | (WS_EX_NOREDIRECTIONBITMAP.0 as i32);
        let next = if ignore {
            base | (WS_EX_TRANSPARENT.0 as i32) | (WS_EX_LAYERED.0 as i32)
        } else {
            base & !((WS_EX_TRANSPARENT.0 as i32) | (WS_EX_LAYERED.0 as i32))
        };
        if next != ex {
            SetWindowLongW(hwnd, GWL_EXSTYLE, next);
        }
    }
}

fn set_window_focusable(hwnd: HWND, focusable: bool) {
    unsafe {
        let ex = GetWindowLongW(hwnd, GWL_EXSTYLE);
        let cleaned = (ex & !(WS_EX_APPWINDOW.0 as i32))
            | (WS_EX_TOOLWINDOW.0 as i32)
            | (WS_EX_NOREDIRECTIONBITMAP.0 as i32);
        let next = if focusable {
            cleaned & !(WS_EX_NOACTIVATE.0 as i32)
        } else {
            cleaned | (WS_EX_NOACTIVATE.0 as i32)
        };
        SetWindowLongW(hwnd, GWL_EXSTYLE, next);
        if focusable {
            let _ = SetForegroundWindow(hwnd);
        }
    }
}

fn sync_search_hotkey(hwnd: HWND, hotkey_cfg: &str, registered: &mut bool) {
    unsafe {
        if *registered {
            let _ = UnregisterHotKey(hwnd, HOTKEY_SEARCH_ID);
            *registered = false;
        }
        let spec = match hotkey_cfg.trim().to_ascii_lowercase().as_str() {
            "none" | "off" => None,
            "alt+s" => Some((MOD_ALT | MOD_NOREPEAT, 0x53u32)),
            "ctrl+space" => Some((MOD_CONTROL | MOD_NOREPEAT, VK_SPACE.0 as u32)),
            "alt+space" => Some((MOD_ALT | MOD_NOREPEAT, VK_SPACE.0 as u32)),
            _ => Some((MOD_ALT | MOD_SHIFT | MOD_NOREPEAT, VK_SPACE.0 as u32)),
        };
        if let Some((mods, vk)) = spec {
            *registered = RegisterHotKey(hwnd, HOTKEY_SEARCH_ID, mods, vk).is_ok();
        }
    }
}

fn apply_ghost_mode(hwnd: HWND, ghost: bool) {
    unsafe {
        let affinity = if ghost {
            WDA_EXCLUDEFROMCAPTURE
        } else {
            WDA_NONE
        };
        let _ = SetWindowDisplayAffinity(hwnd, affinity);
    }
}

/// Evaluates pointer hit-testing directly on the UI thread with ZERO background polling thread,
/// ZERO Mutex locks, and ZERO PostMessageW hops!
/// Returns `true` if the cursor moved since the previous check.
fn evaluate_hover_from_cursor(ctx: &mut AppContext, force: bool) -> bool {
    if ctx.drag.armed || ctx.drag.active {
        if ctx.click_through {
            set_click_through(ctx.hwnd, false);
            ctx.click_through = false;
        }
        return false;
    }
    if !ctx.visible || ctx.hidden_by_fullscreen {
        return false;
    }

    let now = Instant::now();
    if !force {
        let min_us = if ctx.cursor_in_halo {
            let hz = ctx.perf.hit_test_hz.load(Ordering::Relaxed).clamp(30, 500) as u64;
            (1_000_000 / hz).max(1_800)
        } else {
            20_000 // Cap high-polling 4000Hz gaming mice to <=50 checks/sec when far from Island
        };
        if (now.duration_since(ctx.last_hit_check).as_micros() as u64) < min_us {
            return false;
        }
    }
    ctx.last_hit_check = now;

    let mut pt = POINT::default();
    if unsafe { GetCursorPos(&mut pt).is_err() } {
        return false;
    }
    let moved = ctx.last_cursor_pt != Some((pt.x, pt.y));
    if !force && !moved {
        return false;
    }
    ctx.last_cursor_pt = Some((pt.x, pt.y));

    let scale = (ctx.dpi as f64 / 96.0).max(1.0);
    let halo = (140.0 * scale) as i32;
    let wr = ctx.win_rect;
    let in_halo = pt.x >= (wr.left - halo)
        && pt.x <= (wr.right + halo)
        && pt.y >= (wr.top - halo)
        && pt.y <= (wr.bottom + halo);
    ctx.cursor_in_halo = in_halo;

    // When bottom-docked over the Taskbar, ensure the pill pops above Shell_TrayWnd as soon as
    // the cursor approaches the halo (so the Taskbar never hides collapsed pills or buttons).
    if in_halo && ctx.ui.expand_up {
        ensure_above_taskbar(ctx.hwnd, false);
    }

    let inside = if in_halo {
        let cap = ctx.ui.hover_hit_rect();
        let lx = (pt.x - wr.left) as f64 / scale;
        let ly = (pt.y - wr.top) as f64 / scale;
        let pad = 2.0;
        lx >= (cap.x as f64 - pad)
            && lx <= ((cap.x + cap.w) as f64 + pad)
            && ly >= (cap.y as f64 - pad)
            && ly <= ((cap.y + cap.h) as f64 + pad)
    } else {
        false
    };

    let ctrl_now = unsafe { GetAsyncKeyState(VK_CONTROL.0 as i32) } < 0;
    ctx.ctrl_held = ctrl_now;
    let pass_through =
        ctx.ui.config.ctrl_click_through && ctrl_now && inside && !ctx.ui.show_studio();
    if ctx.ui.ctrl_passthrough != pass_through {
        ctx.ui.ctrl_passthrough = pass_through;
        ctx.ui.dirty = true;
    }

    let should_ignore = !inside || pass_through;
    if ctx.click_through != should_ignore {
        set_click_through(ctx.hwnd, should_ignore);
        ctx.click_through = should_ignore;
        if inside && !pass_through {
            // Reinforce TOPMOST when entering Island so borderless games never steal hover/clicks,
            // while avoiding unnecessary Z-order nudges when already above our Taskbar owner.
            let has_owner = !ctx.taskbar_owner.is_invalid();
            ensure_above_taskbar(ctx.hwnd, !has_owner);
            ctx.ui.on_hover_enter();
        } else {
            ctx.ui.on_hover_leave();
        }
    }
    moved
}

fn set_hover_guard_ms(ctx: &mut AppContext, ms: u32) {
    if ctx.hover_guard_ms != ms {
        ctx.hover_guard_ms = ms;
        unsafe {
            if ms == 0 {
                let _ = KillTimer(ctx.hwnd, TIMER_FALLBACK_HIT_ID);
            } else {
                let _ = SetTimer(ctx.hwnd, TIMER_FALLBACK_HIT_ID, ms, None);
            }
        }
    }
}

fn check_fullscreen_state(ctx: &mut AppContext) {
    if !ctx.visible || ctx.ui.settings_open || ctx.drag.active {
        return;
    }
    let should_hide =
        ctx.ui.config.fullscreen_auto_hide && system::is_fullscreen_app_active(ctx.hwnd);
    if should_hide && !ctx.hidden_by_fullscreen {
        ctx.hidden_by_fullscreen = true;
        if !ctx.ui.config.keep_expanded {
            ctx.ui.expanded = false;
        }
        ctx.ui.audio_picker_open = false;
        unsafe {
            let _ = ShowWindow(ctx.hwnd, SW_HIDE);
        }
        sync_timers(ctx);
    } else if !should_hide && ctx.hidden_by_fullscreen {
        ctx.hidden_by_fullscreen = false;
        if ctx.ui.config.keep_expanded {
            ctx.ui.expanded = true;
        }
        unsafe {
            let _ = ShowWindow(ctx.hwnd, SW_SHOWNOACTIVATE);
        }
        ctx.ui.dirty = true;
        sync_timers(ctx);
    }
}

/// Event-driven WinEventHook callback fired instantly (<1ms) on foreground changes and shell menu
/// dismissals: posts an asynchronous check to our UI queue and returns immediately so Alt+Tab
/// (especially from Chromium/Chrome) NEVER experiences synchronous DWM or Z-order stalls!
unsafe extern "system" fn win_event_proc(
    _hook: HWINEVENTHOOK,
    event: u32,
    _hwnd: HWND,
    _id_object: i32,
    _id_child: i32,
    _event_thread: u32,
    _event_time: u32,
) {
    if event != EVENT_SYSTEM_FOREGROUND && event != EVENT_SYSTEM_MENUPOPUPEND {
        return;
    }
    let target_hwnd = with_ctx(|ctx| ctx.hwnd);
    if let Some(hwnd) = target_hwnd {
        let _ = PostMessageW(hwnd, WM_APP_FOREGROUND_CHECK, WPARAM(event as usize), LPARAM(0));
    }
}

fn sync_lyrics_request(ctx: &mut AppContext) {
    if ctx.ui.config.show_lyrics
        && ctx.ui.media.has_session
        && !ctx.ui.media.title.trim().is_empty()
    {
        let tab_title = ctx
            .ui
            .media
            .browser_tab_hint
            .as_ref()
            .map(|h| h.tab_title.as_str())
            .filter(|s| !s.is_empty());
        let source_hint_owned: std::borrow::Cow<'_, str> = match tab_title {
            Some(t) if t.to_ascii_lowercase().contains("youtube") => std::borrow::Cow::Borrowed(t),
            Some(t) => std::borrow::Cow::Owned(format!("{t} | {}", ctx.ui.media.app_name)),
            None => std::borrow::Cow::Borrowed(&ctx.ui.media.app_name),
        };
        let source_hint = source_hint_owned.as_ref();
        let video_id = ctx
            .ui
            .media
            .browser_tab_hint
            .as_ref()
            .and_then(|h| h.video_id.as_deref());
        ctx.lyrics_ctrl.request(
            &ctx.ui.media.title,
            &ctx.ui.media.artist,
            &ctx.ui.media.album,
            ctx.ui.media.duration_secs,
            source_hint,
            video_id,
        );
    } else {
        ctx.lyrics_ctrl.clear();
    }
}

fn apply_effects(ctx: &mut AppContext, effects: Vec<UiEffect>) {
    for eff in effects {
        match eff {
            UiEffect::SaveConfig => {
                let _ = config::save_config(&ctx.ui.config);
                ctx.perf.update_from_config(&ctx.ui.config);
                ctx.ui.hardware = ctx.perf.profile(&ctx.ui.config);
                let prev_sys = ctx
                    .sys_ctrl
                    .active_flag
                    .swap(ctx.ui.config.show_sys_stats, Ordering::Relaxed);
                let prev_bat = ctx
                    .sys_ctrl
                    .battery_flag
                    .swap(ctx.ui.config.show_battery, Ordering::Relaxed);
                let prev_priv = ctx
                    .sys_ctrl
                    .privacy_flag
                    .swap(ctx.ui.config.show_privacy_dots, Ordering::Relaxed);
                let prev_notif = ctx
                    .notif_ctrl
                    .enabled_flag
                    .swap(ctx.ui.config.show_notifications, Ordering::Relaxed);
                if prev_notif != ctx.ui.config.show_notifications {
                    let _ = ctx.notif_ctrl.wake_tx.send(NotifWake::ConfigChanged);
                }
                ctx.media_ctrl
                    .set_web_browsing_mode(ctx.ui.config.web_browsing_mode);
                ctx.media_ctrl
                    .set_spotify_client_id(&ctx.ui.config.spotify_client_id);
                if (ctx.ui.config.show_sys_stats && !prev_sys)
                    || (ctx.ui.config.show_battery && !prev_bat)
                    || (ctx.ui.config.show_privacy_dots && !prev_priv)
                {
                    ctx.sys_ctrl.trigger_refresh();
                }
                if !ctx.ui.config.fullscreen_auto_hide && ctx.hidden_by_fullscreen && ctx.visible {
                    ctx.hidden_by_fullscreen = false;
                    unsafe {
                        let _ = ShowWindow(ctx.hwnd, SW_SHOWNOACTIVATE);
                    }
                }
                sync_lyrics_request(ctx);
                sync_timers(ctx);
            }
            UiEffect::RepositionWindow => {
                // Keep preset dock positions on the monitor the Island currently lives on
                if ctx.ui.config.dock_position != "custom" {
                    let hmon = unsafe { MonitorFromWindow(ctx.hwnd, MONITOR_DEFAULTTONEAREST) };
                    let (mon, _, _) = get_monitor_info_from_handle(hmon, ctx.dpi);
                    ctx.ui.config.monitor_anchor_x = Some((mon.left + mon.right) / 2);
                    ctx.ui.config.monitor_anchor_y = Some((mon.top + mon.bottom) / 2);
                    let _ = config::save_config(&ctx.ui.config);
                }
                let (_, _, expand_up, align, rect, actual_dpi) =
                    position_window(ctx.hwnd, &ctx.ui.config, ctx.dpi);
                ctx.dpi = actual_dpi;
                ctx.win_rect = rect;
                ctx.ui.set_anchor(expand_up, align);
                refresh_monitor_hz(ctx);
                sync_timers(ctx);
            }
            UiEffect::SetFocusable(f) => {
                set_window_focusable(ctx.hwnd, f);
            }
            UiEffect::MediaCmd(cmd) => {
                ctx.media_ctrl.send(cmd);
            }
            UiEffect::SetVolume(lvl) => {
                if let Ok(next) = audio::set_volume(lvl) {
                    ctx.ui.volume = next;
                }
            }
            UiEffect::AdjustVolume(delta) => {
                if let Ok(next) = audio::adjust_volume(delta) {
                    ctx.ui.on_volume_external(next);
                }
            }
            UiEffect::ToggleMute => {
                if let Ok(next) = audio::toggle_mute() {
                    ctx.ui.volume = next;
                }
            }
            UiEffect::RefreshAudioDevices => {
                let devs = audio::list_output_devices();
                if let Ok(mut g) = ctx.audio_devices_latest.lock() {
                    *g = devs.clone();
                }
                ctx.ui.audio_devices = devs;
            }
            UiEffect::SetAudioOutputDevice(id) => {
                let hwnd_raw = ctx.hwnd.0 as isize;
                let devs_ref = ctx.audio_devices_latest.clone();
                let vol_ref = ctx.volume_latest.clone();
                let _ = std::thread::Builder::new()
                    .name("audio-switch".to_string())
                    .stack_size(256 * 1024)
                    .spawn(move || {
                        let _ = audio::set_default_output_device(&id);
                        let devs = audio::list_output_devices();
                        if let Ok(mut g) = devs_ref.lock() {
                            *g = devs;
                        }
                        if let Ok(v) = audio::get_volume() {
                            if let Ok(mut g) = vol_ref.lock() {
                                *g = v;
                            }
                        }
                        unsafe {
                            let _ = PostMessageW(
                                HWND(hwnd_raw as *mut _),
                                WM_APP_AUDIO_DEVICES,
                                WPARAM(0),
                                LPARAM(0),
                            );
                            let _ = PostMessageW(
                                HWND(hwnd_raw as *mut _),
                                WM_APP_VOLUME,
                                WPARAM(0),
                                LPARAM(0),
                            );
                        }
                    });
            }
            UiEffect::ApplyGhostMode(on) => {
                apply_ghost_mode(ctx.hwnd, on);
            }
            UiEffect::ApplyStartWithWindows(on) => {
                let _ = system::set_start_with_windows(on);
                ctx.ui.config.start_with_windows = system::is_start_with_windows();
            }
            UiEffect::ActivateNotification {
                target_hwnd,
                app_match_hint,
            } => {
                notifications::activate_notification_target(target_hwnd, &app_match_hint);
            }
            UiEffect::ActivateMediaSource => {
                if ctx.ui.media.has_session {
                    notifications::activate_media_target(
                        &ctx.ui.media.raw_app_id,
                        &ctx.ui.media.app_name,
                        &ctx.ui.media.title,
                        &ctx.ui.media.artist,
                        &ctx.ui.media.album,
                        ctx.ui.media.is_playing,
                        ctx.ui.media.browser_tab_hint.clone(),
                    );
                }
            }
            UiEffect::OpenFilePath(path) => {
                system::open_file_path(&path);
            }
            UiEffect::StartFileDragOut(path) => {
                ctx.pending_drag_out_path = Some(path);
            }
            UiEffect::TrimRam => {
                ctx.pending_gpu_trim = true;
                ctx.pending_manual_trim = ctx.ui.expanded;
            }
            UiEffect::ResetConfig => {
                let mut def = AppConfig::default();
                let _ = system::set_start_with_windows(false);
                def.start_with_windows = false;
                let _ = config::save_config(&def);
                ctx.ui.config = def;
                crate::spotify_auth::disconnect();
                ctx.ui.spotify_connected = false;
                ctx.ui.spotify_liked_local = None;
                sync_search_hotkey(
                    ctx.hwnd,
                    &ctx.ui.config.search_hotkey,
                    &mut ctx.hotkey_registered,
                );
                apply_ghost_mode(ctx.hwnd, false);
                ctx.sys_ctrl
                    .active_flag
                    .store(ctx.ui.config.show_sys_stats, Ordering::Relaxed);
                ctx.sys_ctrl
                    .battery_flag
                    .store(ctx.ui.config.show_battery, Ordering::Relaxed);
                ctx.sys_ctrl
                    .privacy_flag
                    .store(ctx.ui.config.show_privacy_dots, Ordering::Relaxed);
                ctx.notif_ctrl
                    .enabled_flag
                    .store(ctx.ui.config.show_notifications, Ordering::Relaxed);
                let _ = ctx.notif_ctrl.wake_tx.send(NotifWake::ConfigChanged);
                ctx.sys_ctrl.trigger_refresh();
                ctx.perf.update_from_config(&ctx.ui.config);
                ctx.ui.hardware = ctx.perf.profile(&ctx.ui.config);
                let (_, _, expand_up, align, rect, actual_dpi) =
                    position_window(ctx.hwnd, &ctx.ui.config, ctx.dpi);
                ctx.dpi = actual_dpi;
                ctx.win_rect = rect;
                ctx.ui.set_anchor(expand_up, align);
                refresh_monitor_hz(ctx);
                sync_timers(ctx);
            }
            UiEffect::PasteFocusedField => {
                if let Some(text) = search::get_clipboard_text() {
                    ctx.ui.paste_into_focused_field(&text);
                }
            }
            UiEffect::CopyText(text) => {
                let _ = search::set_clipboard_text(&text, ctx.hwnd.0 as isize);
            }
            UiEffect::SpotifyConnect => {
                let cid = if ctx.ui.focused_field == Some(crate::ui::FieldId::SpotifyClientId) {
                    ctx.ui.edit_buffer.trim().to_string()
                } else {
                    ctx.ui.config.spotify_client_id.trim().to_string()
                };
                if !cid.is_empty() {
                    ctx.ui.config.spotify_client_id = cid.clone();
                    ctx.ui.focused_field = None;
                    let _ = config::save_config(&ctx.ui.config);
                    ctx.media_ctrl.set_spotify_client_id(&cid);
                    let hwnd_raw = ctx.hwnd.0 as isize;
                    crate::spotify_auth::start_oauth_login(
                        cid,
                        Box::new(move |_| unsafe {
                            let _ = PostMessageW(
                                HWND(hwnd_raw as *mut _),
                                WM_APP_SPOTIFY_AUTH,
                                WPARAM(0),
                                LPARAM(0),
                            );
                        }),
                    );
                }
            }
            UiEffect::SpotifyDisconnect => {
                crate::spotify_auth::disconnect();
                ctx.ui.spotify_connected = false;
                ctx.ui.spotify_liked_local = None;
                ctx.ui.dirty = true;
            }
            UiEffect::SearchMusic { query, target } => {
                ctx.search_ctrl
                    .request(&query, target, &ctx.ui.config.spotify_client_id);
            }
            UiEffect::PlaySearchedTrack {
                track,
                target,
                from_playlist,
            } => {
                let restore = ctx.prev_foreground_hwnd.0 as isize;
                search::play_music_track(
                    track,
                    target,
                    ctx.ui.config.spotify_client_id.clone(),
                    ctx.ui.media.browser_tab_hint.clone(),
                    restore,
                    from_playlist,
                );
            }
            UiEffect::QueueSearchedTrack(track) => {
                search::queue_music_track(track, ctx.ui.config.spotify_client_id.clone());
            }
            UiEffect::ApplySearchHotkey => {
                sync_search_hotkey(
                    ctx.hwnd,
                    &ctx.ui.config.search_hotkey,
                    &mut ctx.hotkey_registered,
                );
            }
            UiEffect::OpenYtExtensionFolder => {
                crate::browser_bridge::open_extension_folder(ctx.hwnd.0 as isize);
            }
            UiEffect::SavePlaylist => {
                let _ = config::save_playlist(&ctx.ui.playlist);
            }
            UiEffect::PauseBrowserExtension => {
                let _ = crate::browser_bridge::send_pause();
            }
        }
    }
}

fn mouse_xy(lparam: LPARAM, dpi: f32) -> (f32, f32) {
    let x_px = (lparam.0 & 0xFFFF) as i16 as f32;
    let y_px = ((lparam.0 >> 16) & 0xFFFF) as i16 as f32;
    let scale = (dpi / 96.0).max(1.0);
    (x_px / scale, y_px / scale)
}

unsafe extern "system" fn wnd_proc(
    hwnd: HWND,
    msg: u32,
    wparam: WPARAM,
    lparam: LPARAM,
) -> LRESULT {
    match msg {
        WM_INPUT => {
            with_ctx(|ctx| {
                ctx.last_raw_input_at = Instant::now();
                let caps_now = (GetKeyState(VK_CAPITAL.0 as i32) & 1) != 0;
                if caps_now != ctx.caps_lock_on {
                    ctx.caps_lock_on = caps_now;
                    ctx.ui.on_system_hud(SystemHudKind::CapsLock(caps_now));
                }
                let num_now = (GetKeyState(VK_NUMLOCK.0 as i32) & 1) != 0;
                if num_now != ctx.num_lock_on {
                    ctx.num_lock_on = num_now;
                    ctx.ui.on_system_hud(SystemHudKind::NumLock(num_now));
                }
                let ctrl_now = GetAsyncKeyState(VK_CONTROL.0 as i32) < 0;
                let ctrl_changed = ctrl_now != ctx.ctrl_held;
                evaluate_hover_from_cursor(ctx, ctrl_changed);
                if ctx.hover_guard_ms == 16 {
                    set_hover_guard_ms(ctx, 120);
                }
            });
            DefWindowProcW(hwnd, msg, wparam, lparam)
        }
        WM_DROPFILES => {
            let hdrop = HDROP(wparam.0 as *mut _);
            let count = DragQueryFileW(hdrop, 0xFFFF_FFFF, None);
            let mut dropped = Vec::with_capacity(count as usize);
            let mut buf = vec![0u16; 512];
            for i in 0..count {
                let len = DragQueryFileW(hdrop, i, Some(&mut buf)) as usize;
                if len > 0 && len < buf.len() {
                    if let Ok(path) = String::from_utf16(&buf[..len]) {
                        dropped.push(path);
                    }
                }
            }
            DragFinish(hdrop);
            if !dropped.is_empty() {
                with_ctx(|ctx| {
                    let eff = ctx.ui.on_files_dropped(dropped);
                    apply_effects(ctx, eff);
                    evaluate_hover_from_cursor(ctx, true);
                    sync_timers(ctx);
                });
            }
            LRESULT(0)
        }
        WM_DEVICECHANGE => {
            if wparam.0 == DBT_DEVICEARRIVAL || wparam.0 == DBT_DEVICEREMOVECOMPLETE {
                with_ctx(|ctx| {
                    if ctx.ui.config.show_system_huds
                        && ctx.last_device_hud_at.elapsed().as_millis() >= 1_500
                    {
                        ctx.last_device_hud_at = Instant::now();
                        let kind = if wparam.0 == DBT_DEVICEARRIVAL {
                            SystemHudKind::DeviceConnected("Device Connected".to_string())
                        } else {
                            SystemHudKind::DeviceDisconnected("Device Disconnected".to_string())
                        };
                        ctx.ui.on_system_hud(kind);
                    }
                });
            }
            LRESULT(1)
        }
        WM_MOUSEMOVE => {
            with_ctx(|ctx| {
                if ctx.drag.armed {
                    let mut pt = POINT::default();
                    if GetCursorPos(&mut pt).is_ok() {
                        let dx = pt.x - ctx.drag.start_cursor.x;
                        let dy = pt.y - ctx.drag.start_cursor.y;
                        if !ctx.drag.active
                            && !ctx.ui.config.lock_position
                            && (dx.abs() + dy.abs() > 5)
                        {
                            ctx.drag.active = true;
                            ctx.ui.hover_open_at = None;
                            // Detach Taskbar owner during free-drag across monitors
                            sync_taskbar_owner(ctx);
                        }
                        if ctx.drag.active {
                            let mut nx = ctx.drag.start_win_x + dx;
                            let mut ny = ctx.drag.start_win_y + dy;
                            let w = ctx.win_rect.right - ctx.win_rect.left;
                            let h = ctx.win_rect.bottom - ctx.win_rect.top;
                            let shift_held = GetAsyncKeyState(VK_SHIFT.0 as i32) < 0;
                            if ctx.ui.config.magnetic_snap && !shift_held {
                                let scale = (ctx.dpi / 96.0).max(1.0);
                                let cap = ctx.ui.capsule_rect;
                                let raw_cap_l = nx as f32 + cap.x * scale;
                                let raw_cap_t = ny as f32 + cap.y * scale;
                                let center_pt = POINT {
                                    x: (raw_cap_l + cap.w * 0.5 * scale).round() as i32,
                                    y: (raw_cap_t + cap.h * 0.5 * scale).round() as i32,
                                };
                                let (mon, work, mon_dpi) =
                                    get_monitor_info_for_point(center_pt, ctx.dpi);
                                let m_scale = (mon_dpi / 96.0).max(1.0);
                                let mon_w_dip = ((mon.right - mon.left) as f32 / m_scale).max(320.0);
                                let mon_h_dip = ((mon.bottom - mon.top) as f32 / m_scale).max(320.0);
                                let work_b_dip = ((work.bottom - mon.top) as f32 / m_scale)
                                    .clamp(120.0, mon_h_dip);
                                let cap_l_dip = (raw_cap_l - mon.left as f32) / m_scale;
                                let cap_t_dip = (raw_cap_t - mon.top as f32) / m_scale;
                                let snap = crate::ui::compute_magnetic_snap(
                                    cap_l_dip,
                                    cap_t_dip,
                                    cap.w,
                                    cap.h,
                                    mon_w_dip,
                                    mon_h_dip,
                                    work_b_dip,
                                    ctx.ui.config.island_shape == "notch",
                                    24.0,
                                );
                                nx = mon.left
                                    + (snap.left * m_scale - cap.x * scale).round() as i32;
                                ny = mon.top
                                    + (snap.top * m_scale - cap.y * scale).round() as i32;
                            }
                            if nx != ctx.win_rect.left || ny != ctx.win_rect.top {
                                let _ = SetWindowPos(
                                    ctx.hwnd,
                                    HWND_TOPMOST,
                                    nx,
                                    ny,
                                    0,
                                    0,
                                    SWP_NOSIZE | SWP_NOACTIVATE,
                                );
                                ctx.win_rect = RECT {
                                    left: nx,
                                    top: ny,
                                    right: nx + w,
                                    bottom: ny + h,
                                };
                            }
                            return;
                        }
                    }
                }
                let (x, y) = mouse_xy(lparam, ctx.dpi);
                let eff = ctx.ui.on_mouse_move(x, y);
                apply_effects(ctx, eff);
            });
            LRESULT(0)
        }
        WM_LBUTTONDOWN => {
            let _ = SetCapture(hwnd);
            with_ctx(|ctx| {
                let fg = GetForegroundWindow();
                if !fg.is_invalid() && fg != ctx.hwnd {
                    ctx.prev_foreground_hwnd = fg;
                }
                let (x, y) = mouse_xy(lparam, ctx.dpi);
                let (eff, can_drag) = ctx.ui.on_mouse_down(x, y);
                apply_effects(ctx, eff);
                sync_timers(ctx);
                if can_drag {
                    let mut pt = POINT::default();
                    let mut rc = RECT::default();
                    if GetCursorPos(&mut pt).is_ok() && GetWindowRect(ctx.hwnd, &mut rc).is_ok() {
                        ctx.win_rect = rc;
                        ctx.drag = DragState {
                            armed: true,
                            active: false,
                            start_cursor: pt,
                            start_win_x: rc.left,
                            start_win_y: rc.top,
                        };
                    }
                }
            });
            LRESULT(0)
        }
        WM_LBUTTONUP => {
            let _ = ReleaseCapture();
            with_ctx(|ctx| {
                if ctx.drag.armed {
                    let was_dragging = ctx.drag.active;
                    ctx.drag = DragState::default();
                    if was_dragging {
                        ctx.last_capsule_click = None;
                        finalize_drag_drop(ctx);
                    } else {
                        let mut pt = POINT::default();
                        let _ = GetCursorPos(&mut pt);
                        let now = Instant::now();
                        let is_dbl_click = ctx
                            .last_capsule_click
                            .map(|(prev_at, prev_pt, _)| {
                                now.duration_since(prev_at)
                                    <= std::time::Duration::from_millis(520)
                                    && (pt.x - prev_pt.x).abs() <= 14
                                    && (pt.y - prev_pt.y).abs() <= 14
                            })
                            .unwrap_or(false);

                        if is_dbl_click {
                            let was_collapsed =
                                ctx.last_capsule_click.map(|(_, _, c)| c).unwrap_or(false);
                            ctx.last_capsule_click = None;
                            if ctx.ui.media.has_session && !ctx.ui.show_studio() {
                                notifications::activate_media_target(
                                    &ctx.ui.media.raw_app_id,
                                    &ctx.ui.media.app_name,
                                    &ctx.ui.media.title,
                                    &ctx.ui.media.artist,
                                    &ctx.ui.media.album,
                                    ctx.ui.media.is_playing,
                                    ctx.ui.media.browser_tab_hint.clone(),
                                );
                                if was_collapsed
                                    && !ctx.ui.config.hover_to_open
                                    && !ctx.ui.config.keep_expanded
                                {
                                    ctx.ui.expanded = false;
                                    ctx.ui.dirty = true;
                                }
                            }
                        } else {
                            let was_collapsed = !ctx.ui.expanded;
                            ctx.last_capsule_click = Some((now, pt, was_collapsed));
                            ctx.ui.on_pill_click();
                        }
                    }
                    return;
                }
                ctx.last_capsule_click = None;
                let (x, _) = mouse_xy(lparam, ctx.dpi);
                let eff = ctx.ui.on_mouse_up(x);
                apply_effects(ctx, eff);
                sync_timers(ctx);
            });
            LRESULT(0)
        }
        WM_MBUTTONDOWN => {
            with_ctx(|ctx| {
                ctx.media_ctrl.send(MediaCommand::TogglePlay);
            });
            LRESULT(0)
        }
        WM_MOUSEWHEEL => {
            let delta = ((wparam.0 >> 16) & 0xFFFF) as i16 as i32;
            with_ctx(|ctx| {
                let eff = ctx.ui.on_wheel(delta);
                apply_effects(ctx, eff);
                sync_timers(ctx);
            });
            LRESULT(0)
        }
        WM_CHAR => {
            if let Some(ch) = char::from_u32(wparam.0 as u32) {
                with_ctx(|ctx| {
                    let eff = ctx.ui.on_char(ch);
                    apply_effects(ctx, eff);
                });
            }
            LRESULT(0)
        }
        WM_KEYDOWN => {
            with_ctx(|ctx| {
                if ctx.ui.search_focused {
                    let ctrl = GetAsyncKeyState(VK_CONTROL.0 as i32) < 0;
                    let shift = GetAsyncKeyState(VK_SHIFT.0 as i32) < 0;
                    let eff = ctx.ui.on_key_down(wparam.0 as u32, ctrl, shift);
                    apply_effects(ctx, eff);
                    sync_timers(ctx);
                }
            });
            DefWindowProcW(hwnd, msg, wparam, lparam)
        }
        WM_HOTKEY => {
            if wparam.0 == HOTKEY_SEARCH_ID as usize {
                with_ctx(|ctx| {
                    if ctx.ui.search_focused {
                        ctx.ui.search_focused = false;
                        if !ctx.ui.hovered && !ctx.ui.config.keep_expanded {
                            ctx.ui.expanded = false;
                        }
                        if ctx.ui.focused_field.is_none() {
                            set_window_focusable(ctx.hwnd, false);
                        }
                        ctx.ui.dirty = true;
                    } else {
                        let fg = GetForegroundWindow();
                        if !fg.is_invalid() && fg != ctx.hwnd {
                            ctx.prev_foreground_hwnd = fg;
                        }
                        if !ctx.visible || ctx.hidden_by_fullscreen {
                            let _ = ShowWindow(ctx.hwnd, SW_SHOWNOACTIVATE);
                            ctx.visible = true;
                            ctx.hidden_by_fullscreen = false;
                        }
                        ensure_above_taskbar(ctx.hwnd, true);
                        arm_topmost_burst(ctx);
                        let eff = ctx.ui.open_music_search();
                        apply_effects(ctx, eff);
                    }
                    sync_timers(ctx);
                });
            }
            LRESULT(0)
        }
        WM_ACTIVATE => {
            if (wparam.0 & 0xFFFF) == 0 {
                with_ctx(|ctx| {
                    if ctx.ui.search_focused {
                        ctx.ui.search_focused = false;
                        if ctx.ui.focused_field.is_none() {
                            set_window_focusable(ctx.hwnd, false);
                        }
                        if !ctx.ui.hovered
                            && !ctx.ui.settings_open
                            && !ctx.ui.config.keep_expanded
                            && ctx.ui.config.instant_collapse
                        {
                            ctx.ui.expanded = false;
                            ctx.ui.idle_trim_at =
                                Some(Instant::now() + std::time::Duration::from_millis(1200));
                        }
                        ctx.ui.dirty = true;
                        sync_timers(ctx);
                    }
                });
            }
            DefWindowProcW(hwnd, msg, wparam, lparam)
        }
        WM_APP_SEARCH => {
            with_ctx(|ctx| {
                if let Ok(g) = ctx.search_ctrl.latest.lock() {
                    let (ref q, ref tracks) = *g;
                    if q.trim() == ctx.ui.search_query.trim() {
                        ctx.ui.search_tracks = tracks.clone();
                        ctx.ui.search_selected = 0;
                        ctx.ui.search_scroll = 0;
                        ctx.ui.search_loading = false;
                        ctx.ui.dirty = true;
                    }
                }
            });
            LRESULT(0)
        }
        WM_APP_EXT_BRIDGE => {
            with_ctx(|ctx| {
                ctx.ui.yt_ext_connected = crate::browser_bridge::is_client_connected();
                ctx.ui.dirty = true;
            });
            LRESULT(0)
        }
        WM_APP_EXT_TRACK_ENDED => {
            with_ctx(|ctx| {
                let mut had_any = false;
                while let Some(ended_vid) = crate::browser_bridge::pop_ended_video_id() {
                    had_any = true;
                    let fx = ctx.ui.on_playlist_track_ended(ended_vid.as_deref());
                    if !fx.is_empty() {
                        apply_effects(ctx, fx);
                    }
                }
                if !had_any {
                    let fx = ctx.ui.on_playlist_track_ended(None);
                    if !fx.is_empty() {
                        apply_effects(ctx, fx);
                    }
                }
            });
            LRESULT(0)
        }
        WM_APP_MEDIA => {
            with_ctx(|ctx| {
                let next_info = ctx.media_ctrl.latest.lock().ok().map(|mut m| {
                    let mut info = m.clone();
                    // Consume raw bytes immediately so `latest` holds ZERO compressed image RAM!
                    info.thumbnail_bytes = m.thumbnail_bytes.take();
                    info
                });
                if let Some(info) = next_info {
                    if !info.has_session || info.thumbnail_id == 0 {
                        ctx.ui.art = None;
                        ctx.ui.art_id = 0;
                    }
                    ctx.ui.on_media_update(info);
                    let extra_fx = ctx.ui.take_pending_playlist_effects();
                    if !extra_fx.is_empty() {
                        apply_effects(ctx, extra_fx);
                    }
                    sync_lyrics_request(ctx);
                }
            });
            LRESULT(0)
        }
        WM_APP_LYRICS => {
            with_ctx(|ctx| {
                if let Ok(lyr) = ctx.lyrics_ctrl.latest.lock() {
                    let data = lyr.clone();
                    drop(lyr);
                    ctx.ui.on_lyrics_update(data);
                }
            });
            LRESULT(0)
        }
        WM_APP_VOLUME => {
            let silent_sync = wparam.0 != 0;
            with_ctx(|ctx| {
                if let Ok(v) = ctx.volume_latest.lock() {
                    let vol = *v;
                    drop(v);
                    if silent_sync {
                        ctx.ui.volume = vol;
                        ctx.ui.dirty = true;
                    } else {
                        ctx.ui.on_volume_external(vol);
                    }
                }
            });
            LRESULT(0)
        }
        WM_APP_AUDIO_DEVICES => {
            with_ctx(|ctx| {
                if let Ok(devs) = ctx.audio_devices_latest.lock() {
                    let new_devs = devs.clone();
                    drop(devs);
                    let next_bt: Vec<String> = new_devs
                        .iter()
                        .filter(|d| d.is_bluetooth)
                        .map(|d| d.name.clone())
                        .collect();
                    if !ctx.prev_bt_names.is_empty() || !ctx.ui.audio_devices.is_empty() {
                        if let Some(added) =
                            next_bt.iter().find(|n| !ctx.prev_bt_names.contains(n))
                        {
                            ctx.last_device_hud_at = Instant::now();
                            ctx.ui.on_system_hud(SystemHudKind::DeviceConnected(added.clone()));
                        } else if let Some(removed) =
                            ctx.prev_bt_names.iter().find(|n| !next_bt.contains(n))
                        {
                            ctx.last_device_hud_at = Instant::now();
                            ctx.ui
                                .on_system_hud(SystemHudKind::DeviceDisconnected(removed.clone()));
                        }
                    }
                    ctx.prev_bt_names = next_bt;
                    ctx.ui.audio_devices = new_devs;
                    ctx.ui.dirty = true;
                }
            });
            LRESULT(0)
        }
        WM_APP_NOTIFICATION => {
            with_ctx(|ctx| {
                let banner = ctx
                    .notif_ctrl
                    .latest
                    .lock()
                    .ok()
                    .and_then(|mut g| g.take());
                if let Some(b) = banner {
                    ctx.ui.on_notification(b);
                }
            });
            LRESULT(0)
        }
        WM_APP_STATS => {
            with_ctx(|ctx| {
                if let Ok(s) = ctx.sys_ctrl.latest.lock() {
                    ctx.ui.stats = s.clone();
                    ctx.ui.hardware.app_ram_mb = perf::read_app_ram_mb();
                    ctx.ui.dirty = true;
                }
            });
            LRESULT(0)
        }
        WM_POWERBROADCAST => {
            if wparam.0 == PBT_APMPOWERSTATUSCHANGE as usize {
                with_ctx(|ctx| {
                    if ctx.ui.config.show_battery {
                        let (has_battery, battery_percent, is_charging) = system::read_power();
                        if ctx.ui.stats.has_battery != has_battery
                            || ctx.ui.stats.battery_percent != battery_percent
                            || ctx.ui.stats.is_charging != is_charging
                        {
                            ctx.ui.stats.has_battery = has_battery;
                            ctx.ui.stats.battery_percent = battery_percent;
                            ctx.ui.stats.is_charging = is_charging;
                            ctx.ui.dirty = true;
                        }
                    }
                });
            }
            LRESULT(1)
        }
        WM_TIMER => {
            with_ctx(|ctx| {
                if wparam.0 == TIMER_CLOCK_ID {
                    // Re-arm for exact next minute boundary (:00) â€” only 1 wake/min!
                    let _ = SetTimer(ctx.hwnd, TIMER_CLOCK_ID, ms_until_next_minute(), None);
                    ctx.ui.dirty = true;
                } else if wparam.0 == TIMER_STUDIO_HW_ID {
                    if ctx.ui.show_studio() {
                        ctx.ui.hardware = ctx.perf.profile(&ctx.ui.config);
                        ctx.ui.yt_ext_connected = crate::browser_bridge::is_client_connected();
                        ctx.ui.dirty = true;
                    } else {
                        sync_timers(ctx);
                    }
                } else if wparam.0 == TIMER_STARTUP_TRIM_ID {
                    let _ = KillTimer(ctx.hwnd, TIMER_STARTUP_TRIM_ID);
                    ctx.pending_gpu_trim = true;
                } else if wparam.0 == TIMER_RAM_TRIM_ID {
                    let ext_now = crate::browser_bridge::is_client_connected();
                    if ctx.ui.yt_ext_connected != ext_now {
                        ctx.ui.yt_ext_connected = ext_now;
                        ctx.ui.dirty = true;
                    }
                    // Gently reclaim cold OS/COM/DLL pages in the background; run full GPU trim
                    // once per idle stretch when paused/collapsed so active animations never stutter.
                    if ctx.ui.config.memory_mode != "performance" {
                        if !ctx.idle_trimmed && !ctx.ui.expanded && !ctx.ui.media.is_playing {
                            ctx.pending_gpu_trim = true;
                        } else {
                            perf::trim_process_working_set();
                        }
                    }
                } else if wparam.0 == TIMER_TOPMOST_ID
                    && ctx.visible
                    && !ctx.hidden_by_fullscreen
                    && ctx.ui.expand_up
                    && !ctx.drag.active
                {
                    ensure_above_taskbar(ctx.hwnd, false);
                } else if wparam.0 == TIMER_TOPMOST_BURST_ID {
                    if ctx.visible
                        && !ctx.hidden_by_fullscreen
                        && ctx.ui.expand_up
                        && !ctx.drag.active
                    {
                        ensure_above_taskbar(ctx.hwnd, false);
                    }
                    ctx.topmost_burst_left = ctx.topmost_burst_left.saturating_sub(1);
                    if ctx.topmost_burst_left == 0 {
                        let _ = KillTimer(ctx.hwnd, TIMER_TOPMOST_BURST_ID);
                    }
                } else if wparam.0 == TIMER_FULLSCREEN_ID {
                    check_fullscreen_state(ctx);
                } else if wparam.0 == TIMER_BRIGHTNESS_ID {
                    if let Some(b) = system::read_laptop_brightness() {
                        if ctx.last_brightness != Some(b) {
                            let had_prev = ctx.last_brightness.is_some();
                            ctx.last_brightness = Some(b);
                            if had_prev {
                                ctx.ui.on_system_hud(SystemHudKind::Brightness(b));
                            }
                        }
                    }
                } else if wparam.0 == TIMER_FALLBACK_HIT_ID {
                    // Hybrid in-game / Admin-window hover guard:
                    // Only boost to 16ms when WM_INPUT is silent AND the cursor actually moved
                    // (never lock at 62.5Hz while the cursor is stationary near the Island!).
                    let raw_silent = ctx.last_raw_input_at.elapsed().as_millis() >= 150;
                    if raw_silent {
                        let ctrl_now = GetAsyncKeyState(VK_CONTROL.0 as i32) < 0;
                        let ctrl_changed = ctrl_now != ctx.ctrl_held;
                        let moved = evaluate_hover_from_cursor(ctx, ctrl_changed);
                        if moved {
                            set_hover_guard_ms(ctx, 16);
                        } else if ctx.hover_guard_ms != 120 {
                            set_hover_guard_ms(ctx, 120);
                        }
                    } else if ctx.hover_guard_ms != 120 {
                        set_hover_guard_ms(ctx, 120);
                    }
                }
            });
            LRESULT(0)
        }
        WM_APP_REVEAL => {
            with_ctx(|ctx| {
                if !ctx.visible || ctx.hidden_by_fullscreen {
                    let _ = ShowWindow(ctx.hwnd, SW_SHOWNOACTIVATE);
                    ctx.visible = true;
                    ctx.hidden_by_fullscreen = false;
                }
                ensure_above_taskbar(ctx.hwnd, true);
                arm_topmost_burst(ctx);
                ctx.ui.expanded = true;
                ctx.ui.settings_open = false;
                ctx.ui.audio_picker_open = false;
                ctx.ui.dirty = true;
                sync_timers(ctx);
            });
            LRESULT(0)
        }
        WM_APP_FOREGROUND_CHECK => {
            let event = wparam.0 as u32;
            with_ctx(|ctx| {
                if event == EVENT_SYSTEM_FOREGROUND {
                    check_fullscreen_state(ctx);
                }
                // Only re-seat above Shell_TrayWnd when bottom-docked (top-docked WS_EX_TOPMOST
                // never needs forced SetWindowPos on every Alt+Tab!).
                if ctx.visible && !ctx.hidden_by_fullscreen && !ctx.drag.active && ctx.ui.expand_up
                {
                    ensure_above_taskbar(ctx.hwnd, false);
                    arm_topmost_burst(ctx);
                }
            });
            LRESULT(0)
        }
        WM_APP_SPOTIFY_AUTH => {
            with_ctx(|ctx| {
                ctx.ui.spotify_connected = crate::spotify_auth::is_connected();
                ctx.ui.dirty = true;
                ctx.media_ctrl.trigger_spotify_sync();
            });
            LRESULT(0)
        }
        WM_APP_TRAY => {
            let event = (lparam.0 & 0xFFFF) as u32;
            if event == WM_RBUTTONUP || event == WM_CONTEXTMENU {
                // Defer menu display via PostMessageW so Windows 11's System Tray Overflow XAML
                // flyout finishes its click transition first and APP_CTX is guaranteed unborrowed.
                let mut pt = POINT::default();
                let _ = GetCursorPos(&mut pt);
                let should_post = with_ctx(|ctx| {
                    if ctx.last_tray_menu_at.elapsed().as_millis() < 220 {
                        return false;
                    }
                    ctx.last_tray_menu_at = Instant::now();
                    ctx.pending_tray_pt = Some(pt);
                    true
                })
                .unwrap_or(true);
                if should_post {
                    let _ = PostMessageW(hwnd, WM_APP_TRAY_MENU, WPARAM(0), LPARAM(0));
                }
            } else if event == WM_LBUTTONUP {
                with_ctx(|ctx| {
                    if !ctx.visible || ctx.hidden_by_fullscreen {
                        let _ = ShowWindow(ctx.hwnd, SW_SHOWNOACTIVATE);
                        ctx.visible = true;
                        ctx.hidden_by_fullscreen = false;
                    }
                    ctx.ui.expanded = !ctx.ui.expanded;
                    if !ctx.ui.expanded {
                        ctx.ui.settings_open = false;
                        ctx.ui.audio_picker_open = false;
                    } else {
                        ensure_above_taskbar(ctx.hwnd, true);
                        arm_topmost_burst(ctx);
                    }
                    ctx.ui.dirty = true;
                    sync_timers(ctx);
                });
            }
            LRESULT(0)
        }
        WM_APP_TRAY_MENU => {
            // CRITICAL: Drop APP_CTX borrow AND detach cross-process Taskbar owner BEFORE
            // TrackPopupMenu enters its blocking modal loop (prevents explorer input-queue stalls).
            let (lang, anchor_pt) = with_ctx(|ctx| {
                if !ctx.taskbar_owner.is_invalid() {
                    set_window_owner(ctx.hwnd, HWND::default());
                    ctx.taskbar_owner = HWND::default();
                }
                (
                    i18n::Lang::from_code(&ctx.ui.config.language),
                    ctx.pending_tray_pt.take(),
                )
            })
            .unwrap_or((i18n::Lang::En, None));
            let cmd = tray::show_context_menu(hwnd, lang, anchor_pt);
            with_ctx(sync_taskbar_owner);
            if cmd != 0 {
                let _ = PostMessageW(hwnd, WM_COMMAND, WPARAM(cmd as usize), LPARAM(0));
            }
            LRESULT(0)
        }
        WM_COMMAND => {
            let cmd = (wparam.0 & 0xFFFF) as u32;
            match cmd {
                CMD_TOGGLE_VISIBLE => {
                    with_ctx(|ctx| {
                        ctx.visible = !ctx.visible;
                        ctx.hidden_by_fullscreen = false;
                        let _ = ShowWindow(
                            ctx.hwnd,
                            if ctx.visible {
                                SW_SHOWNOACTIVATE
                            } else {
                                SW_HIDE
                            },
                        );
                        ctx.ui.dirty = true;
                        sync_timers(ctx);
                    });
                }
                CMD_OPEN_STUDIO => {
                    with_ctx(|ctx| {
                        if !ctx.visible || ctx.hidden_by_fullscreen {
                            let _ = ShowWindow(ctx.hwnd, SW_SHOWNOACTIVATE);
                            ctx.visible = true;
                            ctx.hidden_by_fullscreen = false;
                        }
                        ctx.ui.expanded = true;
                        ctx.ui.settings_open = true;
                        ctx.ui.audio_picker_open = false;
                        ensure_above_taskbar(ctx.hwnd, true);
                        arm_topmost_burst(ctx);
                        ctx.ui.hardware = ctx.perf.profile(&ctx.ui.config);
                        ctx.ui.dirty = true;
                        sync_timers(ctx);
                    });
                }
                CMD_QUIT => {
                    with_ctx(|ctx| {
                        if !ctx.taskbar_owner.is_invalid() {
                            set_window_owner(ctx.hwnd, HWND::default());
                            ctx.taskbar_owner = HWND::default();
                        }
                    });
                    let _ = DestroyWindow(hwnd);
                }
                _ => {}
            }
            LRESULT(0)
        }
        WM_CAPTURECHANGED => {
            with_ctx(|ctx| {
                if ctx.drag.armed {
                    let was_dragging = ctx.drag.active;
                    ctx.drag = DragState::default();
                    if was_dragging {
                        finalize_drag_drop(ctx);
                    }
                }
            });
            LRESULT(0)
        }
        WM_DISPLAYCHANGE => {
            with_ctx(|ctx| {
                if !ctx.drag.active {
                    extend_dwm_glass_frame(ctx.hwnd);
                    let (_, _, expand_up, align, rect, actual_dpi) =
                        position_window(ctx.hwnd, &ctx.ui.config, ctx.dpi);
                    ctx.dpi = actual_dpi;
                    ctx.win_rect = rect;
                    ctx.ui.set_anchor(expand_up, align);
                    ctx.ui.dirty = true;
                    refresh_monitor_hz(ctx);
                    sync_timers(ctx);
                }
            });
            LRESULT(0)
        }
        WM_DPICHANGED => {
            let new_dpi = (wparam.0 & 0xFFFF) as f32;
            if new_dpi >= 72.0 {
                with_ctx(|ctx| {
                    if ctx.drag.armed || ctx.drag.active {
                        // Never teleport or ping-pong DPI mid-drag; finalize_drag_drop applies target DPI on drop
                        return;
                    }
                    extend_dwm_glass_frame(ctx.hwnd);
                    ctx.dpi = new_dpi;
                    let (_, _, expand_up, align, rect, actual_dpi) =
                        position_window(ctx.hwnd, &ctx.ui.config, new_dpi);
                    ctx.dpi = actual_dpi;
                    ctx.win_rect = rect;
                    ctx.ui.set_anchor(expand_up, align);
                    ctx.ui.dirty = true;
                    refresh_monitor_hz(ctx);
                    sync_timers(ctx);
                });
            }
            LRESULT(0)
        }
        WM_WINDOWPOSCHANGED => {
            with_ctx(|ctx| {
                if ctx.visible
                    && !ctx.hidden_by_fullscreen
                    && ctx.ui.expand_up
                    && !ctx.drag.active
                    && ctx.last_topmost_bump.elapsed().as_millis() >= 100
                    && is_taskbar_above(ctx.hwnd)
                {
                    ctx.last_topmost_bump = Instant::now();
                    ensure_above_taskbar(ctx.hwnd, true);
                    if ctx.topmost_burst_left == 0 {
                        arm_topmost_burst(ctx);
                    }
                }
            });
            DefWindowProcW(hwnd, msg, wparam, lparam)
        }
        WM_DESTROY => {
            set_window_owner(hwnd, HWND::default());
            PostQuitMessage(0);
            LRESULT(0)
        }
        _ => {
            let is_taskbar_created = with_ctx(|ctx| {
                if ctx.wm_taskbar_created != 0 && msg == ctx.wm_taskbar_created {
                    ctx.taskbar_owner = HWND::default();
                    ctx.tray.re_add();
                    sync_timers(ctx);
                    true
                } else {
                    false
                }
            })
            .unwrap_or(false);
            if is_taskbar_created {
                LRESULT(0)
            } else {
                DefWindowProcW(hwnd, msg, wparam, lparam)
            }
        }
    }
}

pub fn run() {
    let class_name = w!("DynamicRustNativeIsland");

    // Enforce a strict single instance across all monitors & launch paths (portable, MSIX, Startup).
    // If another instance is already running, reveal/expand the existing Island and exit immediately.
    let Some(_single_instance) = SingleInstanceGuard::acquire_named(SINGLE_INSTANCE_MUTEX_NAME)
    else {
        unsafe {
            if let Ok(existing) = FindWindowW(class_name, PCWSTR::null()) {
                if !existing.is_invalid() {
                    let _ = PostMessageW(existing, WM_APP_REVEAL, WPARAM(0), LPARAM(0));
                }
            }
        }
        return;
    };
    close_legacy_duplicate_windows(class_name);

    unsafe {
        let _ = SetProcessDpiAwarenessContext(DPI_AWARENESS_CONTEXT_PER_MONITOR_AWARE_V2);
        let _ = OleInitialize(None);
    }

    let mut initial_cfg = config::load_config();
    initial_cfg.start_with_windows = system::is_start_with_windows();
    let mut perf_state = PerfState::new(&initial_cfg);

    let hinstance = unsafe { GetModuleHandleW(None).unwrap_or_default() };

    unsafe {
        // MAKEINTRESOURCEW(1) intentionally passes integer resource ID 1 as a PCWSTR pointer
        #[allow(clippy::manual_dangling_ptr)]
        let app_icon = LoadIconW(hinstance, PCWSTR(1usize as *const u16)).unwrap_or_default();
        let wc = WNDCLASSEXW {
            cbSize: std::mem::size_of::<WNDCLASSEXW>() as u32,
            style: CS_HREDRAW | CS_VREDRAW,
            lpfnWndProc: Some(wnd_proc),
            hInstance: hinstance.into(),
            hIcon: app_icon,
            hIconSm: app_icon,
            hCursor: LoadCursorW(None, IDC_ARROW).unwrap_or_default(),
            lpszClassName: class_name,
            ..Default::default()
        };
        RegisterClassExW(&wc);
    }

    let ex_style =
        WS_EX_NOREDIRECTIONBITMAP | WS_EX_TOPMOST | WS_EX_TOOLWINDOW | WS_EX_NOACTIVATE;
    let hwnd = unsafe {
        CreateWindowExW(
            ex_style,
            class_name,
            PCWSTR(w!("Rustamic").as_ptr()),
            WS_POPUP,
            0,
            0,
            CANVAS_W as i32,
            CANVAS_H as i32,
            None,
            None,
            hinstance,
            None,
        )
        .expect("Failed to create Dynamic Rust native window")
    };

    let dpi = unsafe {
        let d = GetDpiForWindow(hwnd);
        if d > 0 { d as f32 } else { 96.0 }
    };

    apply_ghost_mode(hwnd, initial_cfg.ghost_mode);
    extend_dwm_glass_frame(hwnd);
    unsafe {
        DragAcceptFiles(hwnd, true);
    }

    let (phys_w, phys_h, init_expand_up, init_align, init_rect, actual_dpi) =
        position_window(hwnd, &initial_cfg, dpi);
    let init_hz = perf::detect_monitor_refresh_hz_for_window(hwnd);
    if init_hz != perf_state.detected_refresh_hz {
        perf_state.detected_refresh_hz = init_hz;
        perf_state.update_from_config(&initial_cfg);
    }
    let hw_profile = perf_state.profile(&initial_cfg);
    let mut renderer = NativeRenderer::new(hwnd, phys_w, phys_h, actual_dpi)
        .expect("Failed to initialize Direct2D/DirectComposition GPU renderer");

    // Register Raw Input mouse + keyboard sinks -> ultra-low-latency hover, Ctrl click-through & Caps/NumLock HUDs!
    unsafe {
        let rids = [
            RAWINPUTDEVICE {
                usUsagePage: 0x01, // HID_USAGE_PAGE_GENERIC
                usUsage: 0x02,     // HID_USAGE_GENERIC_MOUSE
                dwFlags: RIDEV_INPUTSINK,
                hwndTarget: hwnd,
            },
            RAWINPUTDEVICE {
                usUsagePage: 0x01, // HID_USAGE_PAGE_GENERIC
                usUsage: 0x06,     // HID_USAGE_GENERIC_KEYBOARD
                dwFlags: RIDEV_INPUTSINK,
                hwndTarget: hwnd,
            },
        ];
        let _ = RegisterRawInputDevices(&rids, std::mem::size_of::<RAWINPUTDEVICE>() as u32);
    }

    // Event-driven foreground & shell-menu hooks (<1ms fullscreen auto-hide & taskbar topmost!)
    let fg_hook = unsafe {
        SetWinEventHook(
            EVENT_SYSTEM_FOREGROUND,
            EVENT_SYSTEM_FOREGROUND,
            None,
            Some(win_event_proc),
            0,
            0,
            WINEVENT_OUTOFCONTEXT | WINEVENT_SKIPOWNPROCESS,
        )
    };
    let menu_hook = unsafe {
        SetWinEventHook(
            EVENT_SYSTEM_MENUPOPUPEND,
            EVENT_SYSTEM_MENUPOPUPEND,
            None,
            Some(win_event_proc),
            0,
            0,
            WINEVENT_OUTOFCONTEXT | WINEVENT_SKIPOWNPROCESS,
        )
    };

    // Start background native services (NON-BLOCKING startup â€” zero duplicate sync Core Audio calls!)
    let hwnd_raw = hwnd.0 as isize;
    crate::browser_bridge::register_ui_callbacks(
        Arc::new(move || unsafe {
            let _ = PostMessageW(
                HWND(hwnd_raw as *mut _),
                WM_APP_EXT_BRIDGE,
                WPARAM(0),
                LPARAM(0),
            );
        }),
        Arc::new(move || unsafe {
            let _ = PostMessageW(
                HWND(hwnd_raw as *mut _),
                WM_APP_EXT_TRACK_ENDED,
                WPARAM(0),
                LPARAM(0),
            );
        }),
    );
    let media_ctrl =
        media::start_media_service(hwnd_raw, WM_APP_MEDIA, initial_cfg.web_browsing_mode);
    let lyrics_ctrl = lyrics::start_lyrics_service(hwnd_raw, WM_APP_LYRICS);
    let notif_ctrl = notifications::start_notification_service(
        hwnd_raw,
        WM_APP_NOTIFICATION,
        initial_cfg.show_notifications,
    );
    let sys_ctrl = system::start_system_monitor(
        hwnd_raw,
        WM_APP_STATS,
        initial_cfg.show_sys_stats,
        initial_cfg.show_battery,
        initial_cfg.show_privacy_dots,
    );
    let volume_latest = Arc::new(Mutex::new(VolumeState::default()));
    let audio_devices_latest = Arc::new(Mutex::new(Vec::<AudioDevice>::new()));
    audio::start_volume_monitor(
        hwnd_raw,
        WM_APP_VOLUME,
        WM_APP_AUDIO_DEVICES,
        volume_latest.clone(),
        audio_devices_latest.clone(),
    );
    let search_ctrl = search::start_music_search_service(hwnd_raw, WM_APP_SEARCH);
    let mut hotkey_registered = false;
    sync_search_hotkey(hwnd, &initial_cfg.search_hotkey, &mut hotkey_registered);

    let mut ui_state = UiState::new(initial_cfg.clone(), hw_profile);
    ui_state.playlist = config::load_playlist();
    ui_state.yt_ext_connected = crate::browser_bridge::is_client_connected();
    ui_state.set_anchor(init_expand_up, init_align);
    let wm_taskbar_created = unsafe { RegisterWindowMessageW(w!("TaskbarCreated")) };
    let tray_icon = TrayIcon::new(hwnd, WM_APP_TRAY);

    unsafe {
        let _ = SetTimer(hwnd, TIMER_STARTUP_TRIM_ID, 3_000, None);
        // Gentle 45s idle working-set trim (reclaims transient WinHTTP TLS, WIC & UIA pages -> ~10-15 MB RAM!)
        let _ = SetTimer(hwnd, TIMER_RAM_TRIM_ID, 45_000, None);
    }

    let init_brightness = system::read_laptop_brightness();
    let spectrum = AudioSpectrum::start();
    let init_caps = unsafe { (GetKeyState(VK_CAPITAL.0 as i32) & 1) != 0 };
    let init_num = unsafe { (GetKeyState(VK_NUMLOCK.0 as i32) & 1) != 0 };

    APP_CTX.with(|cell| {
        let mut ctx = AppContext {
            hwnd,
            dpi: actual_dpi,
            win_rect: init_rect,
            ui: ui_state,
            perf: perf_state,
            media_ctrl: {
                media_ctrl.set_spotify_client_id(&config::load_config().spotify_client_id);
                media_ctrl
            },
            lyrics_ctrl,
            notif_ctrl,
            sys_ctrl,
            search_ctrl,
            prev_foreground_hwnd: HWND::default(),
            hotkey_registered,
            volume_latest,
            audio_devices_latest,
            spectrum,
            caps_lock_on: init_caps,
            num_lock_on: init_num,
            ctrl_held: false,
            has_laptop_lcd: init_brightness.is_some(),
            last_brightness: init_brightness,
            brightness_timer_on: false,
            last_device_hud_at: Instant::now() - std::time::Duration::from_secs(5),
            prev_bt_names: Vec::new(),
            pending_drag_out_path: None,
            drag: DragState::default(),
            last_capsule_click: None,
            click_through: true,
            cursor_in_halo: false,
            last_cursor_pt: None,
            last_hit_check: Instant::now() - std::time::Duration::from_secs(1),
            last_raw_input_at: Instant::now() - std::time::Duration::from_secs(1),
            hover_guard_ms: 0,
            studio_timer_on: false,
            topmost_timer_on: false,
            topmost_burst_left: 0,
            last_topmost_bump: Instant::now() - std::time::Duration::from_secs(1),
            taskbar_owner: HWND::default(),
            wm_taskbar_created,
            fullscreen_timer_on: false,
            clock_timer_on: false,
            pending_gpu_trim: false,
            pending_manual_trim: false,
            idle_trimmed: false,
            startup_trimmed: false,
            raw_mouse_registered: true,
            last_tray_menu_at: Instant::now() - std::time::Duration::from_secs(5),
            pending_tray_pt: None,
            tray: tray_icon,
            visible: true,
            hidden_by_fullscreen: false,
        };
        sync_timers(&mut ctx);
        *cell.borrow_mut() = Some(ctx);
    });

    // Initial render before showing so there is ZERO white flash!
    APP_CTX.with(|cell| {
        if let Some(ctx) = cell.borrow_mut().as_mut() {
            ctx.ui.render(&mut renderer);
        }
    });
    set_click_through(hwnd, true);
    unsafe {
        let _ = ShowWindow(hwnd, SW_SHOWNOACTIVATE);
    }
    ensure_above_taskbar(hwnd, true);

    // Demand-driven 0%-idle-CPU / 240Hz-native GPU event loop!
    let mut renderer_opt = Some(renderer);
    let mut device_lost_retry_at: Option<Instant> = None;
    let frame_timer = HighResTimer::new();
    let mut last_frame = Instant::now();
    let mut msg = MSG::default();

    'main_loop: loop {
        unsafe {
            while PeekMessageW(&mut msg, None, 0, 0, PM_REMOVE).as_bool() {
                if msg.message == windows::Win32::UI::WindowsAndMessaging::WM_QUIT {
                    break 'main_loop;
                }
                let _ = TranslateMessage(&msg);
                DispatchMessageW(&msg);
            }
        }

        let mut wait_us: Option<u64> = None;
        let mut drag_out_path: Option<String> = None;

        APP_CTX.with(|cell| {
            if let Some(ctx) = cell.borrow_mut().as_mut() {
                if let Some(p) = ctx.pending_drag_out_path.take() {
                    if !ctx.taskbar_owner.is_invalid() {
                        set_window_owner(ctx.hwnd, HWND::default());
                        ctx.taskbar_owner = HWND::default();
                    }
                    drag_out_path = Some(p);
                }
                if ctx.pending_gpu_trim {
                    ctx.pending_gpu_trim = false;
                    let manual = ctx.pending_manual_trim;
                    ctx.pending_manual_trim = false;
                    let first_startup_trim = !ctx.startup_trimmed;
                    ctx.startup_trimmed = true;
                    if let Some(renderer) = renderer_opt.as_mut() {
                        if ctx.ui.media.is_playing && !manual {
                            // Playing music/lyrics: drop only transient WIC decoder (0ms, zero stutter!)
                            renderer.trim_transient_caches();
                            if first_startup_trim {
                                perf::trim_process_working_set();
                            }
                        } else {
                            renderer.trim_gpu_memory();
                            perf::trim_process_working_set();
                            if !manual {
                                ctx.idle_trimmed = true;
                            }
                        }
                    } else if manual || first_startup_trim || !ctx.ui.media.is_playing {
                        perf::trim_process_working_set();
                    }
                    ctx.ui.hardware.app_ram_mb = perf::read_app_ram_mb();
                    if manual {
                        ctx.ui.dirty = true;
                    }
                }

                let scale = (ctx.dpi / 96.0).max(1.0);
                let target_pw = (CANVAS_W * scale).round() as u32;
                let target_ph = (CANVAS_H * scale).round() as u32;
                let needs_rebuild = renderer_opt.as_ref().is_none_or(|r| r.device_lost);
                if needs_rebuild
                    && device_lost_retry_at.is_none_or(|retry_at| Instant::now() >= retry_at)
                {
                    // Drop the old renderer FIRST so DesktopWindowTarget / IDCompositionTarget
                    // cleanly detaches from `hwnd` before NativeRenderer::new binds a new target.
                    drop(renderer_opt.take());
                    match NativeRenderer::new(hwnd, target_pw, target_ph, ctx.dpi) {
                        Ok(rebuilt) => {
                            renderer_opt = Some(rebuilt);
                            device_lost_retry_at = None;
                            ctx.ui.art = None;
                            ctx.ui.art_id = 0;
                            ctx.ui.dirty = true;
                        }
                        Err(_) => {
                            device_lost_retry_at =
                                Some(Instant::now() + std::time::Duration::from_millis(500));
                        }
                    }
                }
                let Some(renderer) = renderer_opt.as_mut() else {
                    wait_us = Some(500_000);
                    return;
                };
                renderer.resize(target_pw, target_ph, ctx.dpi);

                let animating = ctx.ui.is_animating();
                let deadline_due = ctx
                    .ui
                    .next_deadline_us()
                    .map(|us| us <= 1_500)
                    .unwrap_or(false);

                if animating || ctx.ui.dirty || deadline_due {
                    let now = Instant::now();
                    // When waking from static kernel sleep (`!animating`), start frame 0 with a crisp
                    // 120Hz `dt` instead of a clamped 50ms jump so lyric transitions NEVER skip their opening frames!
                    let dt = if animating {
                        now.duration_since(last_frame)
                            .as_secs_f32()
                            .clamp(0.001, 0.033)
                    } else {
                        1.0 / 120.0
                    };
                    last_frame = now;

                    let want_spec = ctx.ui.wants_live_spectrum();
                    ctx.spectrum.set_active(want_spec);
                    if want_spec {
                        let (bands, beat) = ctx.spectrum.read();
                        ctx.ui.spectrum_bands = bands;
                        ctx.ui.spectrum_beat = beat;
                    } else {
                        ctx.ui.spectrum_bands = [0.0; 5];
                        ctx.ui.spectrum_beat = 0.0;
                    }

                    let prev_cap = ctx.ui.capsule_rect;
                    let effects = ctx.ui.tick(dt);
                    apply_effects(ctx, effects);
                    let want_sys = ctx.ui.wants_live_sys_stats();
                    if ctx.sys_ctrl.active_flag.swap(want_sys, Ordering::Relaxed) != want_sys
                        && want_sys
                    {
                        ctx.ui.hardware.app_ram_mb = perf::read_app_ram_mb();
                        ctx.sys_ctrl.trigger_refresh();
                    }

                    // Re-verify click-through if the capsule resized under a stationary cursor
                    let cur_cap = ctx.ui.capsule_rect;
                    let cap_moved = (cur_cap.x - prev_cap.x).abs() > 0.5
                        || (cur_cap.y - prev_cap.y).abs() > 0.5
                        || (cur_cap.w - prev_cap.w).abs() > 0.5
                        || (cur_cap.h - prev_cap.h).abs() > 0.5;
                    if cap_moved && ctx.cursor_in_halo {
                        evaluate_hover_from_cursor(ctx, true);
                    }

                    if animating || ctx.ui.dirty {
                        ctx.idle_trimmed = false;
                        ctx.ui.render(renderer);
                    }

                    // Schedule next wake: continuous animation budget OR single one-shot deadline sleep!
                    if ctx.ui.is_animating() {
                        let target_hz = perf::resolve_fps_target(
                            ctx.perf.detected_refresh_hz,
                            ctx.ui.config.target_fps,
                        );
                        let frame_budget_us = ctx.ui.desired_frame_us(target_hz);
                        let spent_us = now.elapsed().as_micros() as u64;
                        let frame_sleep = frame_budget_us.saturating_sub(spent_us).max(1000);
                        wait_us = Some(match ctx.ui.next_deadline_us() {
                            Some(d) => frame_sleep.min(d),
                            None => frame_sleep,
                        });
                    } else if let Some(deadline_sleep) = ctx.ui.next_deadline_us() {
                        wait_us = Some(deadline_sleep);
                    }
                } else if let Some(deadline_sleep) = ctx.ui.next_deadline_us() {
                    // Static deadline pending (e.g. Volume HUD or Notification banner):
                    // 0 GPU redraws! Just sleep in kernel until the exact deadline expires!
                    ctx.spectrum.set_active(false);
                    wait_us = Some(deadline_sleep);
                } else {
                    ctx.spectrum.set_active(false);
                }
            }
        });

        if let Some(path) = drag_out_path {
            unsafe {
                let _ = ReleaseCapture();
            }
            let _ = system::start_file_drag_out(&path);
            with_ctx(sync_taskbar_owner);
        }

        unsafe {
            match wait_us {
                None => {
                    // ZERO CPU USAGE: block completely in kernel until a Win32 / Raw Input message arrives!
                    let _ = MsgWaitForMultipleObjectsEx(
                        Some(&[]),
                        INFINITE,
                        QS_ALLINPUT,
                        MWMO_INPUTAVAILABLE,
                    );
                    last_frame = Instant::now();
                }
                Some(us) if us >= 500 => {
                    let waited = if let Some(h) = frame_timer.raw_handle() {
                        if frame_timer.arm_us(us) {
                            let handles: [HANDLE; 1] = [h];
                            let _ = MsgWaitForMultipleObjectsEx(
                                Some(&handles),
                                INFINITE,
                                QS_ALLINPUT,
                                MWMO_INPUTAVAILABLE,
                            );
                            true
                        } else {
                            false
                        }
                    } else {
                        false
                    };
                    if !waited {
                        let ms = (us / 1000).clamp(1, u32::MAX as u64) as u32;
                        let _ = MsgWaitForMultipleObjectsEx(
                            Some(&[]),
                            ms,
                            QS_ALLINPUT,
                            MWMO_INPUTAVAILABLE,
                        );
                    }
                    if us > 50_000 {
                        last_frame = Instant::now();
                    }
                }
                _ => {}
            }
        }
    }

    if !fg_hook.is_invalid() {
        unsafe {
            let _ = UnhookWinEvent(fg_hook);
        }
    }
    if !menu_hook.is_invalid() {
        unsafe {
            let _ = UnhookWinEvent(menu_hook);
        }
    }
    APP_CTX.with(|cell| {
        *cell.borrow_mut() = None;
    });
    unsafe {
        let _ = UnregisterHotKey(hwnd, HOTKEY_SEARCH_ID);
        OleUninitialize();
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn clamp_window_keeps_canvas_strictly_inside_target_monitor_in_triple_display() {
        // 3-monitor horizontal layout: Left [-1920..0], Primary [0..1920], Right [1920..3840]
        let left_mon = RECT {
            left: -1920,
            top: 0,
            right: 0,
            bottom: 1080,
        };
        let primary_mon = RECT {
            left: 0,
            top: 0,
            right: 1920,
            bottom: 1080,
        };
        let upper_primary = RECT {
            left: 0,
            top: -1080,
            right: 1920,
            bottom: 0,
        };

        // Top-edge 2px bleed above primary_mon MUST clamp strictly to mon.top (0) so it never touches upper_primary
        assert_eq!(
            clamp_window_to_monitor(640, -2, 640, 460, primary_mon),
            (640, 0)
        );
        // Dragging near bezel on left monitor must not spill onto primary monitor
        assert_eq!(
            clamp_window_to_monitor(-300, 10, 640, 460, left_mon),
            (-640, 10)
        );
        // Dragging past left edge of left monitor clamps to -1920
        assert_eq!(
            clamp_window_to_monitor(-1950, 700, 640, 460, left_mon),
            (-1920, 620)
        );
        // Negative-Y upper monitor stays inside [-1080..0]
        assert_eq!(
            clamp_window_to_monitor(640, -1090, 640, 460, upper_primary),
            (640, -1080)
        );
        // Narrow portrait monitor (e.g. 600px < 640px canvas) centers safely without panicking
        let narrow = RECT {
            left: 1920,
            top: 0,
            right: 2520,
            bottom: 1080,
        };
        assert_eq!(
            clamp_window_to_monitor(2000, -10, 640, 460, narrow),
            (1900, 0)
        );
    }

    #[test]
    fn single_instance_mutex_blocks_second_acquire_until_dropped() {
        let name = w!("Local\\Rustamic_Test_SingleInstance_Mutex_Unit");
        let first = SingleInstanceGuard::acquire_named(name);
        assert!(first.is_some(), "first instance must acquire mutex");
        let second = SingleInstanceGuard::acquire_named(name);
        assert!(
            second.is_none(),
            "second concurrent instance must be rejected"
        );
        drop(first);
        let after_drop = SingleInstanceGuard::acquire_named(name);
        assert!(
            after_drop.is_some(),
            "mutex must be re-acquirable after first instance exits"
        );
    }

    #[test]
    fn taskbar_class_matcher_identifies_primary_and_secondary_taskbars() {
        assert!(is_taskbar_class("Shell_TrayWnd"));
        assert!(is_taskbar_class("Shell_SecondaryTrayWnd"));
        assert!(!is_taskbar_class("Windows.UI.Core.CoreWindow"));
        assert!(!is_taskbar_class("DynamicRustNativeIsland"));
        assert!(!is_taskbar_class(""));
    }

    #[test]
    fn popup_window_can_attach_and_detach_taskbar_owner() {
        use windows::Win32::UI::WindowsAndMessaging::GW_OWNER;

        unsafe {
            let Ok(taskbar) = FindWindowW(w!("Shell_TrayWnd"), PCWSTR::null()) else {
                return;
            };
            if taskbar.is_invalid() {
                return;
            }
            let hinst = GetModuleHandleW(None).unwrap_or_default();
            let Ok(popup) = CreateWindowExW(
                WS_EX_TOPMOST | WS_EX_TOOLWINDOW | WS_EX_NOACTIVATE,
                w!("STATIC"),
                PCWSTR::null(),
                WS_POPUP,
                0,
                0,
                16,
                16,
                None,
                None,
                hinst,
                None,
            ) else {
                return;
            };
            set_window_owner(popup, taskbar);
            let actual_owner = GetWindow(popup, GW_OWNER).unwrap_or_default();
            assert_eq!(
                actual_owner, taskbar,
                "WS_POPUP must accept Shell_TrayWnd as GWLP_HWNDPARENT owner"
            );
            set_window_owner(popup, HWND::default());
            let detached_owner = GetWindow(popup, GW_OWNER).unwrap_or_default();
            assert!(
                detached_owner.is_invalid(),
                "detaching owner must clear GW_OWNER cleanly"
            );
            let _ = DestroyWindow(popup);
        }
    }

    #[test]
    fn taskbar_left_pill_sits_centered_inside_48px_taskbar_without_overhang() {
        let mon = RECT {
            left: 0,
            top: 0,
            right: 1920,
            bottom: 1080,
        };
        let taskbar_h = 48;
        let pill_h = 36;
        let phys_w = CANVAS_W as i32;
        let phys_h = CANVAS_H as i32;
        let bottom_anchor = (CANVAS_H - BOTTOM_PAD) as i32;
        let taskbar_top = mon.bottom - taskbar_h;
        let pill_bottom = taskbar_top + (taskbar_h + pill_h) / 2;
        let raw_y = pill_bottom - bottom_anchor;
        let (_fx, fy) = clamp_window_to_monitor(mon.left, raw_y, phys_w, phys_h, mon);

        let actual_bottom = fy + bottom_anchor;
        let actual_top = actual_bottom - pill_h;
        assert_eq!(actual_top - taskbar_top, 6, "6px top margin inside taskbar");
        assert_eq!(mon.bottom - actual_bottom, 6, "6px bottom margin inside taskbar");
    }
}
