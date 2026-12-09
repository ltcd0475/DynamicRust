use std::collections::{HashMap, HashSet};
use std::hash::{Hash, Hasher};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::mpsc::{self, RecvTimeoutError, Sender};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};
use windows::core::{Interface, VARIANT};
use windows::Foundation::TypedEventHandler;
use windows::UI::Notifications::Management::{
    UserNotificationListener, UserNotificationListenerAccessStatus,
};
use windows::UI::Notifications::{
    KnownNotificationBindings, NotificationKinds, UserNotificationChangedEventArgs,
};
use windows::Win32::Foundation::{CloseHandle, BOOL, HWND, LPARAM, WPARAM};
use windows::Win32::System::Com::{
    CoCreateInstance, CoInitializeEx, CoUninitialize, CLSCTX_INPROC_SERVER, COINIT_MULTITHREADED,
};
use windows::Win32::System::Threading::{
    AttachThreadInput, GetCurrentProcessId, GetCurrentThreadId, OpenProcess,
    QueryFullProcessImageNameW, PROCESS_NAME_WIN32, PROCESS_QUERY_LIMITED_INFORMATION,
};
use windows::Win32::UI::Accessibility::{
    CUIAutomation, CUIAutomation8, IUIAutomation, IUIAutomation2, IUIAutomationCacheRequest,
    IUIAutomationCondition, IUIAutomationElement, IUIAutomationInvokePattern,
    IUIAutomationLegacyIAccessiblePattern, IUIAutomationRangeValuePattern,
    IUIAutomationSelectionItemPattern, IUIAutomationTogglePattern, IUIAutomationTreeWalker,
    IUIAutomationValuePattern, ToggleState_On, TreeScope_Descendants, TreeScope_Element,
    UIA_AutomationIdPropertyId, UIA_ControlTypePropertyId, UIA_DocumentControlTypeId,
    UIA_EditControlTypeId, UIA_InvokePatternId, UIA_LegacyIAccessiblePatternId, UIA_NamePropertyId,
    UIA_RangeValuePatternId, UIA_SelectionItemPatternId, UIA_TabControlTypeId,
    UIA_TabItemControlTypeId, UIA_TogglePatternId, UIA_ValuePatternId,
};
use windows::Win32::UI::WindowsAndMessaging::{
    AllowSetForegroundWindow, BringWindowToTop, EnumWindows, GetClassNameW, GetForegroundWindow,
    GetWindowTextLengthW, GetWindowTextW, GetWindowThreadProcessId, IsIconic, IsWindow,
    IsWindowVisible, PostMessageW, SetForegroundWindow, ShowWindow, SwitchToThisWindow, ASFW_ANY,
    SW_RESTORE,
};

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct NotifBanner {
    pub id: u64,
    pub app_name: String,
    pub title: String,
    pub body: String,
    pub accent_hex: &'static str,
    pub badge_text: &'static str,
    pub target_hwnd: isize,
    pub app_match_hint: String,
    /// If > 0, indicates a browser-tab unread count fallback (e.g. "(3) Instagram").
    pub unread_count: u32,
}

pub struct NotificationController {
    pub latest: Arc<Mutex<Option<NotifBanner>>>,
    pub enabled_flag: Arc<AtomicBool>,
    pub wake_tx: Sender<NotifWake>,
}

#[derive(Clone, Copy, Debug)]
pub enum NotifWake {
    ToastChanged,
    ConfigChanged,
}

fn sanitize_notif_text(raw: &str, max_chars: usize) -> String {
    let mut out = String::with_capacity(raw.len().min(max_chars));
    let mut prev_space = false;
    let mut char_count = 0usize;
    for ch in raw.chars() {
        let mapped = if ch.is_control() { ' ' } else { ch };
        if mapped == ' ' {
            if prev_space || out.is_empty() {
                continue;
            }
            prev_space = true;
        } else {
            prev_space = false;
        }
        out.push(mapped);
        char_count += 1;
        if char_count >= max_chars {
            break;
        }
    }
    if out.ends_with(' ') {
        out.pop();
    }
    out
}

fn hash_text(a: &str, b: &str, c: &str) -> u64 {
    let mut h = std::collections::hash_map::DefaultHasher::new();
    a.hash(&mut h);
    0xffu8.hash(&mut h);
    b.hash(&mut h);
    0xffu8.hash(&mut h);
    c.hash(&mut h);
    h.finish()
}

fn contains_ascii_ci(haystack: &str, needle: &str) -> bool {
    let nb = needle.as_bytes();
    let hb = haystack.as_bytes();
    if nb.is_empty() || nb.len() > hb.len() {
        return false;
    }
    hb.windows(nb.len()).any(|w| w.eq_ignore_ascii_case(nb))
}

fn classify_brand(
    app_name: &str,
    title: &str,
    body: &str,
) -> (&'static str, &'static str, Option<&'static str>) {
    let has = |needle: &str| {
        contains_ascii_ci(app_name, needle)
            || contains_ascii_ci(title, needle)
            || contains_ascii_ci(body, needle)
    };
    // Check Threads before Instagram (Threads notifications sometimes mention Instagram/Meta)
    if has("threads.net") || has("threads.com") || has("threads") {
        return ("#E2E8F0", "@", Some("Threads"));
    }
    if has("instagram") {
        return ("#E1306C", "IG", Some("Instagram"));
    }
    if has("messenger") {
        return ("#A033FF", "M", Some("Messenger"));
    }
    if has("facebook") {
        return ("#1877F2", "f", Some("Facebook"));
    }
    if has("zalo") {
        return ("#0068FF", "Z", Some("Zalo"));
    }
    if has("discord") {
        return ("#5865F2", "D", Some("Discord"));
    }
    if has("telegram") {
        return ("#26A5E4", "TG", Some("Telegram"));
    }
    if has("whatsapp") {
        return ("#25D366", "WA", Some("WhatsApp"));
    }
    if has("tiktok") {
        return ("#FE2C55", "TT", Some("TikTok"));
    }
    if has("youtube") {
        return ("#FF0033", "YT", Some("YouTube"));
    }
    if has("gmail") || has("mail") || has("outlook") {
        return ("#EA4335", "M", None);
    }
    if has("chrome") {
        return ("#4285F4", "C", None);
    }
    if has("edge") {
        return ("#0078D4", "E", None);
    }
    if has("coccoc")
        || app_name.to_lowercase().contains("cốc cốc")
        || title.to_lowercase().contains("cốc cốc")
    {
        return ("#34D399", "CC", None);
    }
    ("#38BDF8", "!", None)
}

fn strip_browser_suffix(raw: &str) -> String {
    raw.split(" - Google Chrome")
        .next()
        .unwrap_or(raw)
        .split(" - Microsoft")
        .next()
        .unwrap_or(raw)
        .split(" - Cốc Cốc")
        .next()
        .unwrap_or(raw)
        .split(" - Brave")
        .next()
        .unwrap_or(raw)
        .split(" — Mozilla Firefox")
        .next()
        .unwrap_or(raw)
        .split(" - Opera")
        .next()
        .unwrap_or(raw)
        .split(" — Zen Browser")
        .next()
        .unwrap_or(raw)
        .split(" - Audio playing")
        .next()
        .unwrap_or(raw)
        .split(" - Đang phát âm thanh")
        .next()
        .unwrap_or(raw)
        .trim()
        .to_string()
}

/// Parses a browser window or background tab title like "(2) Threads", "(1) Instagram", "(9+) Messenger".
fn parse_social_tab_unread(raw_title: &str) -> Option<(&'static str, u32, String)> {
    let trimmed = raw_title.trim();
    if !trimmed.starts_with('(') {
        return None;
    }
    let close_idx = trimmed.find(')')?;
    let num_str = trimmed[1..close_idx].trim().trim_end_matches('+');
    let count: u32 = num_str.parse().ok()?;
    if count == 0 {
        return None;
    }
    let rest = trimmed[close_idx + 1..].trim();
    let brand = if contains_ascii_ci(rest, "threads") {
        "Threads"
    } else if contains_ascii_ci(rest, "instagram") {
        "Instagram"
    } else if contains_ascii_ci(rest, "messenger") {
        "Messenger"
    } else if contains_ascii_ci(rest, "facebook") {
        "Facebook"
    } else if contains_ascii_ci(rest, "zalo") {
        "Zalo"
    } else {
        return None;
    };
    Some((brand, count, strip_browser_suffix(rest)))
}

fn is_generic_brand_title(brand: &str, clean_tab: &str) -> bool {
    let t = clean_tab.trim();
    t.is_empty() || t.eq_ignore_ascii_case(brand)
}

pub(crate) fn window_exe_name(hwnd: HWND) -> Option<String> {
    unsafe {
        let mut pid = 0u32;
        GetWindowThreadProcessId(hwnd, Some(&mut pid));
        if pid == 0 {
            return None;
        }
        let handle = OpenProcess(PROCESS_QUERY_LIMITED_INFORMATION, false, pid).ok()?;
        let mut buf = [0u16; 300];
        let mut len = buf.len() as u32;
        let ok = QueryFullProcessImageNameW(
            handle,
            PROCESS_NAME_WIN32,
            windows::core::PWSTR(buf.as_mut_ptr()),
            &mut len,
        )
        .is_ok();
        let _ = CloseHandle(handle);
        if !ok || len == 0 {
            return None;
        }
        let path = String::from_utf16_lossy(&buf[..len as usize]);
        let exe = path.rsplit('\\').next().unwrap_or(&path);
        Some(exe.to_ascii_lowercase())
    }
}

/// Reliably restores and brings `hwnd` to the foreground even when called from a
/// non-activating (`WS_EX_NOACTIVATE`) overlay process!
pub(crate) unsafe fn bring_window_to_front(hwnd: HWND) {
    if !IsWindow(hwnd).as_bool() {
        return;
    }
    let _ = AllowSetForegroundWindow(ASFW_ANY);
    if IsIconic(hwnd).as_bool() {
        let _ = ShowWindow(hwnd, SW_RESTORE);
    }
    // SwitchToThisWindow (Alt+Tab API) reliably activates from a WS_EX_NOACTIVATE overlay!
    SwitchToThisWindow(hwnd, true);
    let fg = GetForegroundWindow();
    let fg_tid = if !fg.is_invalid() {
        GetWindowThreadProcessId(fg, None)
    } else {
        0
    };
    let cur_tid = GetCurrentThreadId();
    let attached = fg_tid != 0
        && fg_tid != cur_tid
        && AttachThreadInput(cur_tid, fg_tid, true).as_bool();
    let _ = BringWindowToTop(hwnd);
    let _ = SetForegroundWindow(hwnd);
    if attached {
        let _ = AttachThreadInput(cur_tid, fg_tid, false);
    }
}

