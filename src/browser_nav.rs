use crate::notifications::{
    activate_uia_tab, bring_window_to_front, collect_browser_windows, find_browser_tab_items,
    tab_item_name, BrowserTabHint, UiaTabScanner,
};
use std::collections::{HashMap, VecDeque};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::mpsc::{self, Sender};
use std::sync::OnceLock;
use std::time::{Duration, Instant};
use windows::core::BSTR;
use windows::Win32::Foundation::{BOOL, HWND, LPARAM, RECT};
use windows::Win32::System::Com::{CoInitializeEx, CoUninitialize, COINIT_MULTITHREADED};
use windows::Win32::UI::Accessibility::{
    IUIAutomation, IUIAutomationElement, IUIAutomationInvokePattern,
    IUIAutomationLegacyIAccessiblePattern, IUIAutomationTreeWalker, IUIAutomationValuePattern,
    UIA_ButtonControlTypeId, UIA_EditControlTypeId, UIA_InvokePatternId, UIA_IsDialogPropertyId,
    UIA_LegacyIAccessiblePatternId, UIA_TabControlTypeId, UIA_ToolBarControlTypeId,
    UIA_ValuePatternId, UIA_DocumentControlTypeId, UIA_WindowControlTypeId,
};
use windows::Win32::UI::Input::KeyboardAndMouse::{
    SendInput, INPUT, INPUT_0, INPUT_KEYBOARD, KEYBDINPUT, KEYEVENTF_KEYUP, KEYEVENTF_UNICODE,
    VIRTUAL_KEY, VK_CONTROL, VK_L, VK_RETURN,
};
use windows::Win32::UI::WindowsAndMessaging::{
    EnumWindows, GetForegroundWindow, GetWindow, GetWindowRect, GetWindowTextW,
    GetWindowThreadProcessId, IsIconic, IsWindow, IsWindowVisible, ShowWindow, GW_OWNER,
    SW_MINIMIZE,
};

/// RAII guard for Win32 COM initialization: declares before COM locals so all `IUIAutomation*`
/// interfaces are released strictly before `CoUninitialize()` runs.
pub(crate) struct ComGuard(bool);

impl ComGuard {
    pub(crate) fn init_mta() -> Self {
        let hr = unsafe { CoInitializeEx(None, COINIT_MULTITHREADED) };
        Self(hr.is_ok())
    }
}

impl Drop for ComGuard {
    fn drop(&mut self) {
        if self.0 {
            unsafe {
                CoUninitialize();
            }
        }
    }
}

struct NavJob {
    seq: u64,
    url: String,
    prefer_yt_music: bool,
    tab_hint: Option<BrowserTabHint>,
    restore_hwnd: isize,
}

static NAV_SEQ: AtomicU64 = AtomicU64::new(0);
static NAV_TX: OnceLock<Sender<NavJob>> = OnceLock::new();

fn nav_worker_tx() -> &'static Sender<NavJob> {
    NAV_TX.get_or_init(|| {
        let (tx, rx) = mpsc::channel::<NavJob>();
        let _ = std::thread::Builder::new()
            .name("yt-nav".to_string())
            .stack_size(512 * 1024)
            .spawn(move || {
                while let Ok(mut job) = rx.recv() {
                    while let Ok(newer) = rx.try_recv() {
                        job = newer;
                    }
                    execute_navigate_or_open_youtube_tab(&job);
                }
            });
        tx
    })
}

fn is_superseded(seq: u64) -> bool {
    NAV_SEQ.load(Ordering::Acquire) != seq
}

fn is_foreground(hwnd: HWND) -> bool {
    !hwnd.is_invalid() && unsafe { GetForegroundWindow() == hwnd }
}

fn is_pid_foreground(target_pid: u32) -> bool {
    if target_pid == 0 {
        return false;
    }
    unsafe {
        let fg = GetForegroundWindow();
        if fg.is_invalid() {
            return false;
        }
        let mut fg_pid = 0u32;
        GetWindowThreadProcessId(fg, Some(&mut fg_pid));
        fg_pid == target_pid
    }
}

