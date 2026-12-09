#![allow(dead_code)]

use crate::lyrics::sha256_bytes;
use serde::{Deserialize, Serialize};
use std::fs;
use std::io::{Read, Write};
use std::net::TcpListener;
use std::path::{Path, PathBuf};
use std::sync::{Mutex, OnceLock};
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

pub const REDIRECT_URI: &str = "http://127.0.0.1:27183/callback";
const REDIRECT_BIND: &str = "127.0.0.1:27183";
const SCOPES: &str = "user-library-read user-library-modify user-read-currently-playing user-read-playback-state user-modify-playback-state";

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
struct SpotifyToken {
    access_token: String,
    refresh_token: String,
    expires_at_unix: u64,
    #[serde(default)]
    api_verified: bool,
}

#[derive(Debug, Deserialize)]
struct TokenResponse {
    access_token: String,
    #[serde(default)]
    refresh_token: Option<String>,
    #[serde(default = "default_expires_in")]
    expires_in: u64,
}

#[derive(Serialize, Deserialize)]
struct DpapiEnvelope {
    dpapi: String,
}

static TOKEN_CACHE: OnceLock<Mutex<Option<Option<SpotifyToken>>>> = OnceLock::new();

fn token_cache() -> &'static Mutex<Option<Option<SpotifyToken>>> {
    TOKEN_CACHE.get_or_init(|| Mutex::new(None))
}

fn default_expires_in() -> u64 {
    3600
}

fn now_unix() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_secs())
        .unwrap_or(0)
}

fn token_file_path() -> PathBuf {
    crate::config::config_file_path().with_file_name("spotify_token.json")
}

/// Fills `buf` from the OS cryptographically-secure PRNG (`BCryptGenRandom` on Windows,
/// `/dev/urandom` on Unix).
pub fn csprng_fill(buf: &mut [u8]) -> bool {
    if buf.is_empty() {
        return true;
    }
    #[cfg(target_os = "windows")]
    unsafe {
        use windows::Win32::Security::Cryptography::{
            BCryptGenRandom, BCRYPT_USE_SYSTEM_PREFERRED_RNG,
        };
        BCryptGenRandom(None, buf, BCRYPT_USE_SYSTEM_PREFERRED_RNG).is_ok()
    }
    #[cfg(not(target_os = "windows"))]
    {
        if let Ok(mut f) = fs::File::open("/dev/urandom") {
            if f.read_exact(buf).is_ok() {
                return true;
            }
        }
        false
    }
}

/// Constant-time equality check for tokens, secrets, and OAuth nonces.
pub(crate) fn ct_eq(a: &[u8], b: &[u8]) -> bool {
    if a.len() != b.len() {
        return false;
    }
    let mut diff = 0u8;
    for (&x, &y) in a.iter().zip(b.iter()) {
        diff |= x ^ y;
    }
    diff == 0
}

pub(crate) fn write_secret_file_atomic(path: &Path, bytes: &[u8]) -> Result<(), String> {
    if let Some(parent) = path.parent() {
        fs::create_dir_all(parent).map_err(|e| e.to_string())?;
    }
    let tmp = path.with_extension(format!("tmp.{}", std::process::id()));
    fs::write(&tmp, bytes).map_err(|e| e.to_string())?;
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        let _ = fs::set_permissions(&tmp, fs::Permissions::from_mode(0o600));
    }
    if fs::rename(&tmp, path).is_err() {
        let _ = fs::remove_file(path);
        fs::rename(&tmp, path).map_err(|e| {
            let _ = fs::remove_file(&tmp);
            e.to_string()
        })?;
    }
    Ok(())
}