/// Activates a browser `TabItem` UIA element using SelectionItem -> Invoke -> LegacyIAccessible fallback
/// (covers Chrome 130+, Edge, Brave, Cốc Cốc, Firefox, Opera, Vivaldi, Zen!).
pub(crate) unsafe fn activate_uia_tab(tab_el: &IUIAutomationElement) -> bool {
    if let Ok(sel) =
        tab_el.GetCurrentPatternAs::<IUIAutomationSelectionItemPattern>(UIA_SelectionItemPatternId)
    {
        if sel.Select().is_ok() {
            return true;
        }
    }
    if let Ok(inv) =
        tab_el.GetCurrentPatternAs::<IUIAutomationInvokePattern>(UIA_InvokePatternId)
    {
        if inv.Invoke().is_ok() {
            return true;
        }
    }
    if let Ok(leg) = tab_el
        .GetCurrentPatternAs::<IUIAutomationLegacyIAccessiblePattern>(UIA_LegacyIAccessiblePatternId)
    {
        if leg.DoDefaultAction().is_ok() {
            return true;
        }
    }
    false
}

/// Checks whether an HWND actually belongs to a real web browser process (filtering out Electron apps
/// like VS Code, Discord, Spotify, Slack, etc. that also use `Chrome_WidgetWin_1`!).
fn check_is_browser_process(hwnd: HWND) -> bool {
    let Some(exe) = window_exe_name(hwnd) else {
        return false;
    };
    matches!(
        exe.as_str(),
        "chrome.exe"
            | "msedge.exe"
            | "browser.exe"
            | "coccoc.exe"
            | "brave.exe"
            | "opera.exe"
            | "vivaldi.exe"
            | "firefox.exe"
            | "zen.exe"
            | "arc.exe"
            | "floorp.exe"
            | "waterfox.exe"
    )
}

/// Enumerates visible top-level Chromium/Firefox browser windows, filtering out Electron apps
/// with a per-HWND cache (0 process queries on repeat calls!).
pub(crate) fn collect_browser_windows(
    out: &mut Vec<HWND>,
    browser_cache: &mut HashMap<isize, bool>,
) {
    out.clear();
    struct Ctx<'a> {
        cls: [u16; 48],
        wins: &'a mut Vec<HWND>,
        cache: &'a mut HashMap<isize, bool>,
    }
    unsafe extern "system" fn cb(hwnd: HWND, lparam: LPARAM) -> BOOL {
        let ctx = &mut *(lparam.0 as *mut Ctx<'_>);
        if !IsWindowVisible(hwnd).as_bool() {
            return BOOL(1);
        }
        let tlen = GetWindowTextLengthW(hwnd);
        if tlen <= 0 {
            return BOOL(1);
        }
        let clen = GetClassNameW(hwnd, &mut ctx.cls);
        if clen <= 0 {
            return BOOL(1);
        }
        let s = &ctx.cls[..clen as usize];
        const CHROMIUM: [u16; 18] = [
            b'C' as u16, b'h' as u16, b'r' as u16, b'o' as u16, b'm' as u16, b'e' as u16,
            b'_' as u16, b'W' as u16, b'i' as u16, b'd' as u16, b'g' as u16, b'e' as u16,
            b't' as u16, b'W' as u16, b'i' as u16, b'n' as u16, b'_' as u16, b'1' as u16,
        ];
        const FIREFOX: [u16; 18] = [
            b'M' as u16, b'o' as u16, b'z' as u16, b'i' as u16, b'l' as u16, b'l' as u16,
            b'a' as u16, b'W' as u16, b'i' as u16, b'n' as u16, b'd' as u16, b'o' as u16,
            b'w' as u16, b'C' as u16, b'l' as u16, b'a' as u16, b's' as u16, b's' as u16,
        ];
        if s == CHROMIUM || s == FIREFOX {
            let h = hwnd.0 as isize;
            let is_browser = *ctx
                .cache
                .entry(h)
                .or_insert_with(|| check_is_browser_process(hwnd));
            if is_browser {
                ctx.wins.push(hwnd);
            }
        }
        BOOL(1)
    }
    let mut ctx = Ctx {
        cls: [0u16; 48],
        wins: out,
        cache: browser_cache,
    };
    unsafe {
        let _ = EnumWindows(Some(cb), LPARAM(&mut ctx as *mut _ as isize));
    }
    if browser_cache.len() > 64 {
        browser_cache.retain(|&h, _| unsafe { IsWindow(HWND(h as *mut _)).as_bool() });
    }
}

/// Pre-built UIA resources + per-HWND TabStrip cache (including negative caching!) so background
/// tab scans NEVER traverse web DOM or non-tabbed popup windows!
pub(crate) struct UiaTabScanner {
    pub(crate) uia: IUIAutomation,
    tab_item_cond: IUIAutomationCondition,
    no_doc_walker: Option<IUIAutomationTreeWalker>,
    name_cache_req: Option<IUIAutomationCacheRequest>,
    /// Cached `UIA_TabControlTypeId` (TabStrip) container per browser HWND (`None` = negative cache for popup/PWA).
    tab_strip_cache: HashMap<isize, Option<IUIAutomationElement>>,
}

impl UiaTabScanner {
    pub(crate) fn new() -> Option<Self> {
        unsafe {
            let uia: IUIAutomation =
                CoCreateInstance(&CUIAutomation8, None, CLSCTX_INPROC_SERVER)
                    .or_else(|_| CoCreateInstance(&CUIAutomation, None, CLSCTX_INPROC_SERVER))
                    .ok()?;
            // Bound cross-process UIA RPC timeouts tightly so a busy browser UI thread
            // (e.g. Chrome during Alt+Tab / tab switch) can NEVER stall for 1–20 seconds!
            if let Ok(uia2) = uia.cast::<IUIAutomation2>() {
                let _ = uia2.SetConnectionTimeout(250);
                let _ = uia2.SetTransactionTimeout(400);
            }
            let tab_item_val = VARIANT::from(UIA_TabItemControlTypeId.0);
            let tab_item_cond = uia
                .CreatePropertyCondition(UIA_ControlTypePropertyId, &tab_item_val)
                .ok()?;

            // Tree walker that strictly skips UIA_DocumentControlTypeId (web page DOM!)
            let no_doc_walker = (|| -> Option<IUIAutomationTreeWalker> {
                let doc_val = VARIANT::from(UIA_DocumentControlTypeId.0);
                let doc_cond = uia
                    .CreatePropertyCondition(UIA_ControlTypePropertyId, &doc_val)
                    .ok()?;
                let not_doc = uia.CreateNotCondition(&doc_cond).ok()?;
                uia.CreateTreeWalker(&not_doc).ok()
            })();

            // CacheRequest batch-fetches UIA_NamePropertyId for all tabs in ONE cross-process IPC call!
            let name_cache_req = (|| -> Option<IUIAutomationCacheRequest> {
                let req = uia.CreateCacheRequest().ok()?;
                req.AddProperty(UIA_NamePropertyId).ok()?;
                req.SetTreeScope(TreeScope_Element).ok()?;
                Some(req)
            })();

            Some(Self {
                uia,
                tab_item_cond,
                no_doc_walker,
                name_cache_req,
                tab_strip_cache: HashMap::new(),
            })
        }
    }

    /// Bounded shallow DFS using `no_doc_walker` to locate the browser's TabStrip container
    /// WITHOUT ever entering the web page `Document` tree!
    fn find_tab_strip_element(&self, root: &IUIAutomationElement) -> Option<IUIAutomationElement> {
        let walker = self.no_doc_walker.as_ref()?;
        let mut stack: Vec<(IUIAutomationElement, u8)> = Vec::with_capacity(16);
        stack.push((root.clone(), 0));
        let mut visited = 0u32;

        unsafe {
            while let Some((el, depth)) = stack.pop() {
                visited += 1;
                if visited > 96 {
                    break;
                }
                if depth > 0 {
                    if let Ok(ct) = el.CurrentControlType() {
                        if ct == UIA_TabControlTypeId {
                            return Some(el);
                        }
                    }
                }
                if depth >= 10 {
                    continue;
                }
                let Ok(mut child) = walker.GetFirstChildElement(&el) else {
                    continue;
                };
                let mut siblings = 0u32;
                loop {
                    siblings += 1;
                    if siblings <= 16 {
                        stack.push((child.clone(), depth + 1));
                    }
                    match walker.GetNextSiblingElement(&child) {
                        Ok(next) => child = next,
                        Err(_) => break,
                    }
                }
            }
        }
        None
    }