fn send_vk_tap_if_fg(target_hwnd: HWND, vk: VIRTUAL_KEY, with_ctrl: bool) -> bool {
    if !is_foreground(target_hwnd) {
        return false;
    }
    let mut inputs: Vec<INPUT> = Vec::with_capacity(4);
    if with_ctrl {
        inputs.push(INPUT {
            r#type: INPUT_KEYBOARD,
            Anonymous: INPUT_0 {
                ki: KEYBDINPUT {
                    wVk: VK_CONTROL,
                    ..Default::default()
                },
            },
        });
    }
    inputs.push(INPUT {
        r#type: INPUT_KEYBOARD,
        Anonymous: INPUT_0 {
            ki: KEYBDINPUT {
                wVk: vk,
                ..Default::default()
            },
        },
    });
    inputs.push(INPUT {
        r#type: INPUT_KEYBOARD,
        Anonymous: INPUT_0 {
            ki: KEYBDINPUT {
                wVk: vk,
                dwFlags: KEYEVENTF_KEYUP,
                ..Default::default()
            },
        },
    });
    if with_ctrl {
        inputs.push(INPUT {
            r#type: INPUT_KEYBOARD,
            Anonymous: INPUT_0 {
                ki: KEYBDINPUT {
                    wVk: VK_CONTROL,
                    dwFlags: KEYEVENTF_KEYUP,
                    ..Default::default()
                },
            },
        });
    }
    unsafe {
        if !is_foreground(target_hwnd) {
            return false;
        }
        SendInput(&inputs, std::mem::size_of::<INPUT>() as i32) == inputs.len() as u32
    }
}

/// Types `text` directly into a verified foreground window via `KEYEVENTF_UNICODE`, preserving
/// whatever images/files/text the user currently holds in the Windows clipboard.
fn send_unicode_text_guarded(target_hwnd: HWND, seq: u64, text: &str) -> bool {
    if text.is_empty() || !is_foreground(target_hwnd) || is_superseded(seq) {
        return false;
    }
    let units: Vec<u16> = text.encode_utf16().collect();
    for chunk in units.chunks(32) {
        if !is_foreground(target_hwnd) || is_superseded(seq) {
            return false;
        }
        let mut inputs: Vec<INPUT> = Vec::with_capacity(chunk.len() * 2);
        for &u in chunk {
            inputs.push(INPUT {
                r#type: INPUT_KEYBOARD,
                Anonymous: INPUT_0 {
                    ki: KEYBDINPUT {
                        wVk: VIRTUAL_KEY(0),
                        wScan: u,
                        dwFlags: KEYEVENTF_UNICODE,
                        ..Default::default()
                    },
                },
            });
            inputs.push(INPUT {
                r#type: INPUT_KEYBOARD,
                Anonymous: INPUT_0 {
                    ki: KEYBDINPUT {
                        wVk: VIRTUAL_KEY(0),
                        wScan: u,
                        dwFlags: KEYEVENTF_UNICODE | KEYEVENTF_KEYUP,
                        ..Default::default()
                    },
                },
            });
        }
        let sent = unsafe { SendInput(&inputs, std::mem::size_of::<INPUT>() as i32) };
        if sent != inputs.len() as u32 {
            return false;
        }
    }
    true
}

unsafe fn has_document_or_strip_ancestor(
    walker: &IUIAutomationTreeWalker,
    el: &IUIAutomationElement,
    forbid_toolbar_and_tabs: bool,
) -> bool {
    let mut cur = el.clone();
    for _ in 0..10 {
        let Ok(parent) = walker.GetParentElement(&cur) else {
            break;
        };
        if let Ok(ct) = parent.CurrentControlType() {
            if ct == UIA_DocumentControlTypeId {
                return true;
            }
            if forbid_toolbar_and_tabs
                && (ct == UIA_ToolBarControlTypeId || ct == UIA_TabControlTypeId)
            {
                return true;
            }
            if ct == UIA_WindowControlTypeId {
                break;
            }
        }
        cur = parent;
    }
    false
}