#[cfg(target_os = "windows")]
pub(crate) fn dpapi_protect(plain: &[u8]) -> Option<Vec<u8>> {
    use windows::core::PCWSTR;
    use windows::Win32::Foundation::{LocalFree, HLOCAL};
    use windows::Win32::Security::Cryptography::{
        CryptProtectData, CRYPTPROTECT_UI_FORBIDDEN, CRYPT_INTEGER_BLOB,
    };
    let in_blob = CRYPT_INTEGER_BLOB {
        cbData: u32::try_from(plain.len()).ok()?,
        pbData: plain.as_ptr() as *mut u8,
    };
    let mut out_blob = CRYPT_INTEGER_BLOB::default();
    unsafe {
        CryptProtectData(
            &in_blob,
            PCWSTR::null(),
            None,
            None,
            None,
            CRYPTPROTECT_UI_FORBIDDEN,
            &mut out_blob,
        )
        .ok()?;
        let res = if out_blob.pbData.is_null() || out_blob.cbData == 0 {
            None
        } else {
            Some(std::slice::from_raw_parts(out_blob.pbData, out_blob.cbData as usize).to_vec())
        };
        if !out_blob.pbData.is_null() {
            let _ = LocalFree(HLOCAL(out_blob.pbData as *mut _));
        }
        res
    }
}

#[cfg(target_os = "windows")]
pub(crate) fn dpapi_unprotect(cipher: &[u8]) -> Option<Vec<u8>> {
    use windows::Win32::Foundation::{LocalFree, HLOCAL};
    use windows::Win32::Security::Cryptography::{
        CryptUnprotectData, CRYPTPROTECT_UI_FORBIDDEN, CRYPT_INTEGER_BLOB,
    };
    let in_blob = CRYPT_INTEGER_BLOB {
        cbData: u32::try_from(cipher.len()).ok()?,
        pbData: cipher.as_ptr() as *mut u8,
    };
    let mut out_blob = CRYPT_INTEGER_BLOB::default();
    unsafe {
        CryptUnprotectData(
            &in_blob,
            None,
            None,
            None,
            None,
            CRYPTPROTECT_UI_FORBIDDEN,
            &mut out_blob,
        )
        .ok()?;
        let res = if out_blob.pbData.is_null() || out_blob.cbData == 0 {
            None
        } else {
            Some(std::slice::from_raw_parts(out_blob.pbData, out_blob.cbData as usize).to_vec())
        };
        if !out_blob.pbData.is_null() {
            let _ = LocalFree(HLOCAL(out_blob.pbData as *mut _));
        }
        res
    }
}

pub(crate) fn save_dpapi_secret(path: &Path, plain: &[u8]) -> Result<(), String> {
    #[cfg(target_os = "windows")]
    {
        let cipher = dpapi_protect(plain).ok_or_else(|| "DPAPI encryption failed".to_string())?;
        let env = DpapiEnvelope {
            dpapi: base64url_encode(&cipher),
        };
        let out = serde_json::to_string_pretty(&env).map_err(|e| e.to_string())?;
        write_secret_file_atomic(path, out.as_bytes())
    }
    #[cfg(not(target_os = "windows"))]
    {
        write_secret_file_atomic(path, plain)
    }
}

pub(crate) fn load_dpapi_secret(path: &Path) -> Option<(Vec<u8>, bool)> {
    let meta = fs::metadata(path).ok()?;
    if meta.len() > 65_536 {
        return None;
    }
    let raw = fs::read_to_string(path).ok()?;
    if let Ok(env) = serde_json::from_str::<DpapiEnvelope>(&raw) {
        #[cfg(target_os = "windows")]
        {
            let cipher = base64url_decode(&env.dpapi)?;
            let plain = dpapi_unprotect(&cipher)?;
            Some((plain, false))
        }
        #[cfg(not(target_os = "windows"))]
        {
            let _ = env;
            None
        }
    } else {
        Some((raw.into_bytes(), true))
    }
}

fn load_token_from(path: &Path) -> Option<SpotifyToken> {
    let (plain, was_legacy_plaintext) = load_dpapi_secret(path)?;
    let plain_str = std::str::from_utf8(&plain).ok()?;
    let tok = serde_json::from_str::<SpotifyToken>(plain_str).ok()?;
    if was_legacy_plaintext {
        // Transparently migrate legacy plaintext token file from v1.7.1/v1.7.2 to DPAPI storage.
        let _ = save_token_to(path, &tok);
    }
    Some(tok)
}

