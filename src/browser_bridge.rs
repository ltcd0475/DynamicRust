#![allow(dead_code)]

use crate::spotify_auth::{csprng_fill, ct_eq, load_dpapi_secret, save_dpapi_secret};
use serde::{Deserialize, Serialize};
use serde_json::Value;
use std::collections::VecDeque;
use std::io::{Read, Write};
use std::net::{TcpListener, TcpStream};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, Condvar, Mutex, OnceLock};
use std::time::{Duration, Instant};

pub const BRIDGE_PORT: u16 = 27184;
const BRIDGE_ADDR: &str = "127.0.0.1:27184";
const MAX_STATE_AGE: Duration = Duration::from_secs(18);
const MAX_POLL_AGE: Duration = Duration::from_secs(30);
const LONG_POLL_WAIT: Duration = Duration::from_secs(20);
const MAX_CONCURRENT_CONNS: usize = 10;
const MAX_POLL_WAITERS: usize = 3;

struct ConnGuard<'a>(&'a AtomicUsize);
impl Drop for ConnGuard<'_> {
    fn drop(&mut self) {
        self.0.fetch_sub(1, Ordering::AcqRel);
    }
}

#[derive(Debug, Clone, Default, Serialize, Deserialize, PartialEq, Eq)]
pub struct BrowserMediaState {
    #[serde(default)]
    pub source: String,
    #[serde(default)]
    pub shuffle: Option<bool>,
    #[serde(default)]
    pub repeat: Option<u8>,
    #[serde(default)]
    pub liked: Option<bool>,
    #[serde(default)]
    pub can_shuffle: bool,
    #[serde(default)]
    pub can_repeat: bool,
    #[serde(default)]
    pub can_like: bool,
}

#[derive(Debug, Clone)]
enum BridgeCmd {
    Simple(String),
    PlayUrl { url: String, source: &'static str },
}

struct BridgeState {
    seq: u64,
    cmds: VecDeque<(u64, BridgeCmd)>,
    ended_video_ids: VecDeque<Option<String>>,
    media: Option<BrowserMediaState>,
    media_at: Option<Instant>,
    last_poll_at: Option<Instant>,
}

impl Default for BridgeState {
    fn default() -> Self {
        Self {
            seq: 0,
            cmds: VecDeque::with_capacity(16),
            ended_video_ids: VecDeque::with_capacity(8),
            media: None,
            media_at: None,
            last_poll_at: None,
        }
    }
}

pub(crate) struct BridgeHub {
    token: String,
    session_id: String,
    port: u16,
    mu: Mutex<BridgeState>,
    cv: Condvar,
    active_conns: AtomicUsize,
    poll_waiters: AtomicUsize,
}

impl BridgeHub {
    fn new(port: u16, token: String) -> Arc<Self> {
        Arc::new(Self {
            token,
            session_id: generate_random_hex_id(8),
            port,
            mu: Mutex::new(BridgeState::default()),
            cv: Condvar::new(),
            active_conns: AtomicUsize::new(0),
            poll_waiters: AtomicUsize::new(0),
        })
    }
}

#[derive(Default)]
struct UiCallbacks {
    on_conn_change: Option<Arc<dyn Fn() + Send + Sync>>,
    on_track_ended: Option<Arc<dyn Fn() + Send + Sync>>,
}

static HUB: OnceLock<Arc<BridgeHub>> = OnceLock::new();
static TOKEN_ONCE: OnceLock<String> = OnceLock::new();
static STARTED: OnceLock<()> = OnceLock::new();
static UI_CALLBACKS: OnceLock<Mutex<UiCallbacks>> = OnceLock::new();

fn ui_callbacks() -> &'static Mutex<UiCallbacks> {
    UI_CALLBACKS.get_or_init(|| Mutex::new(UiCallbacks::default()))
}

fn notify_ui_conn_change() {
    let cb = ui_callbacks()
        .lock()
        .ok()
        .and_then(|g| g.on_conn_change.clone());
    if let Some(f) = cb {
        f();
    }
}

fn notify_ui_track_ended() {
    let cb = ui_callbacks()
        .lock()
        .ok()
        .and_then(|g| g.on_track_ended.clone());
    if let Some(f) = cb {
        f();
    }
}