unsafe fn find_browser_address_bar(
    uia: &IUIAutomation,
    root_el: &IUIAutomationElement,
    browser_hwnd: HWND,
    browser_pid: u32,
) -> Option<IUIAutomationElement> {
    let walker = uia.ControlViewWalker().ok()?;

    // Fast path: Ctrl+L places focus directly on the browser's native Omnibox
    if browser_pid != 0 {
        if let Ok(focused) = uia.GetFocusedElement() {
            if focused.CurrentProcessId() == Ok(browser_pid as i32)
                && focused.CurrentControlType() == Ok(UIA_EditControlTypeId)
                && !has_document_or_strip_ancestor(&walker, &focused, false)
            {
                if let Ok(vp) =
                    focused.GetCurrentPatternAs::<IUIAutomationValuePattern>(UIA_ValuePatternId)
                {
                    if vp.CurrentIsReadOnly() != Ok(BOOL(1)) {
                        return Some(focused);
                    }
                }
            }
        }
    }

    let mut wr = RECT::default();
    let have_rect = GetWindowRect(browser_hwnd, &mut wr).is_ok() && wr.bottom > wr.top;

    let mut queue: VecDeque<(IUIAutomationElement, u8)> = VecDeque::with_capacity(32);
    queue.push_back((root_el.clone(), 0));
    let mut visited = 0u32;
    let mut first_toolbar_edit: Option<IUIAutomationElement> = None;

    while let Some((el, depth)) = queue.pop_front() {
        visited += 1;
        if visited > 96 {
            break;
        }
        let ct = el.CurrentControlType().unwrap_or_default();
        // Strictly prune web page DOM and tab strips so we never touch an in-page search box
        if depth > 0 && (ct == UIA_DocumentControlTypeId || ct == UIA_TabControlTypeId) {
            continue;
        }
        if depth > 0 && ct == UIA_EditControlTypeId {
            let geom_ok = el
                .CurrentBoundingRectangle()
                .map(|br| {
                    (br.right - br.left) >= 100
                        && (!have_rect || (br.top >= wr.top - 10 && br.top <= wr.top + 180))
                })
                .unwrap_or(false);
            if geom_ok {
                if let Ok(vp) =
                    el.GetCurrentPatternAs::<IUIAutomationValuePattern>(UIA_ValuePatternId)
                {
                    if vp.CurrentIsReadOnly() != Ok(BOOL(1)) {
                        if let Ok(val) = vp.CurrentValue() {
                            let s = val.to_string().to_ascii_lowercase();
                            if s.contains("youtube")
                                || s.contains("youtu.be")
                                || s.contains("http")
                                || s.contains('.')
                                || s.contains('/')
                            {
                                return Some(el);
                            }
                        }
                        if first_toolbar_edit.is_none() {
                            first_toolbar_edit = Some(el.clone());
                        }
                    }
                }
            }
        }
        if depth >= 9 {
            continue;
        }
        let Ok(mut child) = walker.GetFirstChildElement(&el) else {
            continue;
        };
        let mut siblings = 0u32;
        loop {
            siblings += 1;
            if siblings <= 16 {
                queue.push_back((child.clone(), depth + 1));
            }
            match walker.GetNextSiblingElement(&child) {
                Ok(next) => child = next,
                Err(_) => break,
            }
        }
    }
    first_toolbar_edit
}

fn is_beforeunload_confirm_label(label: &str) -> bool {
    let low = label.trim().to_lowercase();
    matches!(
        low.as_str(),
        "leave"
            | "leave page"
            | "leave site"
            | "rời khỏi"
            | "rời trang"
            | "rời khỏi trang"
            | "rời khỏi trang web"
            | "离开"
            | "离开此页"
            | "离开页面"
            | "离开网站"
            | "quitter"
            | "quitter la page"
            | "salir"
            | "abandonar"
            | "verlassen"
            | "seite verlassen"
            | "このページから移動"
            | "ページから移動"
            | "페이지 나가기"
            | "나가기"
    )
}

fn is_beforeunload_cancel_or_chrome_label(label: &str) -> bool {
    let low = label.trim().to_lowercase();
    low.is_empty()
        || matches!(
            low.as_str(),
            "cancel"
                | "stay"
                | "stay on page"
                | "don't leave"
                | "close"
                | "back"
                | "forward"
                | "reload"
                | "refresh"
                | "minimize"
                | "maximize"
                | "restore"
                | "hủy"
                | "huỷ"
                | "ở lại"
                | "đóng"
                | "quay lại"
                | "tải lại"
                | "取消"
                | "留在此页"
                | "关闭"
        )
}

fn is_beforeunload_dialog_text_or_class(name_lower: &str, class_lower: &str) -> bool {
    class_lower.contains("javascripttabmodaldialog")
        || class_lower.contains("alertdialog")
        || class_lower.contains("dialogclientview")
        || class_lower.contains("mozilladialogclass")
        || name_lower.contains("leave site")
        || name_lower.contains("leave page")
        || name_lower.contains("changes you made")
        || name_lower.contains("rời khỏi trang")
        || name_lower.contains("thay đổi bạn đã thực hiện")
        || name_lower.contains("要离开此网站")
        || name_lower.contains("离开此网站")
}