fn save_token_to(path: &Path, tok: &SpotifyToken) -> Result<(), String> {
    let json = serde_json::to_string_pretty(tok).map_err(|e| e.to_string())?;
    save_dpapi_secret(path, json.as_bytes())
}

fn load_token() -> Option<SpotifyToken> {
    if let Ok(g) = token_cache().lock() {
        if let Some(ref cached) = *g {
            return cached.clone();
        }
    }
    let loaded = load_token_from(&token_file_path());
    if let Ok(mut g) = token_cache().lock() {
        *g = Some(loaded.clone());
    }
    loaded
}

fn save_token(tok: &SpotifyToken) -> Result<(), String> {
    save_token_to(&token_file_path(), tok)?;
    if let Ok(mut g) = token_cache().lock() {
        *g = Some(Some(tok.clone()));
    }
    Ok(())
}

pub fn is_connected() -> bool {
    load_token().is_some_and(|t| t.api_verified && !t.refresh_token.trim().is_empty())
}

fn verify_api_access(access_token: &str) -> Result<(), String> {
    let auth_hdr = format!("Authorization: Bearer {access_token}\r\n");
    let (status, _) = https_request("GET", "api.spotify.com", "/v1/me", &auth_hdr, &[])?;
    if (200..300).contains(&status) {
        Ok(())
    } else if status == 403 {
        Err("Spotify Premium required".to_string())
    } else {
        Err(format!("Spotify API error ({status})"))
    }
}

pub fn disconnect() {
    if let Ok(mut g) = token_cache().lock() {
        *g = Some(None);
    }
    let _ = fs::remove_file(token_file_path());
}

/// RFC 4648 URL-safe base64 without padding.
fn base64url_encode(bytes: &[u8]) -> String {
    const TBL: &[u8; 64] = b"ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz0123456789-_";
    let mut out = String::with_capacity((bytes.len() * 4).div_ceil(3));
    for chunk in bytes.chunks(3) {
        let b0 = chunk[0] as u32;
        let b1 = if chunk.len() > 1 { chunk[1] as u32 } else { 0 };
        let b2 = if chunk.len() > 2 { chunk[2] as u32 } else { 0 };
        let n = (b0 << 16) | (b1 << 8) | b2;
        out.push(TBL[((n >> 18) & 0x3f) as usize] as char);
        out.push(TBL[((n >> 12) & 0x3f) as usize] as char);
        if chunk.len() > 1 {
            out.push(TBL[((n >> 6) & 0x3f) as usize] as char);
        }
        if chunk.len() > 2 {
            out.push(TBL[(n & 0x3f) as usize] as char);
        }
    }
    out
}

pub(crate) fn base64url_decode(input: &str) -> Option<Vec<u8>> {
    fn val(b: u8) -> Option<u32> {
        match b {
            b'A'..=b'Z' => Some((b - b'A') as u32),
            b'a'..=b'z' => Some((b - b'a' + 26) as u32),
            b'0'..=b'9' => Some((b - b'0' + 52) as u32),
            b'-' | b'+' => Some(62),
            b'_' | b'/' => Some(63),
            _ => None,
        }
    }
    let clean = input.trim().trim_end_matches('=');
    let bytes = clean.as_bytes();
    if bytes.len() % 4 == 1 {
        return None;
    }
    let mut out = Vec::with_capacity((bytes.len() * 3) / 4);
    let mut i = 0;
    while i + 4 <= bytes.len() {
        let n = (val(bytes[i])? << 18)
            | (val(bytes[i + 1])? << 12)
            | (val(bytes[i + 2])? << 6)
            | val(bytes[i + 3])?;
        out.push((n >> 16) as u8);
        out.push((n >> 8) as u8);
        out.push(n as u8);
        i += 4;
    }
    match bytes.len() - i {
        2 => {
            let n = (val(bytes[i])? << 18) | (val(bytes[i + 1])? << 12);
            out.push((n >> 16) as u8);
        }
        3 => {
            let n = (val(bytes[i])? << 18) | (val(bytes[i + 1])? << 12) | (val(bytes[i + 2])? << 6);
            out.push((n >> 16) as u8);
            out.push((n >> 8) as u8);
        }
        _ => {}
    }
    Some(out)
}