fn generate_random_hex_id(byte_len: usize) -> String {
    let mut b = vec![0u8; byte_len.max(4)];
    if !csprng_fill(&mut b) {
        let nanos = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map(|d| d.as_nanos())
            .unwrap_or(0);
        for (i, dst) in b.iter_mut().enumerate() {
            *dst = (nanos >> ((i % 16) * 8)) as u8 ^ (i as u8).wrapping_mul(37);
        }
    }
    let mut s = String::with_capacity(b.len() * 2);
    for byte in b {
        s.push_str(&format!("{byte:02x}"));
    }
    s
}

fn bridge_token_store_path() -> PathBuf {
    crate::config::config_file_path().with_file_name("bridge_token.json")
}

pub fn locate_extension_dir() -> Option<PathBuf> {
    if let Ok(exe) = std::env::current_exe() {
        for ancestor in exe.ancestors().take(4) {
            let cand = ancestor.join("browser-extension");
            if cand.join("manifest.json").is_file() {
                return Some(cand);
            }
        }
    }
    if let Ok(cwd) = std::env::current_dir() {
        let cand = cwd.join("browser-extension");
        if cand.join("manifest.json").is_file() {
            return Some(cand);
        }
    }
    if let Some(manifest_dir) = option_env!("CARGO_MANIFEST_DIR") {
        let cand = Path::new(manifest_dir).join("browser-extension");
        if cand.join("manifest.json").is_file() {
            return Some(cand);
        }
    }
    None
}

fn sync_token_to_extension_dir(token: &str) {
    if let Some(ext_dir) = locate_extension_dir() {
        let p = ext_dir.join("bridge_token.txt");
        let existing = std::fs::read_to_string(&p).unwrap_or_default();
        if existing.trim() != token {
            let _ = std::fs::write(&p, token);
        }
    }
}

fn load_or_create_bridge_token() -> String {
    let path = bridge_token_store_path();
    if let Some((plain, was_legacy)) = load_dpapi_secret(&path) {
        let tok = String::from_utf8_lossy(&plain).trim().to_string();
        if tok.len() >= 24 && tok.chars().all(|c| c.is_ascii_alphanumeric()) {
            if was_legacy {
                let _ = save_dpapi_secret(&path, tok.as_bytes());
            }
            sync_token_to_extension_dir(&tok);
            return tok;
        }
    }
    let tok = generate_random_hex_id(24);
    let _ = save_dpapi_secret(&path, tok.as_bytes());
    sync_token_to_extension_dir(&tok);
    tok
}

/// Returns the per-install localhost bridge Bearer token (syncing `bridge_token.txt` into
/// `browser-extension/` on first access).
pub fn bridge_token() -> &'static str {
    TOKEN_ONCE.get_or_init(load_or_create_bridge_token).as_str()
}

fn hub() -> &'static Arc<BridgeHub> {
    HUB.get_or_init(|| BridgeHub::new(BRIDGE_PORT, bridge_token().to_string()))
}

pub fn register_ui_callbacks(
    on_conn_change: Arc<dyn Fn() + Send + Sync>,
    on_track_ended: Arc<dyn Fn() + Send + Sync>,
) {
    if let Ok(mut g) = ui_callbacks().lock() {
        g.on_conn_change = Some(on_conn_change);
        g.on_track_ended = Some(on_track_ended);
    }
}

pub fn start(on_state_change: Arc<dyn Fn() + Send + Sync>) {
    let h = hub().clone();
    STARTED.get_or_init(|| {
        let _ = std::thread::Builder::new()
            .name("browser-bridge".to_string())
            .stack_size(512 * 1024)
            .spawn(move || run_server(h, BRIDGE_ADDR, on_state_change, true));
    });
}

pub fn open_extension_folder(owner_hwnd_raw: isize) {
    let tok = bridge_token();
    sync_token_to_extension_dir(tok);
    let _ = crate::search::set_clipboard_text(tok, owner_hwnd_raw);
    let Some(dir) = locate_extension_dir() else {
        return;
    };
    #[cfg(target_os = "windows")]
    {
        use windows::core::PCWSTR;
        use windows::Win32::UI::Shell::ShellExecuteW;
        use windows::Win32::UI::WindowsAndMessaging::SW_SHOWNORMAL;
        let wide_op: Vec<u16> = "open\0".encode_utf16().collect();
        let wide_dir: Vec<u16> = dir
            .to_string_lossy()
            .encode_utf16()
            .chain(std::iter::once(0))
            .collect();
        unsafe {
            let _ = ShellExecuteW(
                None,
                PCWSTR(wide_op.as_ptr()),
                PCWSTR(wide_dir.as_ptr()),
                PCWSTR::null(),
                PCWSTR::null(),
                SW_SHOWNORMAL,
            );
        }
    }
    #[cfg(not(target_os = "windows"))]
    let _ = dir;
}