fn classify_beforeunload_button(btn_name: &str, has_dialog_context: bool) -> bool {
    has_dialog_context
        && !is_beforeunload_cancel_or_chrome_label(btn_name)
        && is_beforeunload_confirm_label(btn_name)
}

unsafe fn invoke_dialog_button(btn: &IUIAutomationElement, browser_pid: u32) -> bool {
    if let Ok(inv) = btn.GetCurrentPatternAs::<IUIAutomationInvokePattern>(UIA_InvokePatternId) {
        if inv.Invoke().is_ok() {
            return true;
        }
    }
    if let Ok(leg) = btn
        .GetCurrentPatternAs::<IUIAutomationLegacyIAccessiblePattern>(UIA_LegacyIAccessiblePatternId)
    {
        if leg.DoDefaultAction().is_ok() {
            return true;
        }
    }
    if is_pid_foreground(browser_pid) && btn.SetFocus().is_ok() {
        std::thread::sleep(Duration::from_millis(10));
        if is_pid_foreground(browser_pid) {
            let inputs = [
                INPUT {
                    r#type: INPUT_KEYBOARD,
                    Anonymous: INPUT_0 {
                        ki: KEYBDINPUT {
                            wVk: VK_RETURN,
                            ..Default::default()
                        },
                    },
                },
                INPUT {
                    r#type: INPUT_KEYBOARD,
                    Anonymous: INPUT_0 {
                        ki: KEYBDINPUT {
                            wVk: VK_RETURN,
                            dwFlags: KEYEVENTF_KEYUP,
                            ..Default::default()
                        },
                    },
                },
            ];
            return SendInput(&inputs, std::mem::size_of::<INPUT>() as i32) == inputs.len() as u32;
        }
    }
    false
}