fn generate_csprng_token(byte_len: usize) -> String {
    let mut entropy = vec![0u8; byte_len.max(16)];
    if !csprng_fill(&mut entropy) {
        let nanos = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .map(|d| d.as_nanos())
            .unwrap_or(0);
        let fallback = sha256_bytes(&nanos.to_le_bytes());
        for (i, dst) in entropy.iter_mut().enumerate() {
            *dst = fallback[i % fallback.len()];
        }
    }
    base64url_encode(&entropy)
}

fn generate_pkce_verifier() -> String {
    generate_csprng_token(32)
}

fn url_encode(s: &str) -> String {
    let mut out = String::with_capacity(s.len() + 16);
    for b in s.bytes() {
        match b {
            b'A'..=b'Z' | b'a'..=b'z' | b'0'..=b'9' | b'-' | b'_' | b'.' | b'~' => {
                out.push(b as char);
            }
            _ => {
                out.push_str(&format!("%{b:02X}"));
            }
        }
    }
    out
}

fn parse_query_param(query: &str, key: &str) -> Option<String> {
    let q = query.split('?').nth(1).unwrap_or(query);
    for pair in q.split('&') {
        let (k, v) = pair.split_once('=')?;
        if k == key {
            return Some(v.to_string());
        }
    }
    None
}

#[cfg(windows)]
fn https_request(
    method: &str,
    host: &str,
    path_and_query: &str,
    headers: &str,
    body: &[u8],
) -> Result<(u32, String), String> {
    use std::ffi::c_void;
    use windows::core::{w, PCWSTR};
    use windows::Win32::Networking::WinHttp::{
        WinHttpCloseHandle, WinHttpConnect, WinHttpOpen, WinHttpOpenRequest,
        WinHttpQueryDataAvailable, WinHttpQueryHeaders, WinHttpReadData, WinHttpReceiveResponse,
        WinHttpSendRequest, WinHttpSetTimeouts, WINHTTP_ACCESS_TYPE_DEFAULT_PROXY,
        WINHTTP_FLAG_SECURE, WINHTTP_QUERY_FLAG_NUMBER, WINHTTP_QUERY_STATUS_CODE,
    };

    fn to_wide(s: &str) -> Vec<u16> {
        s.encode_utf16().chain(std::iter::once(0)).collect()
    }

    unsafe {
        let sess = WinHttpOpen(
            w!("Rustamic/1.7"),
            WINHTTP_ACCESS_TYPE_DEFAULT_PROXY,
            PCWSTR::null(),
            PCWSTR::null(),
            0,
        );
        if sess.is_null() {
            return Err("WinHttpOpen failed".to_string());
        }
        let _ = WinHttpSetTimeouts(sess, 4000, 4000, 5000, 5000);
        let wide_host = to_wide(host);
        let conn = WinHttpConnect(sess, PCWSTR(wide_host.as_ptr()), 443, 0);
        if conn.is_null() {
            let _ = WinHttpCloseHandle(sess);
            return Err("WinHttpConnect failed".to_string());
        }
        let wide_method = to_wide(method);
        let wide_path = to_wide(path_and_query);
        let req = WinHttpOpenRequest(
            conn,
            PCWSTR(wide_method.as_ptr()),
            PCWSTR(wide_path.as_ptr()),
            PCWSTR::null(),
            PCWSTR::null(),
            std::ptr::null(),
            WINHTTP_FLAG_SECURE,
        );
        if req.is_null() {
            let _ = WinHttpCloseHandle(conn);
            let _ = WinHttpCloseHandle(sess);
            return Err("WinHttpOpenRequest failed".to_string());
        }
        let headers_wide: Vec<u16> = headers.encode_utf16().collect();
        let headers_opt = if headers_wide.is_empty() {
            None
        } else {
            Some(headers_wide.as_slice())
        };
        let (opt_ptr, opt_len) = if body.is_empty() {
            (None, 0u32)
        } else {
            (Some(body.as_ptr() as *const c_void), body.len() as u32)
        };
        let sent = WinHttpSendRequest(req, headers_opt, opt_ptr, opt_len, opt_len, 0).is_ok()
            && WinHttpReceiveResponse(req, std::ptr::null_mut()).is_ok();
        if !sent {
            let _ = WinHttpCloseHandle(req);
            let _ = WinHttpCloseHandle(conn);
            let _ = WinHttpCloseHandle(sess);
            return Err("WinHttpSendRequest failed".to_string());
        }

        let mut status: u32 = 0;
        let mut status_len: u32 = std::mem::size_of::<u32>() as u32;
        let _ = WinHttpQueryHeaders(
            req,
            WINHTTP_QUERY_STATUS_CODE | WINHTTP_QUERY_FLAG_NUMBER,
            PCWSTR::null(),
            Some(&mut status as *mut u32 as *mut _),
            &mut status_len,
            std::ptr::null_mut(),
        );

        let mut out = Vec::with_capacity(2048);
        let mut buf = [0u8; 8192];
        loop {
            let mut avail = 0u32;
            if WinHttpQueryDataAvailable(req, &mut avail).is_err() || avail == 0 {
                break;
            }
            let to_read = (avail as usize).min(buf.len()) as u32;
            let mut read = 0u32;
            if WinHttpReadData(req, buf.as_mut_ptr() as *mut c_void, to_read, &mut read).is_err()
                || read == 0
            {
                break;
            }
            out.extend_from_slice(&buf[..read as usize]);
            if out.len() > 512 * 1024 {
                break;
            }
        }
        let _ = WinHttpCloseHandle(req);
        let _ = WinHttpCloseHandle(conn);
        let _ = WinHttpCloseHandle(sess);
        Ok((status, String::from_utf8_lossy(&out).to_string()))
    }
}