pub fn live_state() -> Option<BrowserMediaState> {
    let g = hub().mu.lock().ok()?;
    let at = g.media_at?;
    if at.elapsed() <= MAX_STATE_AGE {
        g.media.clone()
    } else {
        None
    }
}

pub fn is_client_connected() -> bool {
    let Ok(g) = hub().mu.lock() else {
        return false;
    };
    g.last_poll_at
        .is_some_and(|at| at.elapsed() <= MAX_POLL_AGE)
}

fn push_cmd_on_hub(h: &Arc<BridgeHub>, cmd: BridgeCmd) -> bool {
    let Ok(mut g) = h.mu.lock() else {
        return false;
    };
    let connected = g
        .last_poll_at
        .is_some_and(|at| at.elapsed() <= MAX_POLL_AGE);
    g.seq = g.seq.wrapping_add(1).max(1);
    let seq = g.seq;
    if g.cmds.len() >= 16 {
        g.cmds.pop_front();
    }
    g.cmds.push_back((seq, cmd));
    h.cv.notify_all();
    connected
}

pub fn send_command(cmd: &str) -> bool {
    push_cmd_on_hub(hub(), BridgeCmd::Simple(cmd.to_string()))
}

pub fn try_play_url(url: &str, prefer_ytm: bool) -> bool {
    if !url.starts_with("https://music.youtube.com/")
        && !url.starts_with("https://www.youtube.com/")
    {
        return false;
    }
    let h = hub();
    if !is_client_connected() {
        return false;
    }
    let source = if prefer_ytm { "ytm" } else { "youtube" };
    push_cmd_on_hub(
        h,
        BridgeCmd::PlayUrl {
            url: url.to_string(),
            source,
        },
    )
}

pub fn send_pause() -> bool {
    if !is_client_connected() {
        return false;
    }
    send_command("pause")
}

pub fn pop_ended_video_id() -> Option<Option<String>> {
    hub().mu
        .lock()
        .ok()
        .and_then(|mut g| g.ended_video_ids.pop_front())
}

fn is_origin_allowed(origin_header: Option<&str>) -> bool {
    let Some(raw) = origin_header else {
        return true;
    };
    let o = raw.trim().to_ascii_lowercase();
    if o.is_empty() {
        return false;
    }
    o.starts_with("chrome-extension://")
        || o.starts_with("moz-extension://")
        || o.starts_with("extension://")
}

fn is_host_allowed(host_header: Option<&str>, port: u16) -> bool {
    let Some(raw) = host_header else {
        return true;
    };
    let h = raw.trim().to_ascii_lowercase();
    h == format!("127.0.0.1:{port}") || h == "127.0.0.1"
}

fn parse_poll_after(path: &str) -> u64 {
    let Some(q) = path.split('?').nth(1) else {
        return 0;
    };
    for pair in q.split('&') {
        if let Some((k, v)) = pair.split_once('=') {
            if k == "after" {
                return v.trim().parse::<u64>().unwrap_or(0);
            }
        }
    }
    0
}

fn write_http_response(
    stream: &mut TcpStream,
    status: &str,
    body: &str,
    allowed_origin: Option<&str>,
) {
    let cors_hdr = match allowed_origin {
        Some(o) if !o.trim().is_empty() => format!(
            "Access-Control-Allow-Origin: {}\r\nVary: Origin\r\nAccess-Control-Allow-Methods: GET, POST, OPTIONS\r\nAccess-Control-Allow-Headers: Content-Type, Authorization\r\n",
            o.trim()
        ),
        _ => String::new(),
    };
    let resp = format!(
        "HTTP/1.1 {status}\r\nContent-Type: application/json; charset=utf-8\r\n{cors_hdr}Cache-Control: no-store\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
        body.len()
    );
    let _ = stream.write_all(resp.as_bytes());
    let _ = stream.flush();
}

fn find_header_end(buf: &[u8]) -> Option<usize> {
    buf.windows(4).position(|w| w == b"\r\n\r\n")
}