unsafe fn try_confirm_leave_site_dialog(
    uia: &IUIAutomation,
    browser_hwnd: HWND,
    browser_pid: u32,
) -> bool {
    if browser_pid == 0 {
        return false;
    }
    let Ok(walker) = uia.ControlViewWalker() else {
        return false;
    };

    // Check A: Focused button inside browser's native modal dialog (<0.2ms)
    if let Ok(focused) = uia.GetFocusedElement() {
        if focused.CurrentProcessId() == Ok(browser_pid as i32)
            && focused.CurrentControlType() == Ok(UIA_ButtonControlTypeId)
            && !has_document_or_strip_ancestor(&walker, &focused, true)
        {
            let mut has_dialog_ctx = false;
            let mut cur = focused.clone();
            for _ in 0..5 {
                let Ok(parent) = walker.GetParentElement(&cur) else {
                    break;
                };
                let is_dlg = parent
                    .GetCurrentPropertyValue(UIA_IsDialogPropertyId)
                    .ok()
                    .and_then(|v| bool::try_from(&v).ok())
                    .unwrap_or(false);
                let name_low = parent
                    .CurrentName()
                    .map(|b| b.to_string().to_lowercase())
                    .unwrap_or_default();
                let cls_low = parent
                    .CurrentClassName()
                    .map(|b| b.to_string().to_lowercase())
                    .unwrap_or_default();
                if is_dlg || is_beforeunload_dialog_text_or_class(&name_low, &cls_low) {
                    has_dialog_ctx = true;
                    break;
                }
                cur = parent;
            }
            let btn_name = focused
                .CurrentName()
                .map(|b| b.to_string())
                .unwrap_or_default();
            if classify_beforeunload_button(&btn_name, has_dialog_ctx)
                && invoke_dialog_button(&focused, browser_pid)
            {
                return true;
            }
        }
    }

    // Check B: Owned popup/dialog HWNDs of browser_pid, followed by main browser_hwnd (outside Document/Toolbar/Tabs)
    struct DialogWinsCtx {
        target_pid: u32,
        main_hwnd: HWND,
        popups: Vec<(HWND, bool)>,
    }
    unsafe extern "system" fn enum_dialog_wins_cb(hwnd: HWND, lparam: LPARAM) -> BOOL {
        let ctx = &mut *(lparam.0 as *mut DialogWinsCtx);
        if hwnd == ctx.main_hwnd || !IsWindowVisible(hwnd).as_bool() {
            return BOOL(1);
        }
        let mut pid = 0u32;
        GetWindowThreadProcessId(hwnd, Some(&mut pid));
        if pid != ctx.target_pid {
            return BOOL(1);
        }
        let is_owned = GetWindow(hwnd, GW_OWNER).ok() == Some(ctx.main_hwnd);
        let mut r = RECT::default();
        let small_popup = GetWindowRect(hwnd, &mut r).is_ok()
            && (120..=900).contains(&(r.right - r.left))
            && (60..=520).contains(&(r.bottom - r.top));
        if is_owned || small_popup {
            ctx.popups.push((hwnd, is_owned));
        }
        BOOL(1)
    }

    let mut ctx = DialogWinsCtx {
        target_pid: browser_pid,
        main_hwnd: browser_hwnd,
        popups: Vec::with_capacity(4),
    };
    let _ = EnumWindows(
        Some(enum_dialog_wins_cb),
        LPARAM(&mut ctx as *mut _ as isize),
    );
    ctx.popups.sort_by_key(|(_, owned)| if *owned { 0u8 } else { 1u8 });

    let mut candidates: Vec<(HWND, bool)> = ctx.popups;
    candidates.push((browser_hwnd, false));

    for (cand_hwnd, is_owned) in candidates {
        let mut wbuf = [0u16; 160];
        let wn = GetWindowTextW(cand_hwnd, &mut wbuf);
        let wtitle_low = if wn > 0 {
            String::from_utf16_lossy(&wbuf[..wn as usize]).to_lowercase()
        } else {
            String::new()
        };
        let win_is_popup_dialog = cand_hwnd != browser_hwnd
            && (is_owned || is_beforeunload_dialog_text_or_class(&wtitle_low, ""));

        let Ok(cand_root) = uia.ElementFromHandle(cand_hwnd) else {
            continue;
        };

        let mut queue: VecDeque<(IUIAutomationElement, u8, bool)> = VecDeque::with_capacity(32);
        queue.push_back((cand_root, 0, win_is_popup_dialog));
        let mut visited = 0u32;
        let mut seen_beforeunload_text = win_is_popup_dialog;

        while let Some((el, depth, mut in_dialog)) = queue.pop_front() {
            visited += 1;
            if visited > 140 {
                break;
            }
            let ct = el.CurrentControlType().unwrap_or_default();
            if depth > 0
                && (ct == UIA_DocumentControlTypeId
                    || ct == UIA_TabControlTypeId
                    || ct == UIA_ToolBarControlTypeId)
            {
                continue;
            }

            let name = el.CurrentName().map(|b| b.to_string()).unwrap_or_default();
            let name_low = name.to_lowercase();
            let cls_low = el
                .CurrentClassName()
                .map(|b| b.to_string().to_lowercase())
                .unwrap_or_default();
            let is_dlg_prop = el
                .GetCurrentPropertyValue(UIA_IsDialogPropertyId)
                .ok()
                .and_then(|v| bool::try_from(&v).ok())
                .unwrap_or(false);
            let is_beforeunload_marker = is_beforeunload_dialog_text_or_class(&name_low, &cls_low);
            if is_beforeunload_marker {
                seen_beforeunload_text = true;
            }
            if is_dlg_prop || is_beforeunload_marker {
                in_dialog = true;
            }

            if ct == UIA_ButtonControlTypeId
                && classify_beforeunload_button(&name, in_dialog || seen_beforeunload_text)
                && invoke_dialog_button(&el, browser_pid)
            {
                return true;
            }

            if depth >= 12 {
                continue;
            }
            let Ok(mut child) = walker.GetFirstChildElement(&el) else {
                continue;
            };
            let mut siblings = 0u32;
            loop {
                siblings += 1;
                if siblings <= 24 {
                    queue.push_back((child.clone(), depth + 1, in_dialog));
                }
                match walker.GetNextSiblingElement(&child) {
                    Ok(next) => child = next,
                    Err(_) => break,
                }
            }
        }
    }

    false
}