#[cfg(not(windows))]
fn https_request(
    method: &str,
    host: &str,
    path_and_query: &str,
    headers: &str,
    body: &[u8],
) -> Result<(u32, String), String> {
    let url = format!("https://{host}{path_and_query}");
    let mut cmd = std::process::Command::new("curl");
    cmd.args(["-sS", "--max-time", "5", "-X", method, "-w", "\n%{http_code}"]);
    for line in headers.lines() {
        let trimmed = line.trim();
        if !trimmed.is_empty() {
            cmd.args(["-H", trimmed]);
        }
    }
    if !body.is_empty() {
        cmd.args(["--data-binary", &String::from_utf8_lossy(body)]);
    }
    cmd.arg(&url);
    let output = cmd.output().map_err(|e| e.to_string())?;
    let text = String::from_utf8_lossy(&output.stdout);
    let (resp_body, code_str) = text.rsplit_once('\n').unwrap_or(("", text.trim()));
    let status = code_str.trim().parse::<u32>().unwrap_or(0);
    Ok((status, resp_body.to_string()))
}

fn open_browser_url(url: &str) {
    #[cfg(windows)]
    {
        use windows::core::PCWSTR;
        use windows::Win32::UI::Shell::ShellExecuteW;
        use windows::Win32::UI::WindowsAndMessaging::SW_SHOWNORMAL;
        let wide_op: Vec<u16> = "open\0".encode_utf16().collect();
        let wide_url: Vec<u16> = url.encode_utf16().chain(std::iter::once(0)).collect();
        unsafe {
            let _ = ShellExecuteW(
                None,
                PCWSTR(wide_op.as_ptr()),
                PCWSTR(wide_url.as_ptr()),
                PCWSTR::null(),
                PCWSTR::null(),
                SW_SHOWNORMAL,
            );
        }
    }
    #[cfg(target_os = "macos")]
    {
        let _ = std::process::Command::new("open").arg(url).spawn();
    }
    #[cfg(all(not(windows), not(target_os = "macos")))]
    {
        let _ = std::process::Command::new("xdg-open").arg(url).spawn();
    }
}