fn read_http_request(stream: &mut TcpStream) -> Option<Vec<u8>> {
    let deadline = Instant::now() + Duration::from_millis(1500);
    let _ = stream.set_write_timeout(Some(Duration::from_secs(3)));
    let mut req_bytes: Vec<u8> = Vec::with_capacity(1024);
    let mut chunk = [0u8; 2048];
    let mut header_end: Option<usize> = None;

    while header_end.is_none() {
        let rem = deadline.saturating_duration_since(Instant::now());
        if rem.is_zero() {
            return None;
        }
        let _ = stream.set_read_timeout(Some(rem));
        let Ok(n) = stream.read(&mut chunk) else {
            return None;
        };
        if n == 0 {
            return None;
        }
        req_bytes.extend_from_slice(&chunk[..n]);
        header_end = find_header_end(&req_bytes);
        if req_bytes.len() >= 8192 && header_end.is_none() {
            return None;
        }
    }

    let hdr_end = header_end?;
    let hdr_str = std::str::from_utf8(&req_bytes[..hdr_end]).ok()?;
    let mut content_len = 0usize;
    for line in hdr_str.split("\r\n").skip(1) {
        if let Some((k, v)) = line.split_once(':') {
            if k.trim().eq_ignore_ascii_case("Content-Length") {
                content_len = v.trim().parse::<usize>().ok()?.min(16_384);
                break;
            }
        }
    }

    let total_needed = hdr_end + 4 + content_len;
    while req_bytes.len() < total_needed {
        let rem = deadline.saturating_duration_since(Instant::now());
        if rem.is_zero() {
            return None;
        }
        let _ = stream.set_read_timeout(Some(rem));
        let Ok(n) = stream.read(&mut chunk) else {
            return None;
        };
        if n == 0 {
            return None;
        }
        req_bytes.extend_from_slice(&chunk[..n]);
    }
    req_bytes.truncate(total_needed);
    Some(req_bytes)
}