/// Queues navigation of an already-open YouTube / YouTube Music browser tab to `url` on a single
/// serialized worker thread (superseding stale pending requests, verifying foreground focus before
/// `SendInput`, and never modifying the user's clipboard), then restores focus to `restore_hwnd`.
pub fn navigate_or_open_youtube_tab(
    url: &str,
    prefer_yt_music: bool,
    tab_hint: Option<BrowserTabHint>,
    restore_hwnd: isize,
) {
    let seq = NAV_SEQ.fetch_add(1, Ordering::AcqRel) + 1;
    let _ = nav_worker_tx().send(NavJob {
        seq,
        url: url.to_string(),
        prefer_yt_music,
        tab_hint,
        restore_hwnd,
    });
}

fn execute_navigate_or_open_youtube_tab(job: &NavJob) {
    if is_superseded(job.seq) {
        return;
    }
    // `ComGuard` MUST be declared first in this function so every `IUIAutomation*` handle inside
    // drops strictly BEFORE `CoUninitialize()`.
    let _com = ComGuard::init_mta();

    let mut wins = Vec::with_capacity(6);
    let mut tmp_cache = HashMap::new();
    collect_browser_windows(&mut wins, &mut tmp_cache);
    if is_superseded(job.seq) {
        return;
    }

    let hint_hwnd = job.tab_hint.as_ref().map(|h| h.hwnd).unwrap_or(0);
    let hint_index = job.tab_hint.as_ref().and_then(|h| h.tab_index);
    let mut navigated_hwnd: Option<(HWND, bool)> = None;

    unsafe {
        if !wins.is_empty() {
            if let Some(scanner) = UiaTabScanner::new() {
                let mut best: Option<(HWND, IUIAutomationElement, i32, bool)> = None;
                for &hwnd in &wins {
                    if is_superseded(job.seq) {
                        return;
                    }
                    let Ok(root_el) = scanner.uia.ElementFromHandle(hwnd) else {
                        continue;
                    };
                    let Some((tabs, use_cached)) = find_browser_tab_items(&scanner, &root_el)
                    else {
                        continue;
                    };
                    let len = tabs.Length().unwrap_or(0);
                    for i in 0..len {
                        let Ok(tab_el) = tabs.GetElement(i) else {
                            continue;
                        };
                        let Some(name_str) = tab_item_name(&tab_el, use_cached) else {
                            continue;
                        };
                        let low = name_str.to_lowercase();
                        let is_ytm =
                            low.contains("youtube music") || low.contains("music.youtube.com");
                        let is_yt = low.contains("youtube") || low.contains("youtu.be");
                        if !is_ytm && !is_yt {
                            continue;
                        }
                        let mut sc = if is_ytm {
                            if job.prefer_yt_music { 120 } else { 60 }
                        } else if !job.prefer_yt_music {
                            120
                        } else {
                            60
                        };
                        if hint_hwnd != 0 && hwnd.0 as isize == hint_hwnd {
                            sc += 35;
                            if hint_index == Some(i as usize) {
                                sc += 50;
                            }
                        }
                        if low.contains("audio playing")
                            || low.contains("đang phát âm thanh")
                            || low.contains("playing audio")
                            || low.contains("正在播放")
                        {
                            sc += 25;
                        }
                        if best.as_ref().map(|b| sc > b.2).unwrap_or(true) {
                            best = Some((hwnd, tab_el, sc, is_ytm));
                        }
                    }
                }

                if is_superseded(job.seq) {
                    return;
                }

                if let Some((browser_hwnd, tab_el, _, tab_is_ytm)) = best {
                    let was_minimized = IsIconic(browser_hwnd).as_bool();
                    bring_window_to_front(browser_hwnd);
                    if was_minimized {
                        std::thread::sleep(Duration::from_millis(70));
                    }
                    if is_superseded(job.seq) {
                        return;
                    }
                    let _ = activate_uia_tab(&tab_el);
                    std::thread::sleep(Duration::from_millis(45));
                    if is_superseded(job.seq) || !is_foreground(browser_hwnd) {
                        return;
                    }

                    let mut browser_pid = 0u32;
                    GetWindowThreadProcessId(browser_hwnd, Some(&mut browser_pid));
                    if try_confirm_leave_site_dialog(&scanner.uia, browser_hwnd, browser_pid) {
                        std::thread::sleep(Duration::from_millis(30));
                    }
                    if is_superseded(job.seq) || !is_foreground(browser_hwnd) {
                        return;
                    }

                    // Move focus cleanly into browser Omnibox before querying/editing URL bar
                    if !send_vk_tap_if_fg(browser_hwnd, VK_L, true) {
                        return;
                    }
                    std::thread::sleep(Duration::from_millis(35));
                    if is_superseded(job.seq) || !is_foreground(browser_hwnd) {
                        return;
                    }

                    let mut set_ok = false;
                    if let Ok(root_el) = scanner.uia.ElementFromHandle(browser_hwnd) {
                        if let Some(edit_el) = find_browser_address_bar(
                            &scanner.uia,
                            &root_el,
                            browser_hwnd,
                            browser_pid,
                        ) {
                            let _ = edit_el.SetFocus();
                            if let Ok(vp) = edit_el
                                .GetCurrentPatternAs::<IUIAutomationValuePattern>(UIA_ValuePatternId)
                            {
                                if vp.SetValue(&BSTR::from(&job.url)).is_ok() {
                                    std::thread::sleep(Duration::from_millis(20));
                                    if send_vk_tap_if_fg(browser_hwnd, VK_RETURN, false) {
                                        set_ok = true;
                                    }
                                }
                            }
                        }
                    }
                    if !set_ok {
                        if !is_foreground(browser_hwnd) || is_superseded(job.seq) {
                            return;
                        }
                        if send_vk_tap_if_fg(browser_hwnd, VK_L, true) {
                            std::thread::sleep(Duration::from_millis(25));
                            if send_unicode_text_guarded(browser_hwnd, job.seq, &job.url) {
                                std::thread::sleep(Duration::from_millis(15));
                                let _ = send_vk_tap_if_fg(browser_hwnd, VK_RETURN, false);
                            }
                        }
                    }

                    // Poll & auto-confirm "Leave site?" (beforeunload) modal before restoring focus
                    let max_wait = Duration::from_millis(if tab_is_ytm || job.prefer_yt_music {
                        520
                    } else {
                        200
                    });
                    let poll_start = Instant::now();
                    while poll_start.elapsed() < max_wait {
                        if is_superseded(job.seq) {
                            break;
                        }
                        std::thread::sleep(Duration::from_millis(25));
                        if try_confirm_leave_site_dialog(&scanner.uia, browser_hwnd, browser_pid) {
                            std::thread::sleep(Duration::from_millis(35));
                            break;
                        }
                    }
                    navigated_hwnd = Some((browser_hwnd, was_minimized));
                }
            }
        }

        if !is_superseded(job.seq) {
            if let Some((browser_hwnd, was_minimized)) = navigated_hwnd {
                if was_minimized {
                    let _ = ShowWindow(browser_hwnd, SW_MINIMIZE);
                }
                if job.restore_hwnd != 0 && job.restore_hwnd != browser_hwnd.0 as isize {
                    let rh = HWND(job.restore_hwnd as *mut _);
                    if IsWindow(rh).as_bool() {
                        bring_window_to_front(rh);
                    }
                }
            } else {
                crate::system::open_file_path(&job.url);
                std::thread::sleep(Duration::from_millis(220));
                if !is_superseded(job.seq) && job.restore_hwnd != 0 {
                    let rh = HWND(job.restore_hwnd as *mut _);
                    if IsWindow(rh).as_bool() {
                        bring_window_to_front(rh);
                    }
                }
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn beforeunload_dialog_classifier_accepts_leave_and_rejects_cancel_or_arbitrary() {
        assert!(classify_beforeunload_button("Leave", true));
        assert!(classify_beforeunload_button("Rời khỏi", true));
        assert!(classify_beforeunload_button("Leave Page", true));
        assert!(classify_beforeunload_button("离开", true));
        assert!(classify_beforeunload_button("Quitter", true));

        assert!(!classify_beforeunload_button("Cancel", true));
        assert!(!classify_beforeunload_button("Hủy", true));
        assert!(!classify_beforeunload_button("Stay", true));
        assert!(!classify_beforeunload_button("Back", true));
        assert!(!classify_beforeunload_button("Close", true));
        // Focused unrelated dialog actions must NEVER be auto-clicked
        assert!(!classify_beforeunload_button("Allow", true));
        assert!(!classify_beforeunload_button("Delete", true));
        assert!(!classify_beforeunload_button("Save", true));
        // Never allow confirmation outside an identified dialog context
        assert!(!classify_beforeunload_button("Leave", false));
    }
}