pub fn start_oauth_login(
    client_id: String,
    on_done: Box<dyn FnOnce(Result<(), String>) + Send>,
) {
    let cid = client_id.trim().to_string();
    if cid.is_empty() {
        on_done(Err("Missing Spotify Client ID".to_string()));
        return;
    }
    let _ = std::thread::Builder::new()
        .name("spotify-oauth".to_string())
        .stack_size(512 * 1024)
        .spawn(move || {
            let res = (|| -> Result<(), String> {
                let listener = TcpListener::bind(REDIRECT_BIND).map_err(|e| e.to_string())?;
                let _ = listener.set_nonblocking(true);

                let verifier = generate_pkce_verifier();
                let challenge = base64url_encode(&sha256_bytes(verifier.as_bytes()));
                // Independent CSRF state nonce (never derived from code_verifier / code_challenge)
                let state = generate_csprng_token(24);

                let auth_url = format!(
                    "https://accounts.spotify.com/authorize?client_id={}&response_type=code&redirect_uri={}&code_challenge_method=S256&code_challenge={}&state={}&scope={}",
                    url_encode(&cid),
                    url_encode(REDIRECT_URI),
                    url_encode(&challenge),
                    url_encode(&state),
                    url_encode(SCOPES),
                );
                open_browser_url(&auth_url);

                let deadline = Instant::now() + Duration::from_secs(90);
                let mut code_opt: Option<String> = None;
                while Instant::now() < deadline {
                    match listener.accept() {
                        Ok((mut stream, _)) => {
                            let _ = stream.set_read_timeout(Some(Duration::from_secs(2)));
                            let mut buf = [0u8; 4096];
                            let n = stream.read(&mut buf).unwrap_or(0);
                            let req = String::from_utf8_lossy(&buf[..n]);
                            let first_line = req.lines().next().unwrap_or("");
                            let path = first_line.split_whitespace().nth(1).unwrap_or("");
                            let got_state = parse_query_param(path, "state");
                            let got_code = parse_query_param(path, "code");

                            let ok = got_state
                                .as_deref()
                                .is_some_and(|s| ct_eq(s.as_bytes(), state.as_bytes()))
                                && got_code.as_ref().is_some_and(|c| !c.is_empty());
                            let html = if ok {
                                "<html><body style='font-family:sans-serif;background:#111;color:#fff;text-align:center;padding-top:60px'><h2>Connected to Rustamic!</h2><p>You can close this tab and return to Rustamic.</p></body></html>"
                            } else {
                                "<html><body style='font-family:sans-serif;background:#111;color:#f87171;text-align:center;padding-top:60px'><h2>Spotify authorization failed</h2><p>Please try again from Rustamic Studio.</p></body></html>"
                            };
                            let resp = format!(
                                "HTTP/1.1 200 OK\r\nContent-Type: text/html; charset=utf-8\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{}",
                                html.len(),
                                html
                            );
                            let _ = stream.write_all(resp.as_bytes());
                            let _ = stream.flush();
                            if ok {
                                code_opt = got_code;
                                break;
                            }
                        }
                        Err(ref e) if e.kind() == std::io::ErrorKind::WouldBlock => {
                            std::thread::sleep(Duration::from_millis(80));
                        }
                        Err(e) => return Err(e.to_string()),
                    }
                }
                drop(listener);
                let code = code_opt.ok_or_else(|| "OAuth login timed out".to_string())?;

                let form = format!(
                    "client_id={}&grant_type=authorization_code&code={}&redirect_uri={}&code_verifier={}",
                    url_encode(&cid),
                    url_encode(&code),
                    url_encode(REDIRECT_URI),
                    url_encode(&verifier),
                );
                let (status, body) = https_request(
                    "POST",
                    "accounts.spotify.com",
                    "/api/token",
                    "Content-Type: application/x-www-form-urlencoded\r\n",
                    form.as_bytes(),
                )?;
                if !(200..300).contains(&status) {
                    return Err(format!("Token exchange failed ({status})"));
                }
                let parsed: TokenResponse =
                    serde_json::from_str(&body).map_err(|e| e.to_string())?;
                let mut tok = SpotifyToken {
                    access_token: parsed.access_token,
                    refresh_token: parsed.refresh_token.unwrap_or_default(),
                    expires_at_unix: now_unix() + parsed.expires_in,
                    api_verified: false,
                };
                if tok.refresh_token.is_empty() {
                    return Err("Missing refresh_token".to_string());
                }
                if let Err(err) = verify_api_access(&tok.access_token) {
                    disconnect();
                    return Err(err);
                }
                tok.api_verified = true;
                save_token(&tok)
            })();
            on_done(res);
        });
}