    fn scan_window_tabs(
        &mut self,
        hwnd: HWND,
        seen_brand_in_win: &mut HashSet<(isize, &'static str)>,
        found: &mut Vec<(isize, &'static str, u32, String)>,
    ) {
        let h = hwnd.0 as isize;
        let tab_strip = if let Some(cached) = self.tab_strip_cache.get(&h) {
            let Some(el) = cached else {
                return; // Negative-cached popup/PWA window without TabStrip
            };
            el.clone()
        } else {
            let Ok(root_el) = (unsafe { self.uia.ElementFromHandle(hwnd) }) else {
                return;
            };
            let strip = self.find_tab_strip_element(&root_el);
            self.tab_strip_cache.insert(h, strip.clone());
            let Some(el) = strip else {
                return;
            };
            el
        };

        unsafe {
            let tabs_res = if let Some(ref req) = self.name_cache_req {
                tab_strip.FindAllBuildCache(TreeScope_Descendants, &self.tab_item_cond, req)
            } else {
                tab_strip.FindAll(TreeScope_Descendants, &self.tab_item_cond)
            };

            let Ok(tabs) = tabs_res else {
                // Stale cached TabStrip (e.g., browser recreated chrome) — evict for next pass
                self.tab_strip_cache.remove(&h);
                return;
            };
            let len = tabs.Length().unwrap_or(0);
            if len == 0 {
                // Could be a stale TabStrip reference
                self.tab_strip_cache.remove(&h);
                return;
            }
            let use_cached = self.name_cache_req.is_some();
            for i in 0..len {
                let Ok(tab_el) = tabs.GetElement(i) else {
                    continue;
                };
                let name_res = if use_cached {
                    tab_el.CachedName()
                } else {
                    tab_el.CurrentName()
                };
                let Ok(bstr_name) = name_res else {
                    continue;
                };
                let name = bstr_name.to_string();
                if !name.starts_with('(') {
                    continue;
                }
                if let Some((brand, count, clean_tab)) = parse_social_tab_unread(&name) {
                    if seen_brand_in_win.insert((h, brand)) {
                        found.push((h, brand, count, sanitize_notif_text(&clean_tab, 120)));
                    }
                }
            }
        }
    }

    fn prune_closed_windows(&mut self, live_wins: &[HWND]) {
        self.tab_strip_cache
            .retain(|&h, _| live_wins.iter().any(|w| w.0 as isize == h));
    }
}

/// Scans BOTH active browser titles AND ALL background browser tabs via cached TabStrip UIA!
fn scan_all_social_tabs(
    browser_wins: &[HWND],
    scanner: &mut Option<UiaTabScanner>,
    scan_background_uia: bool,
) -> Vec<(isize, &'static str, u32, String)> {
    let mut found: Vec<(isize, &'static str, u32, String)> = Vec::new();
    if browser_wins.is_empty() {
        if let Some(s) = scanner.as_mut() {
            s.tab_strip_cache.clear();
        }
        return found;
    }

    let mut seen_brand_in_win: HashSet<(isize, &'static str)> = HashSet::new();

    // Fast path: check active window titles first (zero allocs unless starting with '(')
    let mut buf = [0u16; 256];
    for &hwnd in browser_wins {
        let copied = unsafe { GetWindowTextW(hwnd, &mut buf) };
        if copied >= 6 && buf[0] == b'(' as u16 {
            let title = String::from_utf16_lossy(&buf[..copied as usize]);
            if let Some((brand, count, clean_tab)) = parse_social_tab_unread(&title) {
                let h = hwnd.0 as isize;
                if seen_brand_in_win.insert((h, brand)) {
                    found.push((h, brand, count, sanitize_notif_text(&clean_tab, 120)));
                }
            }
        }
    }

    // Background tabs path via cached TabStrip + FindAllBuildCache (0 web DOM traversal!)
    if scan_background_uia {
        let fg = unsafe { GetForegroundWindow() };
        if let Some(s) = scanner.as_mut() {
            s.prune_closed_windows(browser_wins);
            for &hwnd in browser_wins {
                // Skip cross-process UIA on the actively focused browser window so we never
                // contend with Chrome's UI thread during Alt+Tab or active typing (its active
                // title was already inspected above via zero-IPC GetWindowTextW).
                if hwnd == fg {
                    continue;
                }
                s.scan_window_tabs(hwnd, &mut seen_brand_in_win, &mut found);
            }
        }
    }

    found
}

/// Switches a browser window directly to the matching background tab via UI Automation (returns true if found).
fn try_select_browser_tab(hwnd: HWND, brand_hint: &str) -> bool {
    if brand_hint.is_empty() {
        return false;
    }
    let Some(scanner) = UiaTabScanner::new() else {
        return false;
    };
    unsafe {
        let Ok(root_el) = scanner.uia.ElementFromHandle(hwnd) else {
            return false;
        };
        let Some((tabs, use_cached)) = find_browser_tab_items(&scanner, &root_el) else {
            return false;
        };
        let len = tabs.Length().unwrap_or(0);
        for i in 0..len {
            let Ok(tab_el) = tabs.GetElement(i) else {
                continue;
            };
            let name_res = if use_cached {
                tab_el.CachedName()
            } else {
                tab_el.CurrentName()
            };
            let Ok(name) = name_res else {
                continue;
            };
            if contains_ascii_ci(&name.to_string(), brand_hint) && activate_uia_tab(&tab_el) {
                return true;
            }
        }
    }
    false
}

/// Brings the notification's source browser/app window to the foreground (and switches to the exact tab!).
pub fn activate_notification_target(target_hwnd: isize, app_match_hint: &str) {
    let hint = app_match_hint.to_string();
    let _ = std::thread::Builder::new()
        .name("notif-activate".to_string())
        .stack_size(256 * 1024)
        .spawn(move || unsafe {
            let com_ok = CoInitializeEx(None, COINIT_MULTITHREADED).is_ok();
            if target_hwnd != 0 {
                let hwnd = HWND(target_hwnd as *mut _);
                if IsWindow(hwnd).as_bool() {
                    bring_window_to_front(hwnd);
                    let _ = try_select_browser_tab(hwnd, &hint);
                    if com_ok {
                        CoUninitialize();
                    }
                    return;
                }
            }
            if !hint.is_empty() {
                struct FindCtx {
                    needle: String,
                    found: Option<HWND>,
                }
                unsafe extern "system" fn find_cb(hwnd: HWND, lparam: LPARAM) -> BOOL {
                    let ctx = &mut *(lparam.0 as *mut FindCtx);
                    if ctx.found.is_some() || !IsWindowVisible(hwnd).as_bool() {
                        return BOOL(1);
                    }
                    let len = GetWindowTextLengthW(hwnd);
                    if len <= 1 || len > 300 {
                        return BOOL(1);
                    }
                    let mut buf = [0u16; 304];
                    let copied = GetWindowTextW(hwnd, &mut buf);
                    if copied > 0 {
                        let t = String::from_utf16_lossy(&buf[..copied as usize]);
                        if contains_ascii_ci(&t, &ctx.needle) {
                            ctx.found = Some(hwnd);
                            return BOOL(0);
                        }
                    }
                    BOOL(1)
                }
                let mut ctx = FindCtx {
                    needle: hint.clone(),
                    found: None,
                };
                let _ = EnumWindows(Some(find_cb), LPARAM(&mut ctx as *mut _ as isize));
                if let Some(hwnd) = ctx.found {
                    bring_window_to_front(hwnd);
                } else {
                    let mut wins = Vec::with_capacity(4);
                    let mut tmp_cache = HashMap::new();
                    collect_browser_windows(&mut wins, &mut tmp_cache);
                    for hwnd in wins {
                        if try_select_browser_tab(hwnd, &hint) {
                            bring_window_to_front(hwnd);
                            break;
                        }
                    }
                }
            }
            if com_ok {
                CoUninitialize();
            }
        });
}

fn expected_browser_exes(raw_app_id: &str, app_name: &str) -> &'static [&'static str] {
    if contains_ascii_ci(raw_app_id, "coccoc")
        || contains_ascii_ci(raw_app_id, "browser.exe")
        || app_name == "Cốc Cốc"
    {
        &["browser.exe", "coccoc.exe"]
    } else if contains_ascii_ci(raw_app_id, "msedge")
        || contains_ascii_ci(raw_app_id, "edge")
        || app_name == "Edge"
    {
        &["msedge.exe"]
    } else if contains_ascii_ci(raw_app_id, "brave") || app_name == "Brave" {
        &["brave.exe"]
    } else if contains_ascii_ci(raw_app_id, "firefox") || app_name == "Firefox" {
        &["firefox.exe"]
    } else if contains_ascii_ci(raw_app_id, "opera") || app_name == "Opera" {
        &["opera.exe"]
    } else if contains_ascii_ci(raw_app_id, "vivaldi") || app_name == "Vivaldi" {
        &["vivaldi.exe"]
    } else if contains_ascii_ci(raw_app_id, "zen") || app_name == "Zen" {
        &["zen.exe"]
    } else if contains_ascii_ci(raw_app_id, "arc") || app_name == "Arc" {
        &["arc.exe"]
    } else if contains_ascii_ci(raw_app_id, "chrome")
        || app_name == "Chrome"
        || app_name == "YouTube"
        || app_name == "YouTube Music"
    {
        &["chrome.exe"]
    } else {
        &[]
    }
}

/// Identifies the exact browser tab that owns a media track so clicking `CHROME` / album art /
/// `1/4` reliably jumps back even after sites like Spotify Web rewrite their tab title on pause!
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct BrowserTabHint {
    pub hwnd: isize,
    pub tab_index: Option<usize>,
    pub tab_title: String,
    /// Optional 11-char YouTube / YouTube Music video ID read from the active browser address bar
    /// (used for privacy-preserving SponsorBlock intro-offset alignment on Official MVs).
    pub video_id: Option<String>,
    /// True when the matched browser tab is Spotify Web (`open.spotify.com`).
    pub is_spotify_web: bool,
}

/// Extracts an 11-character YouTube / YouTube Music video ID from a browser address-bar URL
/// (e.g. `music.youtube.com/watch?v=WgYQhO5D9uk&list=...`, `youtube.com/watch?v=...`, `youtu.be/...`).
pub fn extract_youtube_video_id_from_url(raw_url: &str) -> Option<String> {
    let trimmed = raw_url.trim();
    if trimmed.is_empty() {
        return None;
    }
    let low = trimmed.to_ascii_lowercase();
    let is_yt = low.contains("youtube.com/")
        || low.contains("youtu.be/")
        || low.starts_with("youtube.com/")
        || low.starts_with("music.youtube.com/")
        || low.starts_with("youtu.be/");
    if !is_yt {
        return None;
    }
    let is_valid_id = |s: &str| {
        s.len() == 11
            && s.bytes()
                .all(|b| b.is_ascii_alphanumeric() || b == b'-' || b == b'_')
    };

    // Query parameter `v=XXXXXXXXXXX` (after `?` or `&`)
    if let Some(q_idx) = trimmed.find('?') {
        let query = &trimmed[q_idx + 1..];
        let query = query.split('#').next().unwrap_or(query);
        for pair in query.split('&') {
            if let Some(val) = pair.strip_prefix("v=").or_else(|| pair.strip_prefix("V=")) {
                if is_valid_id(val) {
                    return Some(val.to_string());
                }
            }
        }
    }

    // Path-based forms: `youtu.be/ID`, `/shorts/ID`, `/embed/ID`, `/live/ID`
    for marker in ["youtu.be/", "/shorts/", "/embed/", "/live/"] {
        if let Some(pos) = low.find(marker) {
            let rest = &trimmed[pos + marker.len()..];
            let cand = rest.split(['?', '&', '/', '#']).next().unwrap_or("");
            if is_valid_id(cand) {
                return Some(cand.to_string());
            }
        }
    }
    None
}

/// Reads the YouTube video ID from a browser window's active address bar via UIA (strictly skips
/// web page `Document` DOM, bounded depth <= 10 / visited <= 96). Returns `None` if the active
/// tab is not YouTube or does not match this track.
unsafe fn read_active_browser_youtube_video_id(
    scanner: &UiaTabScanner,
    root_el: &IUIAutomationElement,
    hwnd: HWND,
    title_lower: &str,
    clean_title_lower: &str,
) -> Option<String> {
    let mut wbuf = [0u16; 256];
    let n = GetWindowTextW(hwnd, &mut wbuf);
    if n <= 0 {
        return None;
    }
    let wtitle_lower = String::from_utf16_lossy(&wbuf[..n as usize]).to_lowercase();
    if !wtitle_lower.contains("youtube") {
        return None;
    }
    let title_ok = (title_lower.chars().count() >= 2 && wtitle_lower.contains(title_lower))
        || (clean_title_lower.chars().count() >= 2 && wtitle_lower.contains(clean_title_lower));
    if !title_ok {
        return None;
    }

    let walker = scanner.no_doc_walker.as_ref()?;
    let mut stack: Vec<(IUIAutomationElement, u8)> = Vec::with_capacity(24);
    stack.push((root_el.clone(), 0));
    let mut visited = 0u32;

    while let Some((el, depth)) = stack.pop() {
        visited += 1;
        if visited > 96 {
            break;
        }
        if depth > 0 {
            if let Ok(ct) = el.CurrentControlType() {
                if ct == UIA_EditControlTypeId {
                    if let Ok(vp) =
                        el.GetCurrentPatternAs::<IUIAutomationValuePattern>(UIA_ValuePatternId)
                    {
                        if let Ok(val) = vp.CurrentValue() {
                            if let Some(vid) = extract_youtube_video_id_from_url(&val.to_string()) {
                                return Some(vid);
                            }
                        }
                    }
                }
            }
        }
        if depth >= 10 {
            continue;
        }
        let Ok(mut child) = walker.GetFirstChildElement(&el) else {
            continue;
        };
        let mut siblings = 0u32;
        loop {
            siblings += 1;
            if siblings <= 16 {
                stack.push((child.clone(), depth + 1));
            }
            match walker.GetNextSiblingElement(&child) {
                Ok(next) => child = next,
                Err(_) => break,
            }
        }
    }
    None
}

/// Lists all UIA `TabItem` elements for a browser window, handling BOTH classic horizontal tabs
/// AND Chrome/Edge/Brave/Zen Vertical Tabs — strictly skipping `UIA_DocumentControlTypeId` so we
/// NEVER trigger a full-DOM UIA crawl inside Chrome/Chromium!
pub(crate) unsafe fn find_browser_tab_items(
    scanner: &UiaTabScanner,
    root_el: &IUIAutomationElement,
) -> Option<(windows::Win32::UI::Accessibility::IUIAutomationElementArray, bool)> {
    let query = |container: &IUIAutomationElement| {
        if let Some(ref req) = scanner.name_cache_req {
            container
                .FindAllBuildCache(TreeScope_Descendants, &scanner.tab_item_cond, req)
                .ok()
                .map(|arr| (arr, true))
        } else {
            container
                .FindAll(TreeScope_Descendants, &scanner.tab_item_cond)
                .ok()
                .map(|arr| (arr, false))
        }
    };

    // Walk browser chrome ONLY via `no_doc_walker` (never enters web page Document DOM!),
    // inspecting up to 4 TabControl containers so both horizontal and vertical sidebar tab strips work.
    let walker = scanner.no_doc_walker.as_ref()?;
    let mut stack: Vec<(IUIAutomationElement, u8)> = Vec::with_capacity(16);
    stack.push((root_el.clone(), 0));
    let mut visited = 0u32;
    let mut tab_controls_checked = 0u8;

    while let Some((el, depth)) = stack.pop() {
        visited += 1;
        if visited > 112 {
            break;
        }
        if depth > 0 {
            if let Ok(ct) = el.CurrentControlType() {
                if ct == UIA_TabControlTypeId {
                    tab_controls_checked += 1;
                    if let Some((arr, cached)) = query(&el) {
                        if arr.Length().unwrap_or(0) > 0 {
                            return Some((arr, cached));
                        }
                    }
                    if tab_controls_checked >= 4 {
                        break;
                    }
                    continue;
                }
            }
        }
        if depth >= 10 {
            continue;
        }
        let Ok(mut child) = walker.GetFirstChildElement(&el) else {
            continue;
        };
        let mut siblings = 0u32;
        loop {
            siblings += 1;
            if siblings <= 16 {
                stack.push((child.clone(), depth + 1));
            }
            match walker.GetNextSiblingElement(&child) {
                Ok(next) => child = next,
                Err(_) => break,
            }
        }
    }
    None
}

pub(crate) fn tab_item_name(tab_el: &IUIAutomationElement, use_cached: bool) -> Option<String> {
    unsafe {
        let res = if use_cached {
            tab_el.CachedName()
        } else {
            tab_el.CurrentName()
        };
        res.ok().map(|b| b.to_string())
    }
}

#[allow(clippy::too_many_arguments)]
fn score_media_tab_name(
    tab_lower: &str,
    title_lower: &str,
    clean_title_lower: &str,
    artist_lower: &str,
    full_artist_lower: &str,
    album_lower: &str,
    target_is_playing: bool,
    hint_title_lower: &str,
    same_window_and_index: bool,
) -> i32 {
    let mut score = 0i32;
    let mut matched_identity = false;
    let tab_stripped = strip_browser_suffix(tab_lower);
    let tab_clean = tab_stripped.as_str();

    if title_lower.chars().count() >= 2 && tab_lower.contains(title_lower) {
        score += 140;
        matched_identity = true;
        if tab_clean.starts_with(title_lower) {
            score += 50;
        }
        // Spotify Web & Apple Music Web format playing tab titles as "<Title> • <Artist>" / "<Title> · <Artist>"
        if tab_clean.starts_with(&format!("{title_lower} \u{2022}"))
            || tab_clean.starts_with(&format!("{title_lower} \u{00b7}"))
        {
            score += 70;
        }
    } else if clean_title_lower.chars().count() >= 2 && tab_lower.contains(clean_title_lower) {
        score += 110;
        matched_identity = true;
        if tab_clean.starts_with(clean_title_lower) {
            score += 35;
        }
    }
    if full_artist_lower.chars().count() >= 2
        && full_artist_lower != artist_lower
        && tab_lower.contains(full_artist_lower)
    {
        score += 60;
        matched_identity = true;
    }
    if artist_lower.chars().count() >= 2 && tab_lower.contains(artist_lower) {
        score += 55;
        matched_identity = true;
    }
    if album_lower.chars().count() >= 2
        && album_lower != title_lower
        && tab_lower.contains(album_lower)
    {
        score += 65;
        matched_identity = true;
    }
    if hint_title_lower.chars().count() >= 3
        && (tab_clean == hint_title_lower
            || tab_lower.contains(hint_title_lower)
            || hint_title_lower.contains(tab_clean))
    {
        score += 130;
        matched_identity = true;
    }
    if same_window_and_index {
        score += 105;
        matched_identity = true;
    }

    // Tightness preference: if two tabs both contain the song name (e.g. Spotify Web
    // "Về Đi Em • Trúc Nhân, Rhymastic" vs YouTube "TRÚC NHÂN ft. RHYMASTIC | VỀ ĐI EM | OFFICIAL PERFORMANCE - YouTube"),
    // slightly penalize tabs carrying lots of extra unmatched text/suffixes!
    if matched_identity
        && !title_lower.is_empty()
        && tab_clean.chars().count() > title_lower.chars().count() + full_artist_lower.chars().count() + 18
    {
        score -= 20;
    }

    let tab_is_audio_playing = tab_lower.contains("audio playing")
        || tab_lower.contains("đang phát âm thanh")
        || tab_lower.contains("playing audio")
        || tab_lower.contains("正在播放");
    if tab_is_audio_playing {
        if target_is_playing {
            score += 60;
        } else if !matched_identity {
            // Target track is PAUSED: strongly penalize an unrelated tab that is currently playing
            // (prevents clicking a paused Spotify Web tab from jumping to a playing YouTube Music tab!)
            score -= 65;
        }
    }

    // Brand fallback bonus ONLY when title/artist didn't match (e.g. Spotify Web paused tab title
    // reverted to "Spotify – Web Player"), so "- YouTube" never steals a match from Spotify Web!
    if !matched_identity
        && (tab_lower.contains("spotify")
            || tab_lower.contains("youtube")
            || tab_lower.contains("apple music")
            || tab_lower.contains("soundcloud")
            || tab_lower.contains("zing mp3")
            || tab_lower.contains("nhaccuatui")
            || tab_lower.contains("tidal")
            || tab_lower.contains("deezer"))
    {
        score += 20;
    }
    score
}

/// Inspects open browser tabs in a single UIA pass to detect BOTH:
/// 1. Whether the active track is playing from Apple Music Web (`music.apple.com`), AND
/// 2. The exact `(hwnd, tab_index, tab_title)` owning this track so later tab switches work
///    even when sites like Spotify Web rewrite their tab title to `"Spotify – Web Player"` on pause!
pub fn inspect_browser_media_tab(
    raw_app_id: &str,
    app_name: &str,
    title: &str,
    artist: &str,
    album: &str,
    is_playing: bool,
) -> (bool, Option<BrowserTabHint>) {
    let browser_exes = expected_browser_exes(raw_app_id, app_name);
    if browser_exes.is_empty() {
        return (false, None);
    }

    let full_title = title.trim();
    let title_lower = full_title.to_lowercase();
    let clean_title_lower = full_title
        .split(" (")
        .next()
        .unwrap_or(full_title)
        .split(" | ")
        .next()
        .unwrap_or(full_title)
        .split(" - ")
        .next()
        .unwrap_or(full_title)
        .trim()
        .to_lowercase();
    let full_artist_lower = artist.trim().to_lowercase();
    let artist_lower = artist
        .trim()
        .split(',')
        .next()
        .unwrap_or(artist)
        .trim()
        .to_lowercase();
    let album_lower = album.trim().to_lowercase();

    let mut wins = Vec::with_capacity(6);
    let mut tmp_cache = HashMap::new();
    collect_browser_windows(&mut wins, &mut tmp_cache);
    if wins.is_empty() {
        return (false, None);
    }

    let matching_wins: Vec<HWND> = wins
        .iter()
        .copied()
        .filter(|&h| {
            window_exe_name(h)
                .map(|e| browser_exes.contains(&e.as_str()))
                .unwrap_or(false)
        })
        .collect();
    let target_wins = if matching_wins.is_empty() {
        &wins
    } else {
        &matching_wins
    };

    let mut best_tab: Option<(bool, i32, BrowserTabHint)> = None;
    let mut active_am_hint: Option<BrowserTabHint> = None;
    if let Some(scanner) = UiaTabScanner::new() {
        unsafe {
            for &hwnd in target_wins {
                let Ok(root_el) = scanner.uia.ElementFromHandle(hwnd) else {
                    continue;
                };
                let Some((tabs, use_cached)) = find_browser_tab_items(&scanner, &root_el) else {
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
                    let tab_lower = name_str.to_lowercase();
                    let is_am = tab_lower.contains("apple music")
                        || tab_lower.contains("music.apple.com");
                    let is_audio_playing = tab_lower.contains("audio playing")
                        || tab_lower.contains("đang phát âm thanh")
                        || tab_lower.contains("playing audio")
                        || tab_lower.contains("正在播放");
                    let sc = score_media_tab_name(
                        &tab_lower,
                        &title_lower,
                        &clean_title_lower,
                        &artist_lower,
                        &full_artist_lower,
                        &album_lower,
                        is_playing,
                        "",
                        false,
                    );
                    let tab_title_clean = strip_browser_suffix(&name_str);
                    let is_spotify_web = !is_am
                        && (tab_lower.contains("spotify")
                            || tab_title_clean.contains(" \u{2022} ")
                            || tab_title_clean.contains(" \u{00B7} "));
                    let hint = BrowserTabHint {
                        hwnd: hwnd.0 as isize,
                        tab_index: Some(i as usize),
                        tab_title: tab_title_clean,
                        video_id: None,
                        is_spotify_web,
                    };
                    if is_am && is_audio_playing && is_playing {
                        active_am_hint = Some(hint.clone());
                    }
                    if sc >= 20 && best_tab.as_ref().map(|b| sc > b.1).unwrap_or(true) {
                        best_tab = Some((is_am, sc, hint));
                    }
                }
            }

            // If our winning tab is YouTube / YouTube Music and currently visible in its window,
            // grab the exact 11-char video ID from the browser address bar (<1ms, 0 DOM walk!).
            if let Some((tab_is_am, tab_sc, ref mut hint)) = best_tab {
                if !tab_is_am
                    && tab_sc >= 45
                    && hint.tab_title.to_lowercase().contains("youtube")
                {
                    let target_hwnd = HWND(hint.hwnd as *mut _);
                    if let Ok(root_el) = scanner.uia.ElementFromHandle(target_hwnd) {
                        hint.video_id = read_active_browser_youtube_video_id(
                            &scanner,
                            &root_el,
                            target_hwnd,
                            &title_lower,
                            &clean_title_lower,
                        );
                    }
                }
            }
        }
    }

    if let Some(am_hint) = active_am_hint {
        return (true, Some(am_hint));
    }

    if let Some((tab_is_am, tab_sc, hint)) = best_tab {
        let matched_hint = if tab_sc >= 45 { Some(hint) } else { None };
        if tab_sc >= 45 {
            return (tab_is_am, matched_hint);
        }
        if tab_is_am {
            return (true, matched_hint);
        }
    }

    // Fallback for minimized browsers or Apple Music installed as a Chrome/Edge PWA window
    let mut best_win: Option<(bool, i32)> = None;
    let mut buf = [0u16; 256];
    for &hwnd in target_wins {
        let n = unsafe { GetWindowTextW(hwnd, &mut buf) };
        if n <= 0 {
            continue;
        }
        let wtitle = String::from_utf16_lossy(&buf[..n as usize]).to_lowercase();
        let is_am = wtitle.contains("apple music") || wtitle.contains("music.apple.com");
        let sc = score_media_tab_name(
            &wtitle,
            &title_lower,
            &clean_title_lower,
            &artist_lower,
            &full_artist_lower,
            &album_lower,
            is_playing,
            "",
            false,
        );
        if sc >= 20 && best_win.map(|b| sc > b.1).unwrap_or(true) {
            best_win = Some((is_am, sc));
        }
    }
    (best_win.map(|(is_am, _)| is_am).unwrap_or(false), None)
}

/// Double-click / tab-switch helper: focuses the desktop/UWP music app OR switches a browser
/// directly to the exact tab owning the target track (supports both horizontal & vertical tabs!).
#[allow(clippy::too_many_arguments)]
pub fn activate_media_target(
    raw_app_id: &str,
    app_name: &str,
    title: &str,
    artist: &str,
    album: &str,
    is_playing: bool,
    tab_hint: Option<BrowserTabHint>,
) {
    let raw_id = raw_app_id.to_string();
    let app = app_name.to_string();
    let full_title = title.trim().to_string();
    let raw_artist = artist.trim().to_string();
    let raw_album = album.trim().to_string();

    let _ = std::thread::Builder::new()
        .name("media-activate".to_string())
        .stack_size(256 * 1024)
        .spawn(move || unsafe {
            let com_ok = CoInitializeEx(None, COINIT_MULTITHREADED).is_ok();
            let title_lower = full_title.to_lowercase();
            let clean_title_lower = full_title
                .split(" (")
                .next()
                .unwrap_or(&full_title)
                .split(" | ")
                .next()
                .unwrap_or(&full_title)
                .split(" - ")
                .next()
                .unwrap_or(&full_title)
                .trim()
                .to_lowercase();
            let full_artist_lower = raw_artist.to_lowercase();
            let artist_lower = raw_artist
                .split(',')
                .next()
                .unwrap_or(&raw_artist)
                .trim()
                .to_lowercase();
            let album_lower = raw_album.to_lowercase();
            let hint_title_lower = tab_hint
                .as_ref()
                .map(|h| h.tab_title.trim().to_lowercase())
                .unwrap_or_default();
            let hint_hwnd = tab_hint.as_ref().map(|h| h.hwnd).unwrap_or(0);
            let hint_index = tab_hint.as_ref().and_then(|h| h.tab_index);
            let app_lower = app.to_lowercase();
            let raw_id_lower = raw_id.to_ascii_lowercase();
            let browser_exes = expected_browser_exes(&raw_id, &app);

            // 1. Browser source: switch straight to the exact tab via UIA (horizontal OR vertical tabs!)
            if !browser_exes.is_empty() {
                let mut wins = Vec::with_capacity(6);
                let mut tmp_cache = HashMap::new();
                collect_browser_windows(&mut wins, &mut tmp_cache);

                // Prioritize exact hinted window first, then matching browser exe
                wins.sort_by_key(|&h| {
                    if hint_hwnd != 0 && h.0 as isize == hint_hwnd {
                        0u8
                    } else if window_exe_name(h)
                        .map(|e| browser_exes.contains(&e.as_str()))
                        .unwrap_or(false)
                    {
                        1u8
                    } else {
                        2u8
                    }
                });

                if let Some(scanner) = UiaTabScanner::new() {
                    let mut best: Option<(HWND, IUIAutomationElement, i32)> = None;
                    for &hwnd in &wins {
                        let exe_bonus = if window_exe_name(hwnd)
                            .map(|e| browser_exes.contains(&e.as_str()))
                            .unwrap_or(false)
                        {
                            25
                        } else {
                            0
                        };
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
                            let tab_lower = name_str.to_lowercase();
                            let same_win_idx = hint_hwnd != 0
                                && hwnd.0 as isize == hint_hwnd
                                && hint_index == Some(i as usize);
                            let score = score_media_tab_name(
                                &tab_lower,
                                &title_lower,
                                &clean_title_lower,
                                &artist_lower,
                                &full_artist_lower,
                                &album_lower,
                                is_playing,
                                &hint_title_lower,
                                same_win_idx,
                            ) + exe_bonus;
                            if score >= 45
                                && best.as_ref().map(|b| score > b.2).unwrap_or(true)
                            {
                                best = Some((hwnd, tab_el, score));
                            }
                        }
                    }

                    if let Some((hwnd, tab_el, _)) = best {
                        let was_minimized = IsIconic(hwnd).as_bool();
                        bring_window_to_front(hwnd);
                        if was_minimized {
                            std::thread::sleep(Duration::from_millis(60));
                        }
                        let _ = activate_uia_tab(&tab_el);
                        if com_ok {
                            CoUninitialize();
                        }
                        return;
                    }
                }

                // Fallback for browser PWA windows (e.g. Spotify/YouTube Music installed as Chrome App)
                // or minimized browser whose tab strip populates after restore
                let mut best_win: Option<(HWND, i32)> = None;
                for &hwnd in &wins {
                    let mut buf = [0u16; 256];
                    let n = GetWindowTextW(hwnd, &mut buf);
                    let wtitle = if n > 0 {
                        String::from_utf16_lossy(&buf[..n as usize]).to_lowercase()
                    } else {
                        String::new()
                    };
                    let mut sc = if hint_hwnd != 0 && hwnd.0 as isize == hint_hwnd {
                        80
                    } else if window_exe_name(hwnd)
                        .map(|e| browser_exes.contains(&e.as_str()))
                        .unwrap_or(false)
                    {
                        40
                    } else {
                        0
                    };
                    sc += score_media_tab_name(
                        &wtitle,
                        &title_lower,
                        &clean_title_lower,
                        &artist_lower,
                        &full_artist_lower,
                        &album_lower,
                        is_playing,
                        &hint_title_lower,
                        false,
                    );
                    if sc > 0 && best_win.as_ref().map(|b| sc > b.1).unwrap_or(true) {
                        best_win = Some((hwnd, sc));
                    }
                }
                if let Some((hwnd, _)) = best_win {
                    let was_minimized = IsIconic(hwnd).as_bool();
                    bring_window_to_front(hwnd);
                    if was_minimized {
                        std::thread::sleep(Duration::from_millis(90));
                        if let Some(scanner) = UiaTabScanner::new() {
                            if let Ok(root_el) = scanner.uia.ElementFromHandle(hwnd) {
                                if let Some((tabs, use_cached)) =
                                    find_browser_tab_items(&scanner, &root_el)
                                {
                                    let len = tabs.Length().unwrap_or(0);
                                    let mut best_tab: Option<(IUIAutomationElement, i32)> = None;
                                    for i in 0..len {
                                        let Ok(tab_el) = tabs.GetElement(i) else {
                                            continue;
                                        };
                                        let Some(name_str) = tab_item_name(&tab_el, use_cached)
                                        else {
                                            continue;
                                        };
                                        let same_win_idx = hint_hwnd != 0
                                            && hwnd.0 as isize == hint_hwnd
                                            && hint_index == Some(i as usize);
                                        let sc = score_media_tab_name(
                                            &name_str.to_lowercase(),
                                            &title_lower,
                                            &clean_title_lower,
                                            &artist_lower,
                                            &full_artist_lower,
                                            &album_lower,
                                            is_playing,
                                            &hint_title_lower,
                                            same_win_idx,
                                        );
                                        if sc >= 20
                                            && best_tab.as_ref().map(|b| sc > b.1).unwrap_or(true)
                                        {
                                            best_tab = Some((tab_el, sc));
                                        }
                                    }
                                    if let Some((tab_el, _)) = best_tab {
                                        let _ = activate_uia_tab(&tab_el);
                                    }
                                }
                            }
                        }
                    }
                    if com_ok {
                        CoUninitialize();
                    }
                    return;
                }
            }

            // 2. Desktop / UWP / Microsoft Store app (Spotify, Apple Music, iTunes, VLC, foobar2000, Tidal, etc.)
            struct DesktopFind {
                own_pid: u32,
                raw_id_lower: String,
                app_lower: String,
                title_lower: String,
                clean_title_lower: String,
                best: Option<(HWND, i32)>,
            }
            unsafe extern "system" fn desktop_cb(hwnd: HWND, lparam: LPARAM) -> BOOL {
                let ctx = &mut *(lparam.0 as *mut DesktopFind);
                if !IsWindowVisible(hwnd).as_bool() {
                    return BOOL(1);
                }
                let mut pid = 0u32;
                GetWindowThreadProcessId(hwnd, Some(&mut pid));
                if pid == 0 || pid == ctx.own_pid {
                    return BOOL(1);
                }
                let tlen = GetWindowTextLengthW(hwnd);
                if tlen <= 0 || tlen > 300 {
                    return BOOL(1);
                }
                let mut buf = [0u16; 304];
                let copied = GetWindowTextW(hwnd, &mut buf);
                if copied <= 0 {
                    return BOOL(1);
                }
                let wtitle = String::from_utf16_lossy(&buf[..copied as usize]).to_lowercase();
                let exe = window_exe_name(hwnd).unwrap_or_default();
                let exe_stem = exe.trim_end_matches(".exe");

                let mut score = 0i32;
                if !exe_stem.is_empty()
                    && exe != "applicationframehost.exe"
                    && (ctx.raw_id_lower.contains(exe_stem)
                        || (ctx.app_lower == "apple music" && exe_stem.contains("applemusic"))
                        || (ctx.app_lower == "spotify" && exe_stem == "spotify"))
                {
                    score += 150;
                }
                if exe == "applicationframehost.exe"
                    && !ctx.app_lower.is_empty()
                    && wtitle.contains(&ctx.app_lower)
                {
                    score += 140;
                }
                if ctx.title_lower.chars().count() >= 3 && wtitle.contains(&ctx.title_lower) {
                    score += 100;
                } else if ctx.clean_title_lower.chars().count() >= 3
                    && wtitle.contains(&ctx.clean_title_lower)
                {
                    score += 80;
                }
                if ctx.app_lower.chars().count() >= 3 && wtitle.contains(&ctx.app_lower) {
                    score += 65;
                }
                if score >= 65 && ctx.best.as_ref().map(|b| score > b.1).unwrap_or(true) {
                    ctx.best = Some((hwnd, score));
                }
                BOOL(1)
            }

            let mut dctx = DesktopFind {
                own_pid: GetCurrentProcessId(),
                raw_id_lower,
                app_lower,
                title_lower,
                clean_title_lower,
                best: None,
            };
            let _ = EnumWindows(Some(desktop_cb), LPARAM(&mut dctx as *mut _ as isize));
            if let Some((hwnd, _)) = dctx.best {
                bring_window_to_front(hwnd);
            }
            if com_ok {
                CoUninitialize();
            }
        });
}

/// Snapshot fingerprint of a WinRT toast so in-place replaced/spammed toasts
/// with the SAME `Id` still trigger whenever their CreationTime or text changes!
#[derive(Clone, Copy, PartialEq, Eq)]
struct ToastSig {
    creation_ticks: i64,
    content_hash: u64,
}

#[allow(clippy::too_many_arguments)]
fn poll_winrt_toasts(
    listener: &UserNotificationListener,
    seen_toasts: &mut HashMap<u32, ToastSig>,
    winrt_seeded: &mut bool,
    next_banner_id: &mut u64,
) -> Option<NotifBanner> {
    let mut fresh_banner: Option<NotifBanner> = None;
    let mut newest_creation_ticks: i64 = i64::MIN;

    let Ok(op) = listener.GetNotificationsAsync(NotificationKinds::Toast) else {
        return None;
    };
    let Ok(list) = op.get() else {
        return None;
    };
    let count = list.Size().unwrap_or(0);
    let mut live_ids = HashSet::with_capacity(count as usize);
    let toast_binding = KnownNotificationBindings::ToastGeneric().ok();

    for i in 0..count {
        let Ok(n) = list.GetAt(i) else { continue };
        let Ok(id) = n.Id() else { continue };
        live_ids.insert(id);

        let creation_ticks = n.CreationTime().map(|t| t.UniversalTime).unwrap_or(0);
        if *winrt_seeded
            && seen_toasts
                .get(&id)
                .is_some_and(|prev| prev.creation_ticks == creation_ticks)
        {
            continue;
        }

        let raw_app = n
            .AppInfo()
            .ok()
            .and_then(|a| a.DisplayInfo().ok())
            .and_then(|d| d.DisplayName().ok())
            .map(|s| s.to_string())
            .unwrap_or_else(|| "Notification".to_string());

        let mut lines: Vec<String> = Vec::new();
        if let Ok(notif) = n.Notification() {
            if let Ok(vis) = notif.Visual() {
                if let Some(ref binding_name) = toast_binding {
                    if let Ok(binding) = vis.GetBinding(binding_name) {
                        if let Ok(texts) = binding.GetTextElements() {
                            let tcount = texts.Size().unwrap_or(0);
                            for j in 0..tcount {
                                if let Ok(el) = texts.GetAt(j) {
                                    if let Ok(t) = el.Text() {
                                        let s = t.to_string();
                                        let tr = s.trim();
                                        if !tr.is_empty() {
                                            lines.push(tr.to_string());
                                        }
                                    }
                                }
                            }
                        }
                    }
                }
            }
        }

        let title = sanitize_notif_text(lines.first().map(|s| s.as_str()).unwrap_or(&raw_app), 160);
        let body = if lines.len() > 1 {
            sanitize_notif_text(&lines[1..].join(" · "), 240)
        } else {
            String::new()
        };

        let sig = ToastSig {
            creation_ticks,
            content_hash: hash_text(&raw_app, &title, &body),
        };

        if !*winrt_seeded {
            seen_toasts.insert(id, sig);
            continue;
        }

        let is_new_or_updated = seen_toasts
            .get(&id)
            .map(|prev| *prev != sig)
            .unwrap_or(true);
        seen_toasts.insert(id, sig);

        if is_new_or_updated && creation_ticks >= newest_creation_ticks {
            newest_creation_ticks = creation_ticks;
            let (accent_hex, badge_text, brand_override) = classify_brand(&raw_app, &title, &body);
            let display_app = brand_override
                .map(|s| s.to_string())
                .unwrap_or_else(|| raw_app.clone());
            let hint = brand_override.unwrap_or(raw_app.as_str()).to_string();

            *next_banner_id = next_banner_id.wrapping_add(1).max(1);
            fresh_banner = Some(NotifBanner {
                id: *next_banner_id,
                app_name: display_app,
                title,
                body,
                accent_hex,
                badge_text,
                target_hwnd: 0,
                app_match_hint: hint,
                unread_count: 0,
            });
        }
    }

    seen_toasts.retain(|id, _| live_ids.contains(id));
    *winrt_seeded = true;
    fresh_banner
}

pub fn start_notification_service(
    hwnd_raw: isize,
    msg_id: u32,
    initially_enabled: bool,
) -> NotificationController {
    let latest: Arc<Mutex<Option<NotifBanner>>> = Arc::new(Mutex::new(None));
    let enabled_flag = Arc::new(AtomicBool::new(initially_enabled));
    let (wake_tx, wake_rx) = mpsc::channel::<NotifWake>();

    let latest_ref = latest.clone();
    let enabled_ref = enabled_flag.clone();
    let event_tx = wake_tx.clone();

    let _ = std::thread::Builder::new()
        .name("notif-svc".to_string())
        .stack_size(256 * 1024)
        .spawn(move || {
            unsafe {
                let _ = CoInitializeEx(None, COINIT_MULTITHREADED);
            }

            let mut uia_scanner: Option<UiaTabScanner> = None;
            let mut uia_attempted = false;
            let mut browser_wins: Vec<HWND> = Vec::with_capacity(4);
            let mut browser_hwnd_cache: HashMap<isize, bool> = HashMap::with_capacity(16);

            let mut winrt_listener: Option<UserNotificationListener> = None;
            let mut winrt_allowed = false;
            let mut winrt_event_attached = false;
            let mut winrt_seeded = false;
            let mut toast_dirty = true;
            let mut seen_toasts: HashMap<u32, ToastSig> = HashMap::new();
            let mut last_access_check = Instant::now() - Duration::from_secs(30);

            // Browser tab unread state: (hwnd, brand) -> (last_count, last_clean_title)
            let mut tab_states: HashMap<(isize, &'static str), (u32, String)> = HashMap::new();
            let mut tabs_seeded = false;
            let mut last_uia_scan = Instant::now() - Duration::from_secs(10);
            let mut next_banner_id: u64 = 1;

            if let Ok(listener) = UserNotificationListener::Current() {
                if let Ok(op) = listener.RequestAccessAsync() {
                    if let Ok(status) = op.get() {
                        if status == UserNotificationListenerAccessStatus::Allowed {
                            winrt_allowed = true;
                        }
                    }
                }
                let tx_cb = event_tx.clone();
                let handler = TypedEventHandler::<
                    UserNotificationListener,
                    UserNotificationChangedEventArgs,
                >::new(move |_, _| {
                    let _ = tx_cb.send(NotifWake::ToastChanged);
                    Ok(())
                });
                if listener.NotificationChanged(&handler).is_ok() {
                    winrt_event_attached = true;
                }
                winrt_listener = Some(listener);
            }

            loop {
                if !enabled_ref.load(Ordering::Relaxed) {
                    // Scrub any cached notification metadata & UIA handles from RAM immediately when disabled
                    if !seen_toasts.is_empty() || !tab_states.is_empty() || uia_scanner.is_some() {
                        seen_toasts.clear();
                        tab_states.clear();
                        uia_scanner = None;
                        uia_attempted = false;
                        winrt_seeded = false;
                        tabs_seeded = false;
                        if let Ok(mut g) = latest_ref.lock() {
                            *g = None;
                        }
                    }
                    // Block completely in kernel (0.00% CPU, 0 wakeups!) until re-enabled
                    if wake_rx.recv().is_err() {
                        break;
                    }
                    while wake_rx.try_recv().is_ok() {}
                    toast_dirty = true;
                    continue;
                }

                if !winrt_allowed && last_access_check.elapsed() >= Duration::from_secs(15) {
                    last_access_check = Instant::now();
                    if let Some(ref listener) = winrt_listener {
                        if listener.GetAccessStatus().ok()
                            == Some(UserNotificationListenerAccessStatus::Allowed)
                        {
                            winrt_allowed = true;
                            winrt_seeded = false;
                            toast_dirty = true;
                            seen_toasts.clear();
                        }
                    }
                }

                let mut fresh_banner: Option<NotifBanner> = None;

                // 1. Event-driven WinRT Windows Action Center Toasts (0 polling when NotificationChanged is attached!)
                if winrt_allowed && (toast_dirty || !winrt_event_attached) {
                    toast_dirty = false;
                    if let Some(ref listener) = winrt_listener {
                        fresh_banner = poll_winrt_toasts(
                            listener,
                            &mut seen_toasts,
                            &mut winrt_seeded,
                            &mut next_banner_id,
                        );
                    }
                }

                // 2. Background & Active Browser Tab Watcher using cached TabStrip + FindAllBuildCache
                // (ZERO web DOM traversal, ZERO Electron UIA traffic, adaptive backoff when idle!)
                collect_browser_windows(&mut browser_wins, &mut browser_hwnd_cache);
                let uia_interval = Duration::from_secs(8);

                if !tabs_seeded || last_uia_scan.elapsed() >= uia_interval {
                    last_uia_scan = Instant::now();
                    if !browser_wins.is_empty() && !uia_attempted {
                        uia_attempted = true;
                        uia_scanner = UiaTabScanner::new();
                    }
                    let active_tabs =
                        scan_all_social_tabs(&browser_wins, &mut uia_scanner, !browser_wins.is_empty());
                    let mut live_keys = HashSet::with_capacity(active_tabs.len());
                    for (tab_hwnd, brand, count, clean_tab) in active_tabs {
                        let key = (tab_hwnd, brand);
                        live_keys.insert(key);
                        let prev = tab_states.get(&key).cloned();
                        tab_states.insert(key, (count, clean_tab.clone()));

                        if tabs_seeded && fresh_banner.is_none() {
                            let triggered = match prev {
                                None => true,
                                Some((prev_count, prev_title)) => {
                                    count > prev_count
                                        || (clean_tab != prev_title
                                            && !is_generic_brand_title(brand, &clean_tab))
                                }
                            };
                            if triggered {
                                let (accent_hex, badge_text, _) =
                                    classify_brand(brand, &clean_tab, "");
                                next_banner_id = next_banner_id.wrapping_add(1).max(1);
                                fresh_banner = Some(NotifBanner {
                                    id: next_banner_id,
                                    app_name: brand.to_string(),
                                    title: clean_tab,
                                    body: String::new(),
                                    accent_hex,
                                    badge_text,
                                    target_hwnd: tab_hwnd,
                                    app_match_hint: brand.to_string(),
                                    unread_count: count,
                                });
                            }
                        }
                    }
                    tab_states.retain(|k, _| live_keys.contains(k));
                    tabs_seeded = true;
                }

                if let Some(banner) = fresh_banner {
                    if let Ok(mut g) = latest_ref.lock() {
                        *g = Some(banner);
                    }
                    unsafe {
                        let _ = PostMessageW(
                            HWND(hwnd_raw as *mut _),
                            msg_id,
                            WPARAM(0),
                            LPARAM(0),
                        );
                    }
                }

                // Sleep cleanly until either a WinRT Toast event arrives instantly OR the next UIA tab tick
                let next_wait = if !winrt_event_attached && winrt_allowed {
                    Duration::from_millis(800)
                } else {
                    uia_interval.saturating_sub(last_uia_scan.elapsed()).max(Duration::from_millis(200))
                };

                match wake_rx.recv_timeout(next_wait) {
                    Ok(ev) => {
                        if matches!(ev, NotifWake::ToastChanged) {
                            toast_dirty = true;
                        }
                        while let Ok(more) = wake_rx.try_recv() {
                            if matches!(more, NotifWake::ToastChanged) {
                                toast_dirty = true;
                            }
                        }
                    }
                    Err(RecvTimeoutError::Timeout) => {}
                    Err(RecvTimeoutError::Disconnected) => break,
                }
            }
        });

    NotificationController {
        latest,
        enabled_flag,
        wake_tx,
    }
}

/// Timeline snapshot read from the Windows Apple Music app (`AppleMusic.exe` WinUI 3) via
/// native Win32 UI Automation (`CurrentTime`, `Duration`, and `LCDScrubber` / `Scrubber`).
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct AppleMusicTimeline {
    pub position_secs: f64,
    pub duration_secs: f64,
    pub progress_ratio: Option<f64>,
}

fn parse_clock_secs(raw: &str) -> Option<f64> {
    let trimmed = raw
        .trim()
        .trim_start_matches(['-', '\u{2212}', '+'])
        .trim();
    if trimmed.is_empty() {
        return None;
    }
    let parts: Vec<&str> = trimmed.split(':').collect();
    match parts.as_slice() {
        [m, s] => {
            let mins: u64 = m.trim().parse().ok()?;
            let secs: u64 = s.trim().parse().ok()?;
            if secs >= 60 {
                return None;
            }
            Some((mins * 60 + secs) as f64)
        }
        [h, m, s] => {
            let hrs: u64 = h.trim().parse().ok()?;
            let mins: u64 = m.trim().parse().ok()?;
            let secs: u64 = s.trim().parse().ok()?;
            if mins >= 60 || secs >= 60 {
                return None;
            }
            Some((hrs * 3600 + mins * 60 + secs) as f64)
        }
        _ => None,
    }
}

fn combine_current_and_duration(
    current_raw: Option<&str>,
    dur_raw: Option<&str>,
) -> Option<(f64, f64)> {
    let cur = parse_clock_secs(current_raw?)?;
    let total = if let Some(raw_d) = dur_raw {
        let t = raw_d.trim();
        if let Some(d_val) = parse_clock_secs(t) {
            if t.starts_with('-') || t.starts_with('\u{2212}') {
                // Apple Music's `Duration` label displays remaining time with a leading minus sign.
                cur + d_val
            } else if d_val >= cur {
                d_val
            } else {
                cur + d_val
            }
        } else {
            0.0
        }
    } else {
        0.0
    };
    Some((cur, total))
}

#[derive(Debug, Clone, Copy, Default)]
pub struct AppleMusicControlsState {
    pub shuffle: Option<bool>,
    pub repeat_mode: Option<u8>,
}

#[derive(Default)]
struct AppleMusicUiaReader {
    uia: Option<IUIAutomation>,
    cached_hwnd: isize,
    current_time_el: Option<IUIAutomationElement>,
    duration_el: Option<IUIAutomationElement>,
    scrubber_el: Option<IUIAutomationElement>,
    shuffle_el: Option<IUIAutomationElement>,
    repeat_el: Option<IUIAutomationElement>,
    last_discover_at: Option<Instant>,
}

impl AppleMusicUiaReader {
    fn clear_elements(&mut self) {
        self.cached_hwnd = 0;
        self.current_time_el = None;
        self.duration_el = None;
        self.scrubber_el = None;
        self.shuffle_el = None;
        self.repeat_el = None;
    }

    fn ensure_uia(&mut self) -> Option<&IUIAutomation> {
        if self.uia.is_none() {
            let uia: Option<IUIAutomation> = unsafe {
                CoCreateInstance(&CUIAutomation8, None, CLSCTX_INPROC_SERVER)
                    .or_else(|_| CoCreateInstance(&CUIAutomation, None, CLSCTX_INPROC_SERVER))
                    .ok()
            };
            if let Some(ref u) = uia {
                if let Ok(u2) = u.cast::<IUIAutomation2>() {
                    unsafe {
                        let _ = u2.SetConnectionTimeout(250);
                        let _ = u2.SetTransactionTimeout(400);
                    }
                }
            }
            self.uia = uia;
        }
        self.uia.as_ref()
    }

    fn find_apple_music_window() -> Option<(HWND, bool)> {
        struct SearchCtx {
            best: Option<(HWND, bool)>,
        }
        unsafe extern "system" fn enum_cb(hwnd: HWND, lparam: LPARAM) -> BOOL {
            let ctx = &mut *(lparam.0 as *mut SearchCtx);
            if !IsWindowVisible(hwnd).as_bool() || IsIconic(hwnd).as_bool() {
                return BOOL(1);
            }
            let Some(stem) = window_exe_name(hwnd) else {
                return BOOL(1);
            };
            if stem.trim_end_matches(".exe") != "applemusic" {
                return BOOL(1);
            }
            let len = GetWindowTextLengthW(hwnd);
            let title = if len > 0 && len < 256 {
                let mut buf = vec![0u16; (len + 1) as usize];
                let n = GetWindowTextW(hwnd, &mut buf) as usize;
                String::from_utf16_lossy(&buf[..n])
            } else {
                String::new()
            };
            let is_mini = title.replace(' ', "").eq_ignore_ascii_case("miniplayer");
            if is_mini {
                ctx.best = Some((hwnd, true));
                return BOOL(0);
            }
            if ctx.best.is_none() {
                ctx.best = Some((hwnd, false));
            }
            BOOL(1)
        }

        let mut ctx = SearchCtx { best: None };
        unsafe {
            let _ = EnumWindows(Some(enum_cb), LPARAM(&mut ctx as *mut SearchCtx as isize));
        }
        ctx.best
    }

    unsafe fn find_by_automation_id(
        uia: &IUIAutomation,
        scope_el: &IUIAutomationElement,
        id: &str,
    ) -> Option<IUIAutomationElement> {
        let cond = uia
            .CreatePropertyCondition(UIA_AutomationIdPropertyId, &VARIANT::from(id))
            .ok()?;
        scope_el.FindFirst(TreeScope_Descendants, &cond).ok()
    }

    fn ensure_elements(&mut self) -> bool {
        let Some((hwnd, is_mini)) = Self::find_apple_music_window() else {
            self.clear_elements();
            return false;
        };
        let raw_hwnd = hwnd.0 as isize;
        let has_any = self.current_time_el.is_some() || self.scrubber_el.is_some();
        if self.cached_hwnd == raw_hwnd && has_any {
            return true;
        }
        if self.cached_hwnd == raw_hwnd
            && self
                .last_discover_at
                .is_some_and(|t| t.elapsed() < Duration::from_millis(2500))
        {
            return false;
        }
        self.clear_elements();
        self.cached_hwnd = raw_hwnd;
        self.last_discover_at = Some(Instant::now());

        let Some(uia) = self.ensure_uia().cloned() else {
            return false;
        };
        unsafe {
            let Ok(root) = uia.ElementFromHandle(hwnd) else {
                return false;
            };
            // Narrow main-window searches to TransportBar -> LCD so we only scan ~15 nodes.
            let transport_root = if is_mini {
                root.clone()
            } else {
                Self::find_by_automation_id(&uia, &root, "TransportBar").unwrap_or(root)
            };
            let lcd_container = if is_mini {
                transport_root.clone()
            } else {
                Self::find_by_automation_id(&uia, &transport_root, "LCD")
                    .unwrap_or_else(|| transport_root.clone())
            };

            self.current_time_el =
                Self::find_by_automation_id(&uia, &lcd_container, "CurrentTime");
            self.duration_el = Self::find_by_automation_id(&uia, &lcd_container, "Duration");
            self.scrubber_el = if is_mini {
                Self::find_by_automation_id(&uia, &lcd_container, "Scrubber")
                    .or_else(|| Self::find_by_automation_id(&uia, &lcd_container, "LCDScrubber"))
            } else {
                Self::find_by_automation_id(&uia, &lcd_container, "LCDScrubber")
                    .or_else(|| Self::find_by_automation_id(&uia, &lcd_container, "Scrubber"))
            };
            self.shuffle_el =
                Self::find_by_automation_id(&uia, &transport_root, "ShuffleButton");
            self.repeat_el = Self::find_by_automation_id(&uia, &transport_root, "RepeatButton");
        }
        self.current_time_el.is_some()
            || self.scrubber_el.is_some()
            || self.shuffle_el.is_some()
            || self.repeat_el.is_some()
    }

    fn read_timeline(&mut self) -> Option<AppleMusicTimeline> {
        if !self.ensure_elements() {
            return None;
        }
        let mut stale = false;
        let cur_text = self.current_time_el.as_ref().and_then(|el| unsafe {
            match el.CurrentName() {
                Ok(b) => Some(b.to_string()),
                Err(_) => {
                    stale = true;
                    None
                }
            }
        });
        let dur_text = self.duration_el.as_ref().and_then(|el| unsafe {
            match el.CurrentName() {
                Ok(b) => Some(b.to_string()),
                Err(_) => {
                    stale = true;
                    None
                }
            }
        });

        let mut sc_pos: Option<f64> = None;
        let mut sc_dur: Option<f64> = None;
        let mut sc_ratio: Option<f64> = None;
        if let Some(ref sc_el) = self.scrubber_el {
            unsafe {
                match sc_el
                    .GetCurrentPatternAs::<IUIAutomationRangeValuePattern>(UIA_RangeValuePatternId)
                {
                    Ok(pat) => {
                        if let (Ok(val), Ok(max)) = (pat.CurrentValue(), pat.CurrentMaximum()) {
                            if val.is_finite() && max.is_finite() && max > 0.0 {
                                if max >= 10.0 {
                                    sc_pos = Some(val.clamp(0.0, max));
                                    sc_dur = Some(max);
                                } else {
                                    sc_ratio = Some((val / max).clamp(0.0, 1.0));
                                }
                            }
                        }
                    }
                    Err(_) => stale = true,
                }
            }
        }

        if stale {
            self.clear_elements();
        }

        if let Some((cur, total)) =
            combine_current_and_duration(cur_text.as_deref(), dur_text.as_deref())
        {
            let duration_secs = if total > 0.0 {
                total
            } else {
                sc_dur.unwrap_or(0.0)
            };
            return Some(AppleMusicTimeline {
                position_secs: cur,
                duration_secs,
                progress_ratio: sc_ratio,
            });
        }

        if let Some(pos) = sc_pos {
            return Some(AppleMusicTimeline {
                position_secs: pos,
                duration_secs: sc_dur.unwrap_or(0.0),
                progress_ratio: sc_ratio,
            });
        }

        sc_ratio.map(|ratio| AppleMusicTimeline {
            position_secs: 0.0,
            duration_secs: 0.0,
            progress_ratio: Some(ratio),
        })
    }

    fn seek(&mut self, secs: f64, duration_hint: f64) -> bool {
        if !self.ensure_elements() {
            return false;
        }
        let Some(ref sc_el) = self.scrubber_el else {
            return false;
        };
        unsafe {
            let Ok(pat) = sc_el
                .GetCurrentPatternAs::<IUIAutomationRangeValuePattern>(UIA_RangeValuePatternId)
            else {
                self.clear_elements();
                return false;
            };
            let Ok(max) = pat.CurrentMaximum() else {
                return false;
            };
            if !max.is_finite() || max <= 0.0 {
                return false;
            }
            let target = if max >= 10.0 {
                secs.clamp(0.0, max)
            } else if duration_hint > 0.0 {
                (secs / duration_hint).clamp(0.0, 1.0) * max
            } else {
                return false;
            };
            pat.SetValue(target).is_ok()
        }
    }

    fn read_controls(&mut self) -> Option<AppleMusicControlsState> {
        if !self.ensure_elements() {
            return None;
        }
        let shuffle = self.shuffle_el.as_ref().and_then(|el| unsafe {
            el.GetCurrentPatternAs::<IUIAutomationTogglePattern>(UIA_TogglePatternId)
                .ok()
                .and_then(|p| p.CurrentToggleState().ok())
                .map(|st| st == ToggleState_On)
        });
        let repeat_mode = self.repeat_el.as_ref().and_then(|el| unsafe {
            let name = el
                .CurrentName()
                .ok()
                .map(|b| b.to_string().to_lowercase())
                .unwrap_or_default();
            if name.contains("one") || name.contains("một") || name.contains('1') {
                Some(2)
            } else if name.contains("all")
                || name.contains("tất cả")
                || name.contains("on")
                || name.contains("bật")
            {
                Some(1)
            } else if name.contains("off") || name.contains("tắt") || name.contains("none") {
                Some(0)
            } else {
                el.GetCurrentPatternAs::<IUIAutomationTogglePattern>(UIA_TogglePatternId)
                    .ok()
                    .and_then(|p| p.CurrentToggleState().ok())
                    .map(|st| if st == ToggleState_On { 1 } else { 0 })
            }
        });
        if shuffle.is_none() && repeat_mode.is_none() {
            None
        } else {
            Some(AppleMusicControlsState {
                shuffle,
                repeat_mode,
            })
        }
    }

    fn toggle_shuffle(&mut self) -> bool {
        if !self.ensure_elements() {
            return false;
        }
        let Some(ref el) = self.shuffle_el else {
            return false;
        };
        unsafe {
            if let Ok(pat) =
                el.GetCurrentPatternAs::<IUIAutomationTogglePattern>(UIA_TogglePatternId)
            {
                if pat.Toggle().is_ok() {
                    return true;
                }
            }
            if let Ok(pat) =
                el.GetCurrentPatternAs::<IUIAutomationInvokePattern>(UIA_InvokePatternId)
            {
                return pat.Invoke().is_ok();
            }
            false
        }
    }

    fn cycle_repeat(&mut self) -> bool {
        if !self.ensure_elements() {
            return false;
        }
        let Some(ref el) = self.repeat_el else {
            return false;
        };
        unsafe {
            if let Ok(pat) = el
                .GetCurrentPatternAs::<IUIAutomationLegacyIAccessiblePattern>(
                    UIA_LegacyIAccessiblePatternId,
                )
            {
                if pat.DoDefaultAction().is_ok() {
                    return true;
                }
            }
            if let Ok(pat) =
                el.GetCurrentPatternAs::<IUIAutomationInvokePattern>(UIA_InvokePatternId)
            {
                if pat.Invoke().is_ok() {
                    return true;
                }
            }
            if let Ok(pat) =
                el.GetCurrentPatternAs::<IUIAutomationTogglePattern>(UIA_TogglePatternId)
            {
                return pat.Toggle().is_ok();
            }
            false
        }
    }
}

thread_local! {
    static APPLE_MUSIC_UIA: std::cell::RefCell<AppleMusicUiaReader> =
        std::cell::RefCell::new(AppleMusicUiaReader::default());
}

/// Reads the live playback position & duration of the Windows Apple Music desktop app via cached
/// Win32 UI Automation elements (`<1 ms` after initial attach; returns `None` when minimized).
pub fn read_apple_music_uia_timeline() -> Option<AppleMusicTimeline> {
    APPLE_MUSIC_UIA.with(|cell| cell.borrow_mut().read_timeline())
}

/// Scrubs the Windows Apple Music desktop app's `LCDScrubber` / `Scrubber` via UI Automation when
/// WinRT SMTC `TryChangePlaybackPositionAsync` is ignored by Apple Music.
pub fn seek_apple_music_uia(secs: f64, duration_hint: f64) -> bool {
    APPLE_MUSIC_UIA.with(|cell| cell.borrow_mut().seek(secs, duration_hint))
}

/// Reads Apple Music Windows `ShuffleButton` and `RepeatButton` state via UI Automation.
pub fn read_apple_music_uia_controls() -> Option<AppleMusicControlsState> {
    APPLE_MUSIC_UIA.with(|cell| cell.borrow_mut().read_controls())
}

/// Toggles Apple Music Windows `ShuffleButton` in the background via UI Automation.
pub fn toggle_apple_music_shuffle_uia() -> bool {
    APPLE_MUSIC_UIA.with(|cell| cell.borrow_mut().toggle_shuffle())
}

/// Cycles Apple Music Windows `RepeatButton` (Off -> All -> One) in the background via UI Automation.
pub fn cycle_apple_music_repeat_uia() -> bool {
    APPLE_MUSIC_UIA.with(|cell| cell.borrow_mut().cycle_repeat())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn paused_spotify_web_tab_beats_playing_youtube_music_tab() {
        // Exact screenshot scenario 1: Suit & Tie is paused on Spotify Web (tab title reset to
        // "Spotify – Web Player"), while YouTube Music is actively playing another song.
        let spotify_score = score_media_tab_name(
            "spotify – web player: music for everyone",
            "suit & tie",
            "suit & tie",
            "rpt mck",
            "rpt mck, hoàng tôn",
            "99%",
            false,
            "suit & tie • rpt mck",
            true,
        );
        let yt_playing_score = score_media_tab_name(
            "tệ thật, anh nhớ em - youtube music - audio playing",
            "suit & tie",
            "suit & tie",
            "rpt mck",
            "rpt mck, hoàng tôn",
            "99%",
            false,
            "suit & tie • rpt mck",
            false,
        );
        assert!(
            spotify_score > yt_playing_score,
            "expected spotify ({spotify_score}) > yt playing ({yt_playing_score})"
        );
        let spotify_no_hint = score_media_tab_name(
            "spotify – web player: music for everyone",
            "suit & tie",
            "suit & tie",
            "rpt mck",
            "rpt mck, hoàng tôn",
            "",
            false,
            "",
            false,
        );
        assert!(spotify_no_hint > yt_playing_score);
    }

    #[test]
    fn spotify_web_same_song_beats_youtube_tab() {
        // Exact screenshot scenario 2: BOTH Spotify Web and YouTube have "Về Đi Em" open in Chrome!
        let spotify_sc = score_media_tab_name(
            "về đi em • trúc nhân, rhymastic",
            "về đi em",
            "về đi em",
            "trúc nhân",
            "trúc nhân, rhymastic",
            "về đi em",
            true,
            "",
            false,
        );
        let yt_sc = score_media_tab_name(
            "trúc nhân ft. rhymastic | về đi em | official performance - youtube",
            "về đi em",
            "về đi em",
            "trúc nhân",
            "trúc nhân, rhymastic",
            "về đi em",
            true,
            "",
            false,
        );
        assert!(
            spotify_sc > yt_sc,
            "expected spotify ({spotify_sc}) > youtube ({yt_sc})"
        );
    }

    #[test]
    fn extracts_youtube_video_id_from_browser_urls() {
        assert_eq!(
            extract_youtube_video_id_from_url(
                "https://music.youtube.com/watch?v=WgYQhO5D9uk&list=RDAMVMX5KvHXWPYm4"
            ),
            Some("WgYQhO5D9uk".to_string())
        );
        assert_eq!(
            extract_youtube_video_id_from_url("youtube.com/watch?list=PL123&v=dQw4w9WgXcQ#t=10"),
            Some("dQw4w9WgXcQ".to_string())
        );
        assert_eq!(
            extract_youtube_video_id_from_url("https://youtu.be/WgYQhO5D9uk?si=abc"),
            Some("WgYQhO5D9uk".to_string())
        );
        assert_eq!(
            extract_youtube_video_id_from_url("https://open.spotify.com/track/6BnPsHZv1jPbPAsQsm0s5b"),
            None
        );
    }

    #[test]
    fn parses_apple_music_uia_clock_and_remaining_duration() {
        assert_eq!(parse_clock_secs("0:05"), Some(5.0));
        assert_eq!(parse_clock_secs("1:23"), Some(83.0));
        assert_eq!(parse_clock_secs("1:02:15"), Some(3735.0));
        assert_eq!(parse_clock_secs("-2:15"), Some(135.0));
        assert_eq!(parse_clock_secs("\u{2212}2:15"), Some(135.0));
        assert_eq!(parse_clock_secs("bad"), None);

        assert_eq!(
            combine_current_and_duration(Some("1:23"), Some("-2:15")),
            Some((83.0, 218.0))
        );
        assert_eq!(
            combine_current_and_duration(Some("0:42"), Some("\u{2212}3:00")),
            Some((42.0, 222.0))
        );
        assert_eq!(
            combine_current_and_duration(Some("1:00"), Some("3:40")),
            Some((60.0, 220.0))
        );
    }
}