fn handle_client(
    mut stream: TcpStream,
    h: &Arc<BridgeHub>,
    on_state_change: &Arc<dyn Fn() + Send + Sync>,
    fire_ui_callbacks: bool,
) {
    let Some(req_bytes) = read_http_request(&mut stream) else {
        return;
    };
    let Some(hdr_end) = find_header_end(&req_bytes) else {
        write_http_response(&mut stream, "400 Bad Request", r#"{"ok":false}"#, None);
        return;
    };
    let Ok(head) = std::str::from_utf8(&req_bytes[..hdr_end]) else {
        write_http_response(&mut stream, "400 Bad Request", r#"{"ok":false}"#, None);
        return;
    };
    let body_bytes = &req_bytes[hdr_end + 4..];

    let mut lines = head.split("\r\n");
    let request_line = lines.next().unwrap_or("");
    let mut parts = request_line.split_whitespace();
    let method = parts.next().unwrap_or("");
    let target = parts.next().unwrap_or("");
    let path = target.split('?').next().unwrap_or(target);

    let mut origin: Option<&str> = None;
    let mut host: Option<&str> = None;
    let mut auth_bearer: Option<&str> = None;
    for line in lines {
        if let Some((k, v)) = line.split_once(':') {
            let kt = k.trim();
            let vt = v.trim();
            if kt.eq_ignore_ascii_case("Origin") {
                origin = Some(vt);
            } else if kt.eq_ignore_ascii_case("Host") {
                host = Some(vt);
            } else if kt.eq_ignore_ascii_case("Authorization") {
                if let Some(rest) = vt
                    .strip_prefix("Bearer ")
                    .or_else(|| vt.strip_prefix("bearer "))
                {
                    auth_bearer = Some(rest.trim());
                }
            }
        }
    }

    if !is_host_allowed(host, h.port) || !is_origin_allowed(origin) {
        write_http_response(&mut stream, "403 Forbidden", r#"{"ok":false}"#, None);
        return;
    }

    if method.eq_ignore_ascii_case("OPTIONS") {
        write_http_response(&mut stream, "204 No Content", "", origin);
        return;
    }

    let authed = auth_bearer.is_some_and(|tok| ct_eq(tok.as_bytes(), h.token.as_bytes()));
    if !authed {
        write_http_response(&mut stream, "401 Unauthorized", r#"{"ok":false}"#, origin);
        return;
    }

    if path == "/status" || path == "/ping" {
        if !method.eq_ignore_ascii_case("GET") {
            write_http_response(
                &mut stream,
                "405 Method Not Allowed",
                r#"{"ok":false}"#,
                origin,
            );
            return;
        }
        let body = serde_json::json!({
            "ok": true,
            "app": "rustamic",
            "sessionId": h.session_id,
        })
        .to_string();
        write_http_response(&mut stream, "200 OK", &body, origin);
        return;
    }

    if path == "/poll" {
        if !method.eq_ignore_ascii_case("GET") {
            write_http_response(
                &mut stream,
                "405 Method Not Allowed",
                r#"{"ok":false}"#,
                origin,
            );
            return;
        }
        if h.poll_waiters.fetch_add(1, Ordering::AcqRel) >= MAX_POLL_WAITERS {
            h.poll_waiters.fetch_sub(1, Ordering::AcqRel);
            write_http_response(
                &mut stream,
                "429 Too Many Requests",
                r#"{"ok":false}"#,
                origin,
            );
            return;
        }
        let _waiter_guard = ConnGuard(&h.poll_waiters);

        let after = parse_poll_after(target);
        let mut g = match h.mu.lock() {
            Ok(g) => g,
            Err(_) => return,
        };
        let was_connected = g
            .last_poll_at
            .is_some_and(|at| at.elapsed() <= MAX_POLL_AGE);
        g.last_poll_at = Some(Instant::now());
        if !was_connected && fire_ui_callbacks {
            notify_ui_conn_change();
        }
        if g.seq <= after {
            let (guard, _) = match h.cv.wait_timeout_while(g, LONG_POLL_WAIT, |st| st.seq <= after)
            {
                Ok(res) => res,
                Err(_) => return,
            };
            g = guard;
        }
        g.last_poll_at = Some(Instant::now());
        let next_cmd = g.cmds.iter().find(|(s, _)| *s > after).cloned();
        let cur_seq = g.seq;
        drop(g);

        let resp_val = match next_cmd {
            Some((s, BridgeCmd::Simple(cmd))) => serde_json::json!({
                "seq": s,
                "sessionId": h.session_id,
                "cmd": cmd,
            }),
            Some((s, BridgeCmd::PlayUrl { url, source })) => serde_json::json!({
                "seq": s,
                "sessionId": h.session_id,
                "cmd": "play_url",
                "url": url,
                "source": source,
            }),
            None => serde_json::json!({
                "seq": cur_seq,
                "sessionId": h.session_id,
                "cmd": Value::Null,
            }),
        };
        write_http_response(&mut stream, "200 OK", &resp_val.to_string(), origin);
        return;
    }

    if path == "/state" {
        if !method.eq_ignore_ascii_case("POST") {
            write_http_response(
                &mut stream,
                "405 Method Not Allowed",
                r#"{"ok":false}"#,
                origin,
            );
            return;
        }
        if let Ok(parsed) = serde_json::from_slice::<BrowserMediaState>(body_bytes) {
            if let Ok(mut g) = h.mu.lock() {
                let was_connected = g
                    .last_poll_at
                    .is_some_and(|at| at.elapsed() <= MAX_POLL_AGE);
                let changed = g.media.as_ref() != Some(&parsed);
                g.media = Some(parsed);
                g.media_at = Some(Instant::now());
                g.last_poll_at = Some(Instant::now());
                drop(g);
                if !was_connected && fire_ui_callbacks {
                    notify_ui_conn_change();
                }
                if changed {
                    on_state_change();
                }
            }
            write_http_response(&mut stream, "200 OK", r#"{"ok":true}"#, origin);
        } else {
            write_http_response(&mut stream, "400 Bad Request", r#"{"ok":false}"#, origin);
        }
        return;
    }

    if path == "/ended" {
        if !method.eq_ignore_ascii_case("POST") {
            write_http_response(
                &mut stream,
                "405 Method Not Allowed",
                r#"{"ok":false}"#,
                origin,
            );
            return;
        }
        let ended_vid = serde_json::from_slice::<Value>(body_bytes)
            .ok()
            .and_then(|v| {
                v.get("videoId")
                    .and_then(Value::as_str)
                    .map(str::trim)
                    .filter(|id| crate::search::is_valid_yt_video_id(id))
                    .map(str::to_string)
            });
        if let Ok(mut g) = h.mu.lock() {
            if g.ended_video_ids.len() >= 16 {
                g.ended_video_ids.pop_front();
            }
            g.ended_video_ids.push_back(ended_vid);
            g.last_poll_at = Some(Instant::now());
        }
        if fire_ui_callbacks {
            notify_ui_track_ended();
        }
        write_http_response(&mut stream, "200 OK", r#"{"ok":true}"#, origin);
        return;
    }

    write_http_response(&mut stream, "404 Not Found", r#"{"ok":false}"#, origin);
}

fn spawn_accept_loop(
    listener: TcpListener,
    h: Arc<BridgeHub>,
    on_state_change: Arc<dyn Fn() + Send + Sync>,
    fire_ui_callbacks: bool,
) {
    for incoming in listener.incoming() {
        let Ok(stream) = incoming else {
            break;
        };
        if h.active_conns.fetch_add(1, Ordering::AcqRel) >= MAX_CONCURRENT_CONNS {
            h.active_conns.fetch_sub(1, Ordering::AcqRel);
            drop(stream);
            continue;
        }
        let hub_c = h.clone();
        let cb = on_state_change.clone();
        if std::thread::Builder::new()
            .name("bridge-req".to_string())
            .stack_size(256 * 1024)
            .spawn(move || {
                let _guard = ConnGuard(&hub_c.active_conns);
                handle_client(stream, &hub_c, &cb, fire_ui_callbacks);
            })
            .is_err()
        {
            h.active_conns.fetch_sub(1, Ordering::AcqRel);
        }
    }
}

fn run_server(
    h: Arc<BridgeHub>,
    addr: &str,
    on_state_change: Arc<dyn Fn() + Send + Sync>,
    fire_ui_callbacks: bool,
) {
    let Ok(listener) = TcpListener::bind(addr) else {
        return;
    };
    spawn_accept_loop(listener, h, on_state_change, fire_ui_callbacks);
}

#[cfg(test)]
pub(crate) fn start_test_server(token: String) -> (u16, Arc<BridgeHub>) {
    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let port = listener.local_addr().unwrap().port();
    let h = BridgeHub::new(port, token);
    let hc = h.clone();
    let cb: Arc<dyn Fn() + Send + Sync> = Arc::new(|| {});
    let _ = std::thread::Builder::new()
        .name("bridge-test-srv".to_string())
        .stack_size(256 * 1024)
        .spawn(move || spawn_accept_loop(listener, hc, cb, false));
    (port, h)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn http_call(
        port: u16,
        method: &str,
        path: &str,
        host: &str,
        origin: Option<&str>,
        token: Option<&str>,
        body: &str,
    ) -> (u16, String) {
        let mut s = TcpStream::connect(format!("127.0.0.1:{port}")).unwrap();
        let _ = s.set_read_timeout(Some(Duration::from_secs(3)));
        let mut req = format!("{method} {path} HTTP/1.1\r\nHost: {host}\r\n");
        if let Some(o) = origin {
            req.push_str(&format!("Origin: {o}\r\n"));
        }
        if let Some(t) = token {
            req.push_str(&format!("Authorization: Bearer {t}\r\n"));
        }
        if !body.is_empty() {
            req.push_str(&format!(
                "Content-Type: application/json\r\nContent-Length: {}\r\n",
                body.len()
            ));
        }
        req.push_str("Connection: close\r\n\r\n");
        req.push_str(body);
        s.write_all(req.as_bytes()).unwrap();
        let mut buf = Vec::new();
        let _ = s.read_to_end(&mut buf);
        let text = String::from_utf8_lossy(&buf).to_string();
        let code = text
            .lines()
            .next()
            .and_then(|l| l.split_whitespace().nth(1))
            .and_then(|c| c.parse::<u16>().ok())
            .unwrap_or(0);
        let resp_body = text.split_once("\r\n\r\n").map(|(_, b)| b).unwrap_or("");
        (code, resp_body.to_string())
    }

    #[test]
    fn parse_poll_after_extracts_seq() {
        assert_eq!(parse_poll_after("/poll?after=42"), 42);
        assert_eq!(parse_poll_after("/poll?foo=1&after=19&bar=2"), 19);
        assert_eq!(parse_poll_after("/poll"), 0);
    }

    #[test]
    fn origin_guard_strictly_allows_only_extensions_and_rejects_null_and_web() {
        assert!(!is_origin_allowed(Some("https://evil.example.com")));
        assert!(!is_origin_allowed(Some("http://localhost:3000")));
        assert!(!is_origin_allowed(Some("null")));
        assert!(!is_origin_allowed(Some("file:///C:/test.html")));
        assert!(!is_origin_allowed(Some("")));
        assert!(is_origin_allowed(Some("chrome-extension://abcdef123456")));
        assert!(is_origin_allowed(Some("moz-extension://abcdef123456")));
        assert!(is_origin_allowed(Some("extension://abcdef123456")));
        assert!(is_origin_allowed(None));
    }

    #[test]
    fn host_guard_blocks_dns_rebinding() {
        assert!(is_host_allowed(Some("127.0.0.1:27184"), 27184));
        assert!(is_host_allowed(Some("127.0.0.1"), 27184));
        assert!(is_host_allowed(None, 27184));
        assert!(!is_host_allowed(Some("evil.attacker.com:27184"), 27184));
        assert!(!is_host_allowed(Some("localhost:27184"), 27184));
    }

    #[test]
    fn bridge_enforces_security_and_delivers_commands_and_ended_video_id() {
        let tok = "test_unified_bridge_token_0123456789AB".to_string();
        let (port, hub) = start_test_server(tok.clone());
        let host = format!("127.0.0.1:{port}");

        // Reject missing token (401), evil Host (403), evil Origin (403), GET /ended (405)
        assert_eq!(http_call(port, "GET", "/status", &host, None, None, "").0, 401);
        assert_eq!(
            http_call(port, "GET", "/status", "evil.example:27184", None, Some(&tok), "").0,
            403
        );
        assert_eq!(
            http_call(
                port,
                "GET",
                "/status",
                &host,
                Some("https://evil.example"),
                Some(&tok),
                ""
            )
            .0,
            403
        );
        assert_eq!(
            http_call(
                port,
                "GET",
                "/ended",
                &host,
                Some("chrome-extension://ext"),
                Some(&tok),
                ""
            )
            .0,
            405
        );

        // Authorized GET /status returns boot sessionId
        let (st_code, st_body) = http_call(
            port,
            "GET",
            "/status",
            &host,
            Some("chrome-extension://ext"),
            Some(&tok),
            "",
        );
        assert_eq!(st_code, 200);
        assert!(st_body.contains("\"sessionId\""));

        // Queue play_url and pause commands, poll sequentially
        let _ = push_cmd_on_hub(
            &hub,
            BridgeCmd::PlayUrl {
                url: "https://music.youtube.com/watch?v=dQw4w9WgXcQ".to_string(),
                source: "ytm",
            },
        );
        let (p1_code, p1_body) = http_call(
            port,
            "GET",
            "/poll?after=0",
            &host,
            Some("chrome-extension://ext"),
            Some(&tok),
            "",
        );
        assert_eq!(p1_code, 200);
        assert!(p1_body.contains("\"cmd\":\"play_url\""));
        assert!(p1_body.contains("dQw4w9WgXcQ"));

        assert!(push_cmd_on_hub(&hub, BridgeCmd::Simple("pause".to_string())));
        let (p2_code, p2_body) = http_call(
            port,
            "GET",
            "/poll?after=1",
            &host,
            Some("chrome-extension://ext"),
            Some(&tok),
            "",
        );
        assert_eq!(p2_code, 200);
        assert!(p2_body.contains("\"cmd\":\"pause\""));

        // POST /state stores live BrowserMediaState on hub
        let state_json = r#"{"source":"ytmusic","shuffle":true,"repeat":1,"liked":true,"can_shuffle":true,"can_repeat":true,"can_like":true}"#;
        let (st2_code, _) = http_call(
            port,
            "POST",
            "/state",
            &host,
            Some("chrome-extension://ext"),
            Some(&tok),
            state_json,
        );
        assert_eq!(st2_code, 200);
        assert!(hub.mu.lock().unwrap().media.as_ref().unwrap().can_like);

        // POST /ended validates 11-char YouTube videoId
        let (end_code, _) = http_call(
            port,
            "POST",
            "/ended",
            &host,
            Some("chrome-extension://ext"),
            Some(&tok),
            r#"{"videoId":"dQw4w9WgXcQ"}"#,
        );
        assert_eq!(end_code, 200);
        assert_eq!(
            hub.mu.lock().unwrap().ended_video_ids.pop_front(),
            Some(Some("dQw4w9WgXcQ".to_string()))
        );
    }
}