pub fn ensure_access_token(client_id: &str) -> Option<String> {
    let cid = client_id.trim();
    if cid.is_empty() {
        return None;
    }
    let tok = load_token()?;
    if !tok.access_token.is_empty() && now_unix() + 60 < tok.expires_at_unix {
        return Some(tok.access_token);
    }
    if tok.refresh_token.trim().is_empty() {
        return None;
    }
    let form = format!(
        "client_id={}&grant_type=refresh_token&refresh_token={}",
        url_encode(cid),
        url_encode(&tok.refresh_token),
    );
    let (status, body) = https_request(
        "POST",
        "accounts.spotify.com",
        "/api/token",
        "Content-Type: application/x-www-form-urlencoded\r\n",
        form.as_bytes(),
    )
    .ok()?;
    if !(200..300).contains(&status) {
        return None;
    }
    let parsed: TokenResponse = serde_json::from_str(&body).ok()?;
    let updated = SpotifyToken {
        access_token: parsed.access_token.clone(),
        refresh_token: parsed.refresh_token.unwrap_or(tok.refresh_token),
        expires_at_unix: now_unix() + parsed.expires_in,
        api_verified: tok.api_verified,
    };
    let _ = save_token(&updated);
    Some(updated.access_token)
}

fn normalize_spotify_uri(id_or_uri: &str) -> String {
    let trimmed = id_or_uri.trim();
    if trimmed.is_empty() || trimmed.starts_with("spotify:") {
        trimmed.to_string()
    } else {
        format!("spotify:track:{trimmed}")
    }
}

pub fn fetch_current_track_liked(client_id: &str) -> Option<(String, bool)> {
    let token = ensure_access_token(client_id)?;
    let auth_hdr = format!("Authorization: Bearer {token}\r\n");
    let (status, body) = https_request(
        "GET",
        "api.spotify.com",
        "/v1/me/player/currently-playing?additional_types=track,episode",
        &auth_hdr,
        &[],
    )
    .ok()?;
    if status != 200 || body.is_empty() {
        return None;
    }
    let val: serde_json::Value = serde_json::from_str(&body).ok()?;
    let item = val.get("item")?;
    let track_uri = item
        .get("uri")
        .and_then(|v| v.as_str())
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(ToString::to_string)
        .or_else(|| {
            item.get("id")
                .and_then(|v| v.as_str())
                .map(normalize_spotify_uri)
                .filter(|s| !s.is_empty())
        })?;
    let check_path = format!("/v1/me/library/contains?uris={}", url_encode(&track_uri));
    let (c_status, c_body) =
        https_request("GET", "api.spotify.com", &check_path, &auth_hdr, &[]).ok()?;
    if c_status != 200 {
        return None;
    }
    let flags: Vec<bool> = serde_json::from_str(&c_body).ok()?;
    let liked = *flags.first()?;
    Some((track_uri, liked))
}

pub fn set_track_liked(client_id: &str, track_id_or_uri: &str, liked: bool) -> bool {
    let Some(token) = ensure_access_token(client_id) else {
        return false;
    };
    let uri = normalize_spotify_uri(track_id_or_uri);
    if uri.is_empty() {
        return false;
    }
    let auth_hdr = format!("Authorization: Bearer {token}\r\n");
    let path = format!("/v1/me/library?uris={}", url_encode(&uri));
    let method = if liked { "PUT" } else { "DELETE" };
    https_request(method, "api.spotify.com", &path, &auth_hdr, &[])
        .map(|(st, _)| (200..300).contains(&st))
        .unwrap_or(false)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn pkce_s256_matches_rfc7636_appendix_b() {
        let verifier = "dBjftJeZ4CVP-mB92K27uhbUJU1p1r_wW1gFWFOEjXk";
        let challenge = base64url_encode(&sha256_bytes(verifier.as_bytes()));
        assert_eq!(challenge, "E9Melhoa2OwvFrEMTJguCHaoeK1t8URWbuGJSstw-cM");
    }

    #[test]
    fn pkce_verifier_uses_csprng_entropy() {
        let v1 = generate_pkce_verifier();
        let v2 = generate_pkce_verifier();
        assert_eq!(v1.len(), 43);
        assert_eq!(v2.len(), 43);
        assert_ne!(v1, v2);
        assert!(v1
            .chars()
            .all(|c| c.is_ascii_alphanumeric() || c == '-' || c == '_'));
    }

    #[test]
    fn callback_query_parser_extracts_code_and_state() {
        let req = "/callback?code=AQBx_test_123&state=abcDEF";
        assert_eq!(parse_query_param(req, "code").as_deref(), Some("AQBx_test_123"));
        assert_eq!(parse_query_param(req, "state").as_deref(), Some("abcDEF"));
        assert_eq!(parse_query_param(req, "missing"), None);
    }

    #[test]
    fn normalize_spotify_uri_handles_raw_id_and_full_uri() {
        assert_eq!(
            normalize_spotify_uri("4VqPOruhp5EdPBeR92t6lQ"),
            "spotify:track:4VqPOruhp5EdPBeR92t6lQ"
        );
        assert_eq!(
            normalize_spotify_uri("  spotify:episode:7a3LWj5xSFhFRYmztS8wgK  "),
            "spotify:episode:7a3LWj5xSFhFRYmztS8wgK"
        );
        assert_eq!(normalize_spotify_uri("   "), "");
    }

    #[test]
    fn dpapi_spotify_token_roundtrip_and_legacy_migration() {
        let tmp_dir = std::env::temp_dir().join(format!(
            "rustamic_dpapi_tok_test_{}",
            std::process::id()
        ));
        let _ = fs::create_dir_all(&tmp_dir);
        let path = tmp_dir.join("spotify_token.json");
        let tok = SpotifyToken {
            access_token: "acc_tok_secret_123".to_string(),
            refresh_token: "ref_tok_secret_456".to_string(),
            expires_at_unix: 4_000_000_000,
            api_verified: true,
        };
        save_token_to(&path, &tok).unwrap();
        let disk_raw = fs::read_to_string(&path).unwrap();
        #[cfg(target_os = "windows")]
        {
            assert!(disk_raw.contains("\"dpapi\""));
            assert!(!disk_raw.contains("acc_tok_secret_123"));
            assert!(!disk_raw.contains("ref_tok_secret_456"));
        }
        let loaded = load_token_from(&path).unwrap();
        assert_eq!(loaded, tok);

        // Legacy plaintext JSON migrates seamlessly to DPAPI on load
        let legacy = serde_json::to_string(&tok).unwrap();
        fs::write(&path, legacy).unwrap();
        let migrated = load_token_from(&path).unwrap();
        assert_eq!(migrated, tok);
        #[cfg(target_os = "windows")]
        {
            let after_raw = fs::read_to_string(&path).unwrap();
            assert!(after_raw.contains("\"dpapi\""));
        }
        let _ = fs::remove_dir_all(&tmp_dir);
    }
}
