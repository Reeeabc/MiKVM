//! On-demand manual GitHub Release update checker via dynamically loaded `winhttp.dll`.
//! Never makes background network requests; only runs when the user explicitly clicks
//! "检查更新" in the Settings dialog.

use crate::config::{exe_dir, from_wide, is_dir_writable, to_wide};
use crate::sys_dll::SystemDll;
use std::ffi::c_void;
use std::fmt::Write as _;
use std::fs;
use std::os::windows::process::CommandExt;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::ptr;
use std::sync::OnceLock;
use std::time::{SystemTime, UNIX_EPOCH};
use windows_sys::Win32::Foundation::{GetLastError, BOOL, ERROR_INSUFFICIENT_BUFFER};
use windows_sys::Win32::System::Threading::CREATE_NO_WINDOW;

pub const CURRENT_VERSION: &str = env!("CARGO_PKG_VERSION");
const GITHUB_WEB_HOST: &str = "github.com";
const GITHUB_WEB_LATEST_PATH: &str = "/Reeeabc/MiKVM/releases/latest";
const GITHUB_WEB_ATOM_PATH: &str = "/Reeeabc/MiKVM/releases.atom";
const GITHUB_API_HOST: &str = "api.github.com";
const GITHUB_API_LATEST_PATH: &str = "/repos/Reeeabc/MiKVM/releases/latest";
const FALLBACK_RELEASE_URL: &str = "https://github.com/Reeeabc/MiKVM/releases/latest";
const LITE_ASSET_NAME: &str = "MiKVM-windows-x64-lite.zip";
const SUMS_ASSET_NAME: &str = "SHA256SUMS.txt";

const WINHTTP_ACCESS_TYPE_DEFAULT_PROXY: u32 = 0;
const WINHTTP_ACCESS_TYPE_AUTOMATIC_PROXY: u32 = 4;
const INTERNET_DEFAULT_HTTPS_PORT: u16 = 443;
const WINHTTP_FLAG_SECURE: u32 = 0x0080_0000;
const WINHTTP_OPTION_DISABLE_FEATURE: u32 = 63;
const WINHTTP_DISABLE_REDIRECTS: u32 = 0x0000_0002;
const WINHTTP_QUERY_STATUS_CODE: u32 = 19;
const WINHTTP_QUERY_LOCATION: u32 = 33;
const WINHTTP_QUERY_FLAG_NUMBER: u32 = 0x2000_0000;
const MAX_RESPONSE_BYTES: usize = 96 * 1024;
const MAX_SUMS_BYTES: usize = 16 * 1024;
const MAX_LITE_ZIP_BYTES: usize = 8 * 1024 * 1024;
const MIN_STAGED_EXE_BYTES: u64 = 100 * 1024;
const MAX_NOTES_CHARS: usize = 520;
const MAX_NOTES_LINES: usize = 12;

type HInternet = *mut c_void;

type FnWinHttpOpen =
    unsafe extern "system" fn(*const u16, u32, *const u16, *const u16, u32) -> HInternet;
type FnWinHttpSetTimeouts = unsafe extern "system" fn(HInternet, i32, i32, i32, i32) -> BOOL;
type FnWinHttpSetOption = unsafe extern "system" fn(HInternet, u32, *const c_void, u32) -> BOOL;
type FnWinHttpConnect = unsafe extern "system" fn(HInternet, *const u16, u16, u32) -> HInternet;
type FnWinHttpOpenRequest = unsafe extern "system" fn(
    HInternet,
    *const u16,
    *const u16,
    *const u16,
    *const u16,
    *const *const u16,
    u32,
) -> HInternet;
type FnWinHttpSendRequest =
    unsafe extern "system" fn(HInternet, *const u16, u32, *mut c_void, u32, u32, usize) -> BOOL;
type FnWinHttpReceiveResponse = unsafe extern "system" fn(HInternet, *mut c_void) -> BOOL;
type FnWinHttpQueryHeaders = unsafe extern "system" fn(
    HInternet,
    u32,
    *const u16,
    *mut c_void,
    *mut u32,
    *mut u32,
) -> BOOL;
type FnWinHttpQueryDataAvailable = unsafe extern "system" fn(HInternet, *mut u32) -> BOOL;
type FnWinHttpReadData = unsafe extern "system" fn(HInternet, *mut c_void, u32, *mut u32) -> BOOL;
type FnWinHttpCloseHandle = unsafe extern "system" fn(HInternet) -> BOOL;

struct WinHttpApi {
    open: FnWinHttpOpen,
    set_timeouts: FnWinHttpSetTimeouts,
    set_option: FnWinHttpSetOption,
    connect: FnWinHttpConnect,
    open_request: FnWinHttpOpenRequest,
    send_request: FnWinHttpSendRequest,
    receive_response: FnWinHttpReceiveResponse,
    query_headers: FnWinHttpQueryHeaders,
    query_data_available: FnWinHttpQueryDataAvailable,
    read_data: FnWinHttpReadData,
    close_handle: FnWinHttpCloseHandle,
}

static WINHTTP: OnceLock<Option<WinHttpApi>> = OnceLock::new();

fn load_winhttp() -> Option<&'static WinHttpApi> {
    WINHTTP
        .get_or_init(|| unsafe {
            let dll = SystemDll::load("winhttp.dll")?;
            macro_rules! sym {
                ($name:literal, $ty:ty) => {
                    std::mem::transmute::<*const c_void, $ty>(
                        dll.symbol(concat!($name, "\0").as_bytes())?,
                    )
                };
            }
            let api = WinHttpApi {
                open: sym!("WinHttpOpen", FnWinHttpOpen),
                set_timeouts: sym!("WinHttpSetTimeouts", FnWinHttpSetTimeouts),
                set_option: sym!("WinHttpSetOption", FnWinHttpSetOption),
                connect: sym!("WinHttpConnect", FnWinHttpConnect),
                open_request: sym!("WinHttpOpenRequest", FnWinHttpOpenRequest),
                send_request: sym!("WinHttpSendRequest", FnWinHttpSendRequest),
                receive_response: sym!("WinHttpReceiveResponse", FnWinHttpReceiveResponse),
                query_headers: sym!("WinHttpQueryHeaders", FnWinHttpQueryHeaders),
                query_data_available: sym!(
                    "WinHttpQueryDataAvailable",
                    FnWinHttpQueryDataAvailable
                ),
                read_data: sym!("WinHttpReadData", FnWinHttpReadData),
                close_handle: sym!("WinHttpCloseHandle", FnWinHttpCloseHandle),
            };
            dll.leak();
            Some(api)
        })
        .as_ref()
}

struct HttpHandle<'a> {
    api: &'a WinHttpApi,
    raw: HInternet,
}

impl Drop for HttpHandle<'_> {
    fn drop(&mut self) {
        if !self.raw.is_null() {
            unsafe {
                (self.api.close_handle)(self.raw);
            }
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum UpdateCheckResult {
    UpToDate {
        latest: String,
    },
    UpdateAvailable {
        latest: String,
        url: String,
        notes: Option<String>,
    },
    Error(String),
}

fn parse_semver(tag: &str) -> Option<(u32, u32, u32)> {
    let clean = tag.trim().trim_start_matches(['v', 'V']);
    let core = clean.split(['-', '+']).next()?;
    let mut parts = core.split('.');
    let major = parts.next()?.parse::<u32>().ok()?;
    let minor = match parts.next() {
        Some(s) => s.parse::<u32>().ok()?,
        None => 0,
    };
    let patch = match parts.next() {
        Some(s) => s.parse::<u32>().ok()?,
        None => 0,
    };
    if parts.next().is_some() {
        return None;
    }
    Some((major, minor, patch))
}

fn prerelease_part(tag: &str) -> Option<&str> {
    let clean = tag.trim().trim_start_matches(['v', 'V']);
    let without_build = clean.split('+').next().unwrap_or(clean);
    let (_, pre) = without_build.split_once('-')?;
    if pre.is_empty() { None } else { Some(pre) }
}

fn compare_prerelease(a: Option<&str>, b: Option<&str>) -> std::cmp::Ordering {
    use std::cmp::Ordering;
    match (a, b) {
        (None, None) => Ordering::Equal,
        (None, Some(_)) => Ordering::Greater, // stable > prerelease
        (Some(_), None) => Ordering::Less,
        (Some(pa), Some(pb)) => {
            let mut ia = pa.split('.');
            let mut ib = pb.split('.');
            loop {
                match (ia.next(), ib.next()) {
                    (Some(sa), Some(sb)) => {
                        let ord = match (sa.parse::<u64>(), sb.parse::<u64>()) {
                            (Ok(na), Ok(nb)) => na.cmp(&nb),
                            (Ok(_), Err(_)) => Ordering::Less,
                            (Err(_), Ok(_)) => Ordering::Greater,
                            (Err(_), Err(_)) => sa.cmp(sb),
                        };
                        if ord != Ordering::Equal {
                            return ord;
                        }
                    }
                    (None, None) => return Ordering::Equal,
                    (None, Some(_)) => return Ordering::Less,
                    (Some(_), None) => return Ordering::Greater,
                }
            }
        }
    }
}

fn is_newer_version(current: &str, latest: &str) -> bool {
    match (parse_semver(current), parse_semver(latest)) {
        (Some(c), Some(l)) => {
            if l != c {
                l > c
            } else {
                compare_prerelease(prerelease_part(latest), prerelease_part(current))
                    == std::cmp::Ordering::Greater
            }
        }
        _ => false,
    }
}

/// Minimal zero-dependency JSON string field extractor (sufficient for GitHub Release API).
/// Tracks JSON string boundaries and decodes `\uXXXX` Unicode escapes cleanly.
fn extract_json_string(json: &str, key: &str) -> Option<String> {
    let bytes = json.as_bytes();
    let mut i = 0usize;
    while i < bytes.len() {
        if bytes[i] != b'"' {
            i += 1;
            continue;
        }
        let (parsed_str, next_i) = parse_json_quoted_string(json, i)?;
        i = next_i;
        let mut j = i;
        while j < bytes.len() && bytes[j].is_ascii_whitespace() {
            j += 1;
        }
        if j < bytes.len() && bytes[j] == b':' {
            j += 1;
            while j < bytes.len() && bytes[j].is_ascii_whitespace() {
                j += 1;
            }
            if parsed_str == key && j < bytes.len() && bytes[j] == b'"' {
                let (val, _) = parse_json_quoted_string(json, j)?;
                return Some(val);
            }
        }
    }
    None
}

fn parse_json_quoted_string(s: &str, start_quote: usize) -> Option<(String, usize)> {
    let mut out = String::new();
    let mut chars = s[start_quote + 1..].char_indices();
    while let Some((off, ch)) = chars.next() {
        match ch {
            '"' => return Some((out, start_quote + 1 + off + 1)),
            '\\' => {
                let (_, esc) = chars.next()?;
                match esc {
                    '"' => out.push('"'),
                    '\\' => out.push('\\'),
                    '/' => out.push('/'),
                    'n' => out.push('\n'),
                    'r' => out.push('\r'),
                    't' => out.push('\t'),
                    'u' => {
                        let mut hex = String::with_capacity(4);
                        for _ in 0..4 {
                            hex.push(chars.next()?.1);
                        }
                        if let Ok(code) = u32::from_str_radix(&hex, 16) {
                            if (0xD800..=0xDBFF).contains(&code) {
                                // UTF-16 high surrogate: look ahead for `\uXXXX` low surrogate
                                let mut peek = chars.clone();
                                if matches!(peek.next(), Some((_, '\\')))
                                    && matches!(peek.next(), Some((_, 'u')))
                                {
                                    let mut hex2 = String::with_capacity(4);
                                    for _ in 0..4 {
                                        if let Some((_, ch2)) = peek.next() {
                                            hex2.push(ch2);
                                        }
                                    }
                                    if hex2.len() == 4 {
                                        if let Ok(low) = u32::from_str_radix(&hex2, 16) {
                                            if (0xDC00..=0xDFFF).contains(&low) {
                                                let scalar = 0x10000
                                                    + ((code - 0xD800) << 10)
                                                    + (low - 0xDC00);
                                                if let Some(c) = char::from_u32(scalar) {
                                                    out.push(c);
                                                    chars = peek;
                                                }
                                            }
                                        }
                                    }
                                }
                            } else if let Some(c) = char::from_u32(code) {
                                out.push(c);
                            }
                        }
                    }
                    other => out.push(other),
                }
            }
            other => out.push(other),
        }
    }
    None
}

fn is_valid_ascii_host(host: &str) -> bool {
    if host.is_empty() || host.starts_with('.') || host.ends_with('.') || host.contains("..") {
        return false;
    }
    host.bytes()
        .all(|b| b.is_ascii_alphanumeric() || b == b'-' || b == b'.')
}

fn is_trusted_github_host(host: &str) -> bool {
    let h = host.trim().to_ascii_lowercase();
    h == "github.com"
        || h == "api.github.com"
        || h.ends_with(".github.com")
        || h.ends_with(".githubusercontent.com")
}

fn parse_https_redirect(location: &str, current_host: &str) -> Option<(String, String)> {
    let trimmed = location.trim();
    if trimmed
        .as_bytes()
        .get(..8)
        .is_some_and(|prefix| prefix.eq_ignore_ascii_case(b"https://"))
    {
        let rest = &trimmed[8..];
        let (host_port, tail) = match rest.find(['/', '?', '#']) {
            Some(idx) => (&rest[..idx], &rest[idx..]),
            None => (rest, "/"),
        };
        // Reject userinfo, non-default ports, backslashes, whitespace, or any non-hostname chars
        if !is_valid_ascii_host(host_port) || !is_trusted_github_host(host_port) {
            return None;
        }
        let path = if tail.starts_with('/') {
            tail.to_string()
        } else {
            format!("/{}", tail)
        };
        Some((host_port.to_ascii_lowercase(), path))
    } else if trimmed.starts_with('/')
        && !trimmed.starts_with("//")
        && !trimmed.starts_with("/\\")
        && is_valid_ascii_host(current_host)
        && is_trusted_github_host(current_host)
    {
        Some((current_host.to_ascii_lowercase(), trimmed.to_string()))
    } else {
        None
    }
}

fn extract_tag_from_redirect_url(location: &str) -> Option<(String, String)> {
    let trimmed = location.trim();
    let idx = trimmed.find("/releases/tag/")?;
    let after = &trimmed[idx + "/releases/tag/".len()..];
    let tag = after.split(['/', '?', '#']).next()?.trim();
    if tag.is_empty() || parse_semver(tag).is_none() {
        return None;
    }
    let url = if trimmed.starts_with("https://github.com/") {
        trimmed.to_string()
    } else if trimmed.starts_with('/') {
        format!("https://github.com{}", trimmed)
    } else {
        FALLBACK_RELEASE_URL.to_string()
    };
    Some((tag.to_string(), url))
}

unsafe fn open_winhttp_session_with_timeout(
    api: &'static WinHttpApi,
    recv_timeout_ms: i32,
) -> Result<HttpHandle<'static>, String> {
    let ua = to_wide(&format!("MiKVM/{}", CURRENT_VERSION));
    let mut raw_sess = (api.open)(
        ua.as_ptr(),
        WINHTTP_ACCESS_TYPE_AUTOMATIC_PROXY,
        ptr::null(),
        ptr::null(),
        0,
    );
    if raw_sess.is_null() {
        raw_sess = (api.open)(
            ua.as_ptr(),
            WINHTTP_ACCESS_TYPE_DEFAULT_PROXY,
            ptr::null(),
            ptr::null(),
            0,
        );
    }
    if raw_sess.is_null() {
        return Err("初始化网络会话失败".to_string());
    }
    let session = HttpHandle { api, raw: raw_sess };
    let _ = (api.set_timeouts)(session.raw, 4000, 5000, 5000, recv_timeout_ms);
    Ok(session)
}

unsafe fn open_winhttp_session(api: &'static WinHttpApi) -> Result<HttpHandle<'static>, String> {
    open_winhttp_session_with_timeout(api, 6000)
}

unsafe fn query_status_code(api: &'static WinHttpApi, req: HInternet) -> Result<u32, String> {
    let mut status: u32 = 0;
    let mut status_len = std::mem::size_of::<u32>() as u32;
    if (api.query_headers)(
        req,
        WINHTTP_QUERY_STATUS_CODE | WINHTTP_QUERY_FLAG_NUMBER,
        ptr::null(),
        &mut status as *mut u32 as *mut c_void,
        &mut status_len,
        ptr::null_mut(),
    ) == 0
    {
        return Err("无法读取 GitHub HTTP 状态码".to_string());
    }
    Ok(status)
}

unsafe fn query_location_header(api: &'static WinHttpApi, req: HInternet) -> Option<String> {
    const MAX_LOCATION_BYTES: u32 = 16 * 1024;
    let mut loc_buf = vec![0u16; 1024];
    let mut loc_bytes = (loc_buf.len() * 2) as u32;
    if (api.query_headers)(
        req,
        WINHTTP_QUERY_LOCATION,
        ptr::null(),
        loc_buf.as_mut_ptr() as *mut c_void,
        &mut loc_bytes,
        ptr::null_mut(),
    ) == 0
    {
        if GetLastError() != ERROR_INSUFFICIENT_BUFFER
            || loc_bytes == 0
            || loc_bytes > MAX_LOCATION_BYTES
        {
            return None;
        }
        let needed_u16 = (loc_bytes as usize).div_ceil(2);
        loc_buf.resize(needed_u16, 0);
        loc_bytes = (loc_buf.len() * 2) as u32;
        if (api.query_headers)(
            req,
            WINHTTP_QUERY_LOCATION,
            ptr::null(),
            loc_buf.as_mut_ptr() as *mut c_void,
            &mut loc_bytes,
            ptr::null_mut(),
        ) == 0
        {
            return None;
        }
    }
    let len_u16 = (loc_bytes as usize / 2).min(loc_buf.len());
    Some(from_wide(&loc_buf[..len_u16]))
}

unsafe fn open_and_send_https<'a>(
    api: &'static WinHttpApi,
    session: &'a HttpHandle<'static>,
    verb: &str,
    host: &str,
    path: &str,
    accept: Option<&str>,
) -> Result<(HttpHandle<'static>, HttpHandle<'static>, u32), String> {
    let host_w = to_wide(host);
    let raw_conn = (api.connect)(session.raw, host_w.as_ptr(), INTERNET_DEFAULT_HTTPS_PORT, 0);
    if raw_conn.is_null() {
        return Err("连接 GitHub 失败".to_string());
    }
    let conn = HttpHandle { api, raw: raw_conn };

    let verb_w = to_wide(verb);
    let path_w = to_wide(path);
    let raw_req = (api.open_request)(
        conn.raw,
        verb_w.as_ptr(),
        path_w.as_ptr(),
        ptr::null(),
        ptr::null(),
        ptr::null(),
        WINHTTP_FLAG_SECURE,
    );
    if raw_req.is_null() {
        return Err("创建请求失败".to_string());
    }
    let req = HttpHandle { api, raw: raw_req };

    // Always disable automatic redirects so every hop is checked against HTTPS + trusted GitHub hosts.
    let disable = WINHTTP_DISABLE_REDIRECTS;
    if (api.set_option)(
        req.raw,
        WINHTTP_OPTION_DISABLE_FEATURE,
        &disable as *const u32 as *const c_void,
        std::mem::size_of::<u32>() as u32,
    ) == 0
    {
        return Err("无法启用安全重定向校验".to_string());
    }

    let hdrs_w = accept.map(|a| to_wide(&format!("Accept: {}\r\n", a)));
    let (hdr_ptr, hdr_len) = match hdrs_w.as_ref() {
        Some(v) => (v.as_ptr(), (v.len() - 1) as u32),
        None => (ptr::null(), 0),
    };
    if (api.send_request)(req.raw, hdr_ptr, hdr_len, ptr::null_mut(), 0, 0, 0) == 0 {
        return Err("无法访问 GitHub（请检查网络或代理）".to_string());
    }
    if (api.receive_response)(req.raw, ptr::null_mut()) == 0 {
        return Err("读取 GitHub 响应超时".to_string());
    }
    let status = query_status_code(api, req.raw)?;
    Ok((conn, req, status))
}

/// Primary method: probe `https://github.com/Reeeabc/MiKVM/releases/latest` without following
/// redirects and extract the latest tag from the HTTP 302 `Location` header.
/// This bypasses `api.github.com` anonymous IP rate limits (60 req/hr) that often trigger HTTP 403
/// on shared proxy exit nodes.
fn fetch_latest_via_web_redirect() -> Result<(String, String), String> {
    let api = load_winhttp().ok_or_else(|| "无法加载系统 WinHTTP 组件".to_string())?;
    unsafe {
        let session = open_winhttp_session(api)?;
        let (_conn, req, status) = open_and_send_https(
            api,
            &session,
            "HEAD",
            GITHUB_WEB_HOST,
            GITHUB_WEB_LATEST_PATH,
            None,
        )?;
        if status != 301 && status != 302 && status != 307 && status != 308 {
            return Err(format!("GitHub 返回 HTTP {}", status));
        }
        let location = query_location_header(api, req.raw)
            .ok_or_else(|| "未获取到重定向地址".to_string())?;
        extract_tag_from_redirect_url(&location)
            .ok_or_else(|| "未能从发布页地址解析版本号".to_string())
    }
}

fn decode_xml_entities(s: &str) -> String {
    s.replace("&lt;", "<")
        .replace("&gt;", ">")
        .replace("&quot;", "\"")
        .replace("&#39;", "'")
        .replace("&apos;", "'")
        .replace("&nbsp;", " ")
        .replace("&amp;", "&")
}

fn format_notes_summary(raw_lines: &str) -> Option<String> {
    let mut lines: Vec<String> = Vec::new();
    let mut total_chars = 0usize;
    let mut truncated = false;

    for raw in raw_lines.lines() {
        let mut line = raw.trim().to_string();
        if line.is_empty() {
            continue;
        }
        // Stop before boilerplate download/changelog footer so the dialog stays crisp
        if line.contains("下载与升级说明") || line.starts_with("完整变更记录") || line.starts_with("**完整变更记录**") {
            break;
        }
        // Strip lightweight markdown markers for clean Win32 MessageBox display
        if let Some(rest) = line.strip_prefix("### ") {
            line = format!("【{}】", rest.trim());
        } else if let Some(rest) = line.strip_prefix("## ") {
            line = rest.trim().to_string();
        } else if let Some(rest) = line.strip_prefix("- ") {
            line = format!("• {}", rest.trim());
        } else if let Some(rest) = line.strip_prefix("* ") {
            line = format!("• {}", rest.trim());
        }
        line = line.replace("**", "").replace('`', "");
        let line = line.trim().to_string();
        if line.is_empty() {
            continue;
        }

        let len = line.chars().count();
        if lines.len() >= MAX_NOTES_LINES {
            truncated = true;
            break;
        }
        if total_chars + len > MAX_NOTES_CHARS {
            if lines.is_empty() {
                let clipped: String = line.chars().take(MAX_NOTES_CHARS).collect();
                lines.push(clipped);
            }
            truncated = true;
            break;
        }
        total_chars += len + 1;
        lines.push(line);
    }

    if lines.is_empty() {
        return None;
    }
    if truncated {
        lines.push("……（完整说明请查看 GitHub 发布页）".to_string());
    }
    Some(lines.join("\r\n"))
}

fn html_to_plain_lines(html: &str) -> String {
    let mut out = String::with_capacity(html.len());
    let mut chars = html.chars().peekable();
    while let Some(ch) = chars.next() {
        if ch == '<' {
            let mut tag = String::new();
            for tc in chars.by_ref() {
                if tc == '>' {
                    break;
                }
                tag.push(tc);
            }
            let lower = tag.trim().to_ascii_lowercase();
            let name = lower.split_whitespace().next().unwrap_or("");
            match name {
                "li" => out.push_str("\n• "),
                "h2" | "h3" | "p" | "br" | "br/" | "/p" | "/h2" | "/h3" | "/li" | "/ul" => {
                    out.push('\n');
                }
                _ => {}
            }
        } else {
            out.push(ch);
        }
    }
    decode_xml_entities(&out)
}

/// Extracts concise plain-text release notes for `target_tag` from GitHub's `releases.atom` feed
/// (served from `github.com` frontend, unaffected by `api.github.com` anonymous rate limits).
fn extract_notes_from_atom(atom_xml: &str, target_tag: &str) -> Option<String> {
    let needle_tag = format!("/releases/tag/{}", target_tag);
    let mut matched_entry: Option<&str> = None;

    let mut rest = atom_xml;
    while let Some(start) = rest.find("<entry>") {
        let after_start = &rest[start + "<entry>".len()..];
        let Some(end) = after_start.find("</entry>") else {
            break;
        };
        let entry = &after_start[..end];
        if entry.contains(&needle_tag) || entry.contains(&format!(">{}</title>", target_tag)) {
            matched_entry = Some(entry);
            break;
        }
        rest = &after_start[end + "</entry>".len()..];
    }

    let entry = matched_entry?;
    let c_start = entry.find("<content")?;
    let after_open = &entry[c_start..];
    let gt = after_open.find('>')?;
    let body_start = &after_open[gt + 1..];
    let c_end = body_start.find("</content>")?;
    let escaped_html = &body_start[..c_end];
    let html = decode_xml_entities(escaped_html);
    let plain = html_to_plain_lines(&html);
    format_notes_summary(&plain)
}

fn clean_markdown_notes(md: &str) -> Option<String> {
    format_notes_summary(md)
}

fn fetch_https_bytes(
    host: &str,
    path: &str,
    accept: Option<&str>,
    max_bytes: usize,
    recv_timeout_ms: i32,
) -> Result<Vec<u8>, String> {
    if !is_trusted_github_host(host) {
        return Err("拒绝访问非 GitHub 域名".to_string());
    }
    let api = load_winhttp().ok_or_else(|| "无法加载系统 WinHTTP 组件".to_string())?;
    unsafe {
        let session = open_winhttp_session_with_timeout(api, recv_timeout_ms)?;
        let mut cur_host = host.to_string();
        let mut cur_path = path.to_string();
        let mut cur_accept = accept;

        let (_conn, req) = {
            let mut hops = 0u8;
            loop {
                let (conn, req, status) = open_and_send_https(
                    api,
                    &session,
                    "GET",
                    &cur_host,
                    &cur_path,
                    cur_accept,
                )?;
                if matches!(status, 301 | 302 | 303 | 307 | 308) {
                    hops += 1;
                    if hops > 5 {
                        return Err("GitHub 重定向次数过多".to_string());
                    }
                    let loc = query_location_header(api, req.raw)
                        .ok_or_else(|| "重定向缺少 Location 头".to_string())?;
                    let (next_host, next_path) = parse_https_redirect(&loc, &cur_host)
                        .ok_or_else(|| "拒绝不受信任的非 HTTPS/非 GitHub 重定向目标".to_string())?;
                    cur_host = next_host;
                    cur_path = next_path;
                    cur_accept = None;
                    continue;
                }
                if status != 200 {
                    return Err(format!("GitHub 返回 HTTP {}", status));
                }
                break (conn, req);
            }
        };

        let mut body = Vec::new();
        loop {
            let mut avail: u32 = 0;
            if (api.query_data_available)(req.raw, &mut avail) == 0 {
                return Err("下载中断，无法查询剩余数据".to_string());
            }
            if avail == 0 {
                break;
            }
            let remaining = max_bytes.saturating_sub(body.len());
            if remaining == 0 {
                return Err("下载文件体积超出预期上限".to_string());
            }
            let to_read = (avail as usize).min(remaining).min(16384);
            let mut chunk = vec![0u8; to_read];
            let mut read: u32 = 0;
            if (api.read_data)(
                req.raw,
                chunk.as_mut_ptr() as *mut c_void,
                to_read as u32,
                &mut read,
            ) == 0
            {
                return Err("下载中断，读取响应数据失败".to_string());
            }
            if read == 0 {
                break;
            }
            body.extend_from_slice(&chunk[..read as usize]);
        }
        Ok(body)
    }
}

fn fetch_https_get(host: &str, path: &str, accept: Option<&str>) -> Result<String, String> {
    let bytes = fetch_https_bytes(host, path, accept, MAX_RESPONSE_BYTES, 6000)?;
    Ok(String::from_utf8_lossy(&bytes).into_owned())
}

fn fetch_release_notes_via_atom(tag: &str) -> Option<String> {
    match fetch_https_get(GITHUB_WEB_HOST, GITHUB_WEB_ATOM_PATH, Some("application/atom+xml")) {
        Ok(xml) => extract_notes_from_atom(&xml, tag),
        Err(e) => {
            diag_log!("UPD", "atom notes fetch skipped: {}", e);
            None
        }
    }
}

pub fn check_latest_release() -> UpdateCheckResult {
    let mut preloaded_notes: Option<String> = None;
    let resolved = match fetch_latest_via_web_redirect() {
        Ok(pair) => Ok(pair),
        Err(web_err) => {
            diag_log!("UPD", "web redirect probe failed ({}), trying API fallback", web_err);
            fetch_https_get(
                GITHUB_API_HOST,
                GITHUB_API_LATEST_PATH,
                Some("application/vnd.github+json"),
            )
            .and_then(|body| {
                let tag = extract_json_string(&body, "tag_name")
                    .ok_or_else(|| "解析版本信息失败".to_string())?;
                let url = extract_json_string(&body, "html_url")
                    .filter(|u| u.starts_with("https://github.com/"))
                    .unwrap_or_else(|| FALLBACK_RELEASE_URL.to_string());
                if let Some(md) = extract_json_string(&body, "body") {
                    preloaded_notes = clean_markdown_notes(&md);
                }
                Ok((tag, url))
            })
        }
    };

    let (tag, url) = match resolved {
        Ok(pair) => pair,
        Err(e) => {
            diag_log!("UPD", "check failed: {}", e);
            return UpdateCheckResult::Error(e);
        }
    };
    if is_newer_version(CURRENT_VERSION, &tag) {
        let notes = preloaded_notes.or_else(|| fetch_release_notes_via_atom(&tag));
        diag_log!(
            "UPD",
            "update available: current=v{} latest={} has_notes={}",
            CURRENT_VERSION,
            tag,
            notes.is_some()
        );
        UpdateCheckResult::UpdateAvailable {
            latest: tag,
            url,
            notes,
        }
    } else {
        diag_log!("UPD", "up to date: current=v{} latest={}", CURRENT_VERSION, tag);
        UpdateCheckResult::UpToDate { latest: tag }
    }
}

/// Pure Rust FIPS 180-4 SHA-256 (zero external crates / DLLs) used to verify downloaded release zips.
fn sha256_hex(data: &[u8]) -> String {
    const K: [u32; 64] = [
        0x428a2f98, 0x71374491, 0xb5c0fbcf, 0xe9b5dba5, 0x3956c25b, 0x59f111f1, 0x923f82a4, 0xab1c5ed5,
        0xd807aa98, 0x12835b01, 0x243185be, 0x550c7dc3, 0x72be5d74, 0x80deb1fe, 0x9bdc06a7, 0xc19bf174,
        0xe49b69c1, 0xefbe4786, 0x0fc19dc6, 0x240ca1cc, 0x2de92c6f, 0x4a7484aa, 0x5cb0a9dc, 0x76f988da,
        0x983e5152, 0xa831c66d, 0xb00327c8, 0xbf597fc7, 0xc6e00bf3, 0xd5a79147, 0x06ca6351, 0x14292967,
        0x27b70a85, 0x2e1b2138, 0x4d2c6dfc, 0x53380d13, 0x650a7354, 0x766a0abb, 0x81c2c92e, 0x92722c85,
        0xa2bfe8a1, 0xa81a664b, 0xc24b8b70, 0xc76c51a3, 0xd192e819, 0xd6990624, 0xf40e3585, 0x106aa070,
        0x19a4c116, 0x1e376c08, 0x2748774c, 0x34b0bcb5, 0x391c0cb3, 0x4ed8aa4a, 0x5b9cca4f, 0x682e6ff3,
        0x748f82ee, 0x78a5636f, 0x84c87814, 0x8cc70208, 0x90befffa, 0xa4506ceb, 0xbef9a3f7, 0xc67178f2,
    ];
    let mut h: [u32; 8] = [
        0x6a09e667, 0xbb67ae85, 0x3c6ef372, 0xa54ff53a,
        0x510e527f, 0x9b05688c, 0x1f83d9ab, 0x5be0cd19,
    ];
    let compress_block = |h: &mut [u32; 8], chunk: &[u8; 64]| {
        let mut w = [0u32; 64];
        for i in 0..16 {
            w[i] = u32::from_be_bytes([
                chunk[i * 4],
                chunk[i * 4 + 1],
                chunk[i * 4 + 2],
                chunk[i * 4 + 3],
            ]);
        }
        for i in 16..64 {
            let s0 = w[i - 15].rotate_right(7) ^ w[i - 15].rotate_right(18) ^ (w[i - 15] >> 3);
            let s1 = w[i - 2].rotate_right(17) ^ w[i - 2].rotate_right(19) ^ (w[i - 2] >> 10);
            w[i] = w[i - 16].wrapping_add(s0).wrapping_add(w[i - 7]).wrapping_add(s1);
        }
        let [mut a, mut b, mut c, mut d, mut e, mut f, mut g, mut hh] = *h;
        for i in 0..64 {
            let s1 = e.rotate_right(6) ^ e.rotate_right(11) ^ e.rotate_right(25);
            let ch = (e & f) ^ ((!e) & g);
            let temp1 = hh
                .wrapping_add(s1)
                .wrapping_add(ch)
                .wrapping_add(K[i])
                .wrapping_add(w[i]);
            let s0 = a.rotate_right(2) ^ a.rotate_right(13) ^ a.rotate_right(22);
            let maj = (a & b) ^ (a & c) ^ (b & c);
            let temp2 = s0.wrapping_add(maj);

            hh = g;
            g = f;
            f = e;
            e = d.wrapping_add(temp1);
            d = c;
            c = b;
            b = a;
            a = temp1.wrapping_add(temp2);
        }
        h[0] = h[0].wrapping_add(a);
        h[1] = h[1].wrapping_add(b);
        h[2] = h[2].wrapping_add(c);
        h[3] = h[3].wrapping_add(d);
        h[4] = h[4].wrapping_add(e);
        h[5] = h[5].wrapping_add(f);
        h[6] = h[6].wrapping_add(g);
        h[7] = h[7].wrapping_add(hh);
    };

    let full_blocks = data.len() / 64;
    for i in 0..full_blocks {
        let block: &[u8; 64] = data[i * 64..(i + 1) * 64].try_into().unwrap();
        compress_block(&mut h, block);
    }

    let rem = &data[full_blocks * 64..];
    let bit_len = (data.len() as u64).wrapping_mul(8);
    let mut tail = [0u8; 64];
    tail[..rem.len()].copy_from_slice(rem);
    tail[rem.len()] = 0x80;
    if rem.len() >= 56 {
        compress_block(&mut h, &tail);
        tail = [0u8; 64];
    }
    tail[56..64].copy_from_slice(&bit_len.to_be_bytes());
    compress_block(&mut h, &tail);

    let mut out = String::with_capacity(64);
    for word in h {
        let _ = write!(&mut out, "{:08x}", word);
    }
    out
}

fn parse_sha256_for_asset(sums_text: &str, asset_name: &str) -> Option<String> {
    for raw in sums_text.lines() {
        let line = raw.trim().trim_start_matches('\u{FEFF}');
        if line.is_empty() || line.starts_with('#') {
            continue;
        }
        let mut parts = line.split_whitespace();
        let hash = parts.next()?;
        let name = parts.next()?.trim_start_matches('*');
        if name.eq_ignore_ascii_case(asset_name)
            && hash.len() == 64
            && hash.bytes().all(|b| b.is_ascii_hexdigit())
        {
            return Some(hash.to_ascii_lowercase());
        }
    }
    None
}

fn is_safe_release_tag(tag: &str) -> bool {
    !tag.is_empty()
        && tag.len() <= 32
        && parse_semver(tag).is_some()
        && tag
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'.' | b'-' | b'_'))
}

pub fn can_self_update() -> bool {
    is_dir_writable(&exe_dir())
}

#[derive(Debug, Clone)]
pub struct PreparedUpdate {
    tag: String,
    temp_root: PathBuf,
    staging_dir: PathBuf,
    install_dir: PathBuf,
    target_exe: PathBuf,
}

impl PreparedUpdate {
    pub fn cleanup(&self) {
        let _ = fs::remove_dir_all(&self.temp_root);
    }
}

/// Resolves a built-in executable strictly under `%SystemRoot%\System32` via `GetSystemDirectoryW`.
/// Fails closed (`None`) instead of falling back to unqualified PATH/CWD binary names.
fn system32_exe(rel_path: &str) -> Option<PathBuf> {
    #[link(name = "kernel32")]
    extern "system" {
        fn GetSystemDirectoryW(lp_buffer: *mut u16, u_size: u32) -> u32;
    }
    let mut buf = [0u16; 260];
    let len = unsafe { GetSystemDirectoryW(buf.as_mut_ptr(), buf.len() as u32) } as usize;
    if len > 0 && len < buf.len() {
        let sys32 = PathBuf::from(from_wide(&buf[..len]));
        let p = sys32.join(rel_path);
        if p.is_file() {
            return Some(p);
        }
    }
    if let Some(root) = std::env::var_os("SystemRoot") {
        let p = PathBuf::from(root).join("System32").join(rel_path);
        if p.is_file() {
            return Some(p);
        }
    }
    None
}

/// Rejects symlinks or Windows reparse points inside an extracted update staging directory.
fn validate_staged_tree(root: &Path) -> Result<(), String> {
    const FILE_ATTRIBUTE_REPARSE_POINT: u32 = 0x0400;
    use std::os::windows::fs::MetadataExt;

    let mut stack = vec![root.to_path_buf()];
    while let Some(dir) = stack.pop() {
        let entries = fs::read_dir(&dir).map_err(|_| "检查更新暂存目录失败".to_string())?;
        for entry in entries {
            let entry = entry.map_err(|_| "检查更新暂存文件失败".to_string())?;
            let path = entry.path();
            let meta = fs::symlink_metadata(&path)
                .map_err(|_| "读取更新暂存文件属性失败".to_string())?;
            if meta.file_type().is_symlink()
                || (meta.file_attributes() & FILE_ATTRIBUTE_REPARSE_POINT) != 0
            {
                return Err("更新包包含不允许的符号链接，已取消安装".to_string());
            }
            if meta.is_dir() {
                stack.push(path);
            }
        }
    }
    Ok(())
}

fn extract_zip_to_dir(zip_path: &Path, dst_dir: &Path) -> Result<(), String> {
    let _ = fs::create_dir_all(dst_dir);
    // Fast path: Windows 10/11 built-in bsdtar resolved strictly from System32
    if let Some(tar_exe) = system32_exe("tar.exe") {
        if let Ok(st) = Command::new(&tar_exe)
            .arg("-xf")
            .arg(zip_path)
            .arg("-C")
            .arg(dst_dir)
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .creation_flags(CREATE_NO_WINDOW)
            .status()
        {
            if st.success() {
                return Ok(());
            }
        }
        // Clear any partial extraction before trying PowerShell fallback
        let _ = fs::remove_dir_all(dst_dir);
        let _ = fs::create_dir_all(dst_dir);
    }
    // Fallback: built-in PowerShell Expand-Archive resolved strictly from System32
    let ps_exe = system32_exe(r"WindowsPowerShell\v1.0\powershell.exe")
        .ok_or_else(|| "未找到系统 System32 PowerShell，无法解压更新包".to_string())?;
    let st = Command::new(&ps_exe)
        .args([
            "-NoProfile",
            "-NonInteractive",
            "-WindowStyle",
            "Hidden",
            "-ExecutionPolicy",
            "Bypass",
            "-Command",
            "Expand-Archive -LiteralPath $env:MIKVM_UPD_ZIP -DestinationPath $env:MIKVM_UPD_DST -Force",
        ])
        .env("MIKVM_UPD_ZIP", zip_path)
        .env("MIKVM_UPD_DST", dst_dir)
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .creation_flags(CREATE_NO_WINDOW)
        .status()
        .map_err(|_| "调用系统解压工具失败".to_string())?;
    if st.success() {
        Ok(())
    } else {
        Err("解压更新包失败".to_string())
    }
}

/// Downloads `MiKVM-windows-x64-lite.zip` + `SHA256SUMS.txt` for `tag`, verifies SHA-256 strictly,
/// and extracts into an isolated temp staging directory while the current process is still intact.
pub fn prepare_self_update(tag: &str) -> Result<PreparedUpdate, String> {
    if !is_safe_release_tag(tag) {
        return Err(format!("无效的版本号标签：{}", tag));
    }
    let install_dir = exe_dir();
    if !is_dir_writable(&install_dir) {
        return Err("当前程序目录无写入权限，请手动下载覆盖更新".to_string());
    }
    let target_exe = std::env::current_exe().unwrap_or_else(|_| install_dir.join("MiKVM.exe"));

    let sums_path = format!("/Reeeabc/MiKVM/releases/download/{}/{}", tag, SUMS_ASSET_NAME);
    let zip_path = format!("/Reeeabc/MiKVM/releases/download/{}/{}", tag, LITE_ASSET_NAME);

    diag_log!("UPD", "downloading {} for {}", SUMS_ASSET_NAME, tag);
    let sums_bytes = fetch_https_bytes(GITHUB_WEB_HOST, &sums_path, None, MAX_SUMS_BYTES, 15000)
        .map_err(|e| format!("拉取校验清单失败：{}", e))?;
    let sums_text = String::from_utf8_lossy(&sums_bytes);
    let expected_sha = parse_sha256_for_asset(&sums_text, LITE_ASSET_NAME)
        .ok_or_else(|| "校验清单中未找到精简版哈希值".to_string())?;

    diag_log!("UPD", "downloading {} for {}", LITE_ASSET_NAME, tag);
    let zip_bytes = fetch_https_bytes(GITHUB_WEB_HOST, &zip_path, None, MAX_LITE_ZIP_BYTES, 30000)
        .map_err(|e| format!("下载更新包失败：{}", e))?;
    let actual_sha = sha256_hex(&zip_bytes);
    if !actual_sha.eq_ignore_ascii_case(&expected_sha) {
        diag_log!(
            "UPD",
            "SHA-256 mismatch for {}: expected={} actual={}",
            tag,
            expected_sha,
            actual_sha
        );
        return Err("更新包 SHA256 校验未通过，已取消安装".to_string());
    }

    let stamp = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_millis())
        .unwrap_or(0);
    let temp_root = std::env::temp_dir().join(format!("MiKVM_Update_{}_{}", std::process::id(), stamp));
    let staging_dir = temp_root.join("staging");
    let local_zip = temp_root.join(LITE_ASSET_NAME);

    if let Err(e) = fs::create_dir_all(&staging_dir) {
        return Err(format!("创建临时更新目录失败：{}", e));
    }
    if let Err(e) = fs::write(&local_zip, &zip_bytes) {
        let _ = fs::remove_dir_all(&temp_root);
        return Err(format!("写入临时更新包失败：{}", e));
    }
    if let Err(e) = extract_zip_to_dir(&local_zip, &staging_dir) {
        let _ = fs::remove_dir_all(&temp_root);
        return Err(e);
    }
    if let Err(e) = validate_staged_tree(&staging_dir) {
        let _ = fs::remove_dir_all(&temp_root);
        return Err(e);
    }

    // Defensive check: verify staged executable exists and never overwrite user data or scrcpy/
    let staged_exe = staging_dir.join("MiKVM.exe");
    let exe_len = fs::metadata(&staged_exe).map(|m| m.len()).unwrap_or(0);
    if exe_len < MIN_STAGED_EXE_BYTES {
        let _ = fs::remove_dir_all(&temp_root);
        return Err("解压后的 MiKVM.exe 不完整，已取消更新".to_string());
    }
    let _ = fs::remove_file(staging_dir.join("config.ini"));
    let _ = fs::remove_file(staging_dir.join("mikvm.log"));
    let _ = fs::remove_file(staging_dir.join("mikvm.log.old"));
    let _ = fs::remove_dir_all(staging_dir.join("scrcpy"));

    diag_log!(
        "UPD",
        "staged update {} ok ({} bytes, sha256 verified) -> {}",
        tag,
        zip_bytes.len(),
        staging_dir.display()
    );
    Ok(PreparedUpdate {
        tag: tag.to_string(),
        temp_root,
        staging_dir,
        install_dir,
        target_exe,
    })
}

pub const UPDATE_READY_FILE_ENV: &str = "MIKVM_UPDATE_READY_FILE";

fn write_update_ready_marker(path: &Path) -> Result<(), String> {
    let payload = format!("READY pid={} ver={}\n", std::process::id(), CURRENT_VERSION);
    let tmp = path.with_extension("tmp");
    if fs::write(&tmp, payload.as_bytes()).is_ok() && fs::rename(&tmp, path).is_ok() {
        return Ok(());
    }
    let _ = fs::remove_file(&tmp);
    fs::write(path, payload.as_bytes()).map_err(|e| e.to_string())
}

/// Signals `apply_update.ps1` that the newly launched `MiKVM.exe` acquired the single-instance
/// mutex, created its tray/host window, and is ready to enter its Win32 message loop.
pub fn signal_update_ready() {
    let Some(raw) = std::env::var_os(UPDATE_READY_FILE_ENV) else {
        return;
    };
    if raw.is_empty() {
        return;
    }
    let path = PathBuf::from(raw);
    if let Err(e) = write_update_ready_marker(&path) {
        diag_log!("UPD", "failed to write update ready marker {}: {}", path.display(), e);
    }
}

const APPLY_UPDATE_SCRIPT: &str = "\u{FEFF}param(\r\n\
    [int]$OldPid,\r\n\
    [string]$StagingDir,\r\n\
    [string]$InstallDir,\r\n\
    [string]$TargetExe,\r\n\
    [string]$TempRoot,\r\n\
    [string]$LogPath,\r\n\
    [int]$MaxRetries = 24,\r\n\
    [int]$RetryDelayMs = 250,\r\n\
    [int]$LaunchReadyTimeoutMs = 8000,\r\n\
    [switch]$NoLaunch\r\n\
)\r\n\
$ErrorActionPreference = 'Stop'\r\n\
function Write-UpdLog([string]$msg) {\r\n\
    if (-not $LogPath) { return }\r\n\
    try {\r\n\
        $ts = (Get-Date).ToString('yyyy-MM-dd HH:mm:ss.fff')\r\n\
        $utf8 = [System.Text.UTF8Encoding]::new($false)\r\n\
        [System.IO.File]::AppendAllText($LogPath, \"[$ts] [UPDATER] $msg`r`n\", $utf8)\r\n\
    } catch {}\r\n\
}\r\n\
if ($OldPid -gt 0) {\r\n\
    try {\r\n\
        $proc = Get-Process -Id $OldPid -ErrorAction SilentlyContinue\r\n\
        if ($proc) {\r\n\
            $proc.WaitForExit(15000) | Out-Null\r\n\
        }\r\n\
    } catch {}\r\n\
}\r\n\
if ($RetryDelayMs -gt 0) { Start-Sleep -Milliseconds $RetryDelayMs }\r\n\
$stagedExe = Join-Path $StagingDir 'MiKVM.exe'\r\n\
$bakExe = \"$TargetExe.upd.bak\"\r\n\
$backedUpExe = $false\r\n\
$swappedExe = $false\r\n\
$copiedAll = $false\r\n\
$auxBackups = @{}\r\n\
$createdFiles = New-Object System.Collections.Generic.List[string]\r\n\
$createdFileSet = @{}\r\n\
$createdDirs = New-Object System.Collections.Generic.List[string]\r\n\
$createdDirSet = @{}\r\n\
$lastErr = ''\r\n\
function Start-TargetApp([string]$exe, [string]$workDir, [string]$readyFilePath = '') {\r\n\
    $psi = New-Object System.Diagnostics.ProcessStartInfo\r\n\
    $psi.FileName = $exe\r\n\
    $psi.WorkingDirectory = $workDir\r\n\
    $psi.UseShellExecute = $false\r\n\
    if ($readyFilePath) {\r\n\
        $psi.EnvironmentVariables['MIKVM_UPDATE_READY_FILE'] = $readyFilePath\r\n\
    } else {\r\n\
        $psi.EnvironmentVariables.Remove('MIKVM_UPDATE_READY_FILE')\r\n\
    }\r\n\
    return [System.Diagnostics.Process]::Start($psi)\r\n\
}\r\n\
function Invoke-UpdateRollback {\r\n\
    foreach ($f in $createdFiles) {\r\n\
        try {\r\n\
            if (Test-Path -LiteralPath $f -PathType Leaf) {\r\n\
                Remove-Item -LiteralPath $f -Force -ErrorAction SilentlyContinue\r\n\
            }\r\n\
        } catch {\r\n\
            Write-UpdLog \"Rollback delete created file failed ($f): $($_.Exception.Message)\"\r\n\
        }\r\n\
    }\r\n\
    for ($di = $createdDirs.Count - 1; $di -ge 0; $di--) {\r\n\
        $d = $createdDirs[$di]\r\n\
        try {\r\n\
            if ((Test-Path -LiteralPath $d -PathType Container) -and ((Get-ChildItem -LiteralPath $d -Force | Measure-Object).Count -eq 0)) {\r\n\
                Remove-Item -LiteralPath $d -Force -ErrorAction SilentlyContinue\r\n\
            }\r\n\
        } catch {\r\n\
            Write-UpdLog \"Rollback delete created dir failed ($d): $($_.Exception.Message)\"\r\n\
        }\r\n\
    }\r\n\
    foreach ($kv in $auxBackups.GetEnumerator()) {\r\n\
        try {\r\n\
            if (Test-Path -LiteralPath $kv.Value) {\r\n\
                if (Test-Path -LiteralPath $kv.Key) {\r\n\
                    Remove-Item -LiteralPath $kv.Key -Force -ErrorAction SilentlyContinue\r\n\
                }\r\n\
                Move-Item -LiteralPath $kv.Value -Destination $kv.Key -Force\r\n\
            }\r\n\
        } catch {\r\n\
            Write-UpdLog \"Rollback aux failed ($($kv.Key)): $($_.Exception.Message)\"\r\n\
        }\r\n\
    }\r\n\
    if ($backedUpExe -and (Test-Path -LiteralPath $bakExe)) {\r\n\
        try {\r\n\
            if (Test-Path -LiteralPath $TargetExe) {\r\n\
                Remove-Item -LiteralPath $TargetExe -Force -ErrorAction SilentlyContinue\r\n\
            }\r\n\
            Move-Item -LiteralPath $bakExe -Destination $TargetExe -Force\r\n\
            Write-UpdLog \"Rolled back MiKVM.exe from $bakExe\"\r\n\
        } catch {\r\n\
            Write-UpdLog \"Rollback MiKVM.exe failed: $($_.Exception.Message)\"\r\n\
        }\r\n\
    }\r\n\
}\r\n\
function Remove-UpdateBackups {\r\n\
    if (Test-Path -LiteralPath $bakExe) {\r\n\
        Remove-Item -LiteralPath $bakExe -Force -ErrorAction SilentlyContinue\r\n\
    }\r\n\
    foreach ($auxBak in $auxBackups.Values) {\r\n\
        if (Test-Path -LiteralPath $auxBak) {\r\n\
            Remove-Item -LiteralPath $auxBak -Force -ErrorAction SilentlyContinue\r\n\
        }\r\n\
    }\r\n\
}\r\n\
$stagingFiles = New-Object System.Collections.Generic.List[object]\r\n\
$initialExistingFiles = @{}\r\n\
$initialCreatedFiles = @{}\r\n\
$initialMissingDirSet = @{}\r\n\
$snapshotReady = $false\r\n\
try {\r\n\
    if (Test-Path -LiteralPath $StagingDir -PathType Container) {\r\n\
        $rootPrefix = (Get-Item -LiteralPath $StagingDir).FullName.TrimEnd('\\', '/')\r\n\
        $prefixWithSep = \"$rootPrefix\\\"\r\n\
        Get-ChildItem -LiteralPath $rootPrefix -Recurse -File -Force | ForEach-Object {\r\n\
            if (-not $_.FullName.StartsWith($prefixWithSep, [System.StringComparison]::OrdinalIgnoreCase)) {\r\n\
                throw \"Unexpected staging file path outside root: $($_.FullName)\"\r\n\
            }\r\n\
            $rel = $_.FullName.Substring($prefixWithSep.Length)\r\n\
            if ($rel -ieq 'MiKVM.exe') { return }\r\n\
            $dest = Join-Path $InstallDir $rel\r\n\
            $parent = Split-Path -Parent $dest\r\n\
            if ($parent -and -not (Test-Path -LiteralPath $parent)) {\r\n\
                $curDir = $parent\r\n\
                while ($curDir -and -not (Test-Path -LiteralPath $curDir)) {\r\n\
                    $initialMissingDirSet[$curDir] = $true\r\n\
                    $nextDir = Split-Path -Parent $curDir\r\n\
                    if (-not $nextDir -or $nextDir -eq $curDir) { break }\r\n\
                    $curDir = $nextDir\r\n\
                }\r\n\
            }\r\n\
            if (Test-Path -LiteralPath $dest -PathType Leaf) {\r\n\
                $initialExistingFiles[$dest] = $true\r\n\
            } elseif (-not (Test-Path -LiteralPath $dest)) {\r\n\
                $initialCreatedFiles[$dest] = $true\r\n\
            }\r\n\
            $stagingFiles.Add(@{ Src = $_.FullName; Dest = $dest; Parent = $parent })\r\n\
        }\r\n\
    }\r\n\
    $snapshotReady = $true\r\n\
} catch {\r\n\
    $lastErr = $_.Exception.Message\r\n\
}\r\n\
if ($snapshotReady) {\r\n\
for ($i = 0; $i -lt $MaxRetries; $i++) {\r\n\
    try {\r\n\
        if (-not $backedUpExe) {\r\n\
            if (Test-Path -LiteralPath $TargetExe) {\r\n\
                if (Test-Path -LiteralPath $bakExe) {\r\n\
                    Remove-Item -LiteralPath $bakExe -Force -ErrorAction SilentlyContinue\r\n\
                }\r\n\
                Move-Item -LiteralPath $TargetExe -Destination $bakExe -Force\r\n\
                $backedUpExe = $true\r\n\
            }\r\n\
        }\r\n\
        if (-not $swappedExe) {\r\n\
            [System.IO.File]::Copy($stagedExe, $TargetExe, $true)\r\n\
            $swappedExe = $true\r\n\
        }\r\n\
        foreach ($entry in $stagingFiles) {\r\n\
            $dest = $entry.Dest\r\n\
            $parent = $entry.Parent\r\n\
            if ($parent -and -not (Test-Path -LiteralPath $parent)) {\r\n\
                $toCreate = New-Object System.Collections.Generic.List[string]\r\n\
                $curDir = $parent\r\n\
                while ($curDir -and -not (Test-Path -LiteralPath $curDir)) {\r\n\
                    $toCreate.Add($curDir)\r\n\
                    $nextDir = Split-Path -Parent $curDir\r\n\
                    if (-not $nextDir -or $nextDir -eq $curDir) { break }\r\n\
                    $curDir = $nextDir\r\n\
                }\r\n\
                for ($ci = $toCreate.Count - 1; $ci -ge 0; $ci--) {\r\n\
                    $dirItem = $toCreate[$ci]\r\n\
                    if ($initialMissingDirSet.ContainsKey($dirItem) -and (-not $createdDirSet.ContainsKey($dirItem))) {\r\n\
                        $createdDirSet[$dirItem] = $true\r\n\
                        $createdDirs.Add($dirItem)\r\n\
                    }\r\n\
                }\r\n\
                New-Item -ItemType Directory -Path $parent -Force | Out-Null\r\n\
            }\r\n\
            if ($initialExistingFiles.ContainsKey($dest) -and (-not $initialCreatedFiles.ContainsKey($dest)) -and (-not $createdFileSet.ContainsKey($dest)) -and (-not $createdFiles.Contains($dest)) -and (-not $auxBackups.ContainsKey($dest))) {\r\n\
                if (Test-Path -LiteralPath $dest -PathType Leaf) {\r\n\
                    $auxBak = \"$dest.upd.bak\"\r\n\
                    [System.IO.File]::Copy($dest, $auxBak, $true)\r\n\
                    $auxBackups[$dest] = $auxBak\r\n\
                }\r\n\
            } elseif ($initialCreatedFiles.ContainsKey($dest) -and (-not $createdFileSet.ContainsKey($dest))) {\r\n\
                $createdFileSet[$dest] = $true\r\n\
                $createdFiles.Add($dest)\r\n\
            }\r\n\
            [System.IO.File]::Copy($entry.Src, $dest, $true)\r\n\
        }\r\n\
        $copiedAll = $true\r\n\
        break\r\n\
    } catch {\r\n\
        $lastErr = $_.Exception.Message\r\n\
        if ($RetryDelayMs -gt 0) { Start-Sleep -Milliseconds $RetryDelayMs }\r\n\
    }\r\n\
}\r\n\
}\r\n\
if ($copiedAll) {\r\n\
    if ($NoLaunch) {\r\n\
        Remove-UpdateBackups\r\n\
    } else {\r\n\
        $launchOk = $false\r\n\
        $readyFile = Join-Path $TempRoot 'launch_ready.txt'\r\n\
        if (Test-Path -LiteralPath $readyFile) {\r\n\
            Remove-Item -LiteralPath $readyFile -Force -ErrorAction SilentlyContinue\r\n\
        }\r\n\
        if (Test-Path -LiteralPath $TargetExe) {\r\n\
            try {\r\n\
                $procNew = Start-TargetApp $TargetExe $InstallDir $readyFile\r\n\
                if ($procNew) {\r\n\
                    $expectedPrefix = \"READY pid=$($procNew.Id) \"\r\n\
                    $sw = [System.Diagnostics.Stopwatch]::StartNew()\r\n\
                    while ($sw.ElapsedMilliseconds -lt $LaunchReadyTimeoutMs) {\r\n\
                        if ($procNew.HasExited) {\r\n\
                            Write-UpdLog \"New MiKVM.exe exited before signaling ready (code=$($procNew.ExitCode)); rolling back\"\r\n\
                            break\r\n\
                        }\r\n\
                        if (Test-Path -LiteralPath $readyFile -PathType Leaf) {\r\n\
                            try {\r\n\
                                $readyText = [System.IO.File]::ReadAllText($readyFile)\r\n\
                                if ($readyText.StartsWith($expectedPrefix, [System.StringComparison]::Ordinal)) {\r\n\
                                    Start-Sleep -Milliseconds 150\r\n\
                                    if (-not $procNew.HasExited) {\r\n\
                                        $launchOk = $true\r\n\
                                    } else {\r\n\
                                        Write-UpdLog \"New MiKVM.exe exited immediately after ready signal (code=$($procNew.ExitCode)); rolling back\"\r\n\
                                    }\r\n\
                                    break\r\n\
                                }\r\n\
                            } catch {}\r\n\
                        }\r\n\
                        Start-Sleep -Milliseconds 50\r\n\
                    }\r\n\
                    if (-not $launchOk -and (-not $procNew.HasExited)) {\r\n\
                        Write-UpdLog \"New MiKVM.exe did not signal ready within ${LaunchReadyTimeoutMs}ms; terminating and rolling back\"\r\n\
                        try {\r\n\
                            $procNew.Kill()\r\n\
                            $procNew.WaitForExit(3000) | Out-Null\r\n\
                        } catch {\r\n\
                            Write-UpdLog \"Failed to terminate unresponsive new MiKVM.exe: $($_.Exception.Message)\"\r\n\
                        }\r\n\
                    }\r\n\
                }\r\n\
            } catch {\r\n\
                Write-UpdLog \"New MiKVM.exe launch failed ($($_.Exception.Message)); rolling back\"\r\n\
            }\r\n\
        } else {\r\n\
            Write-UpdLog \"TargetExe missing after copy: $TargetExe\"\r\n\
        }\r\n\
        if ($launchOk) {\r\n\
            Remove-UpdateBackups\r\n\
        } else {\r\n\
            Invoke-UpdateRollback\r\n\
            if (Test-Path -LiteralPath $TargetExe) {\r\n\
                try {\r\n\
                    Start-TargetApp $TargetExe $InstallDir | Out-Null\r\n\
                } catch {\r\n\
                    Write-UpdLog \"Relaunch after rollback failed: $($_.Exception.Message)\"\r\n\
                }\r\n\
            }\r\n\
        }\r\n\
        Start-Sleep -Seconds 1\r\n\
    }\r\n\
} else {\r\n\
    Write-UpdLog \"Update failed after retries (backedUpExe=$backedUpExe swappedExe=$swappedExe): $lastErr\"\r\n\
    Invoke-UpdateRollback\r\n\
    if (-not $NoLaunch) {\r\n\
        if (Test-Path -LiteralPath $TargetExe) {\r\n\
            try {\r\n\
                Start-TargetApp $TargetExe $InstallDir | Out-Null\r\n\
            } catch {\r\n\
                Write-UpdLog \"Relaunch failed: $($_.Exception.Message)\"\r\n\
            }\r\n\
        } else {\r\n\
            Write-UpdLog \"TargetExe missing after rollback: $TargetExe\"\r\n\
        }\r\n\
        Start-Sleep -Seconds 1\r\n\
    }\r\n\
}\r\n\
try {\r\n\
    Remove-Item -LiteralPath $TempRoot -Recurse -Force -ErrorAction SilentlyContinue\r\n\
} catch {}\r\n";

/// Spawns a detached hidden PowerShell helper that waits for this process to exit cleanly,
/// backs up and swaps `MiKVM.exe` FIRST with `.upd.bak` rollback protection (never deleting
/// a live backup across retries), mirrors remaining files with per-file backups, logs any
/// rollback failure, and ALWAYS relaunches `MiKVM.exe`.
pub fn spawn_updater_helper(prep: &PreparedUpdate) -> Result<(), String> {
    let script_path = prep.temp_root.join("apply_update.ps1");
    fs::write(&script_path, APPLY_UPDATE_SCRIPT.as_bytes())
        .map_err(|e| format!("生成更新脚本失败：{}", e))?;

    let log_path = crate::diag::log_path().unwrap_or_else(|| prep.install_dir.join("mikvm.log"));
    let ps_exe = system32_exe(r"WindowsPowerShell\v1.0\powershell.exe")
        .ok_or_else(|| "未找到系统 System32 PowerShell，无法启动更新助手".to_string())?;
    Command::new(&ps_exe)
        .args([
            "-NoProfile",
            "-NonInteractive",
            "-WindowStyle",
            "Hidden",
            "-ExecutionPolicy",
            "Bypass",
            "-File",
        ])
        .arg(&script_path)
        .arg("-OldPid")
        .arg(std::process::id().to_string())
        .arg("-StagingDir")
        .arg(&prep.staging_dir)
        .arg("-InstallDir")
        .arg(&prep.install_dir)
        .arg("-TargetExe")
        .arg(&prep.target_exe)
        .arg("-TempRoot")
        .arg(&prep.temp_root)
        .arg("-LogPath")
        .arg(&log_path)
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .creation_flags(CREATE_NO_WINDOW)
        .spawn()
        .map_err(|e| format!("启动更新助手失败：{}", e))?;

    diag_log!("UPD", "spawned apply_update.ps1 for {} (pid={})", prep.tag, std::process::id());
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn semver_parsing_and_comparison() {
        assert_eq!(parse_semver("v2.2.1"), Some((2, 2, 1)));
        assert_eq!(parse_semver("2.3.0-beta.1"), Some((2, 3, 0)));
        assert_eq!(parse_semver("invalid"), None);
        assert_eq!(parse_semver("1.abc"), None);
        assert_eq!(parse_semver("1.2.3.4"), None);

        assert!(is_newer_version("2.2.1", "v2.2.2"));
        assert!(is_newer_version("2.2.1", "v2.3.0"));
        assert!(is_newer_version("2.2.1", "v3.0.0"));
        assert!(is_newer_version("2.3.0-beta.1", "v2.3.0"));
        assert!(!is_newer_version("2.3.0", "v2.3.0-beta.1"));
        assert!(!is_newer_version("2.2.1", "v2.2.1"));
        assert!(!is_newer_version("2.2.1", "v2.2.0"));
    }

    #[test]
    fn redirect_location_extracts_tag_and_url() {
        assert_eq!(
            extract_tag_from_redirect_url("https://github.com/Reeeabc/MiKVM/releases/tag/v2.2.1"),
            Some((
                "v2.2.1".to_string(),
                "https://github.com/Reeeabc/MiKVM/releases/tag/v2.2.1".to_string()
            ))
        );
        assert_eq!(
            extract_tag_from_redirect_url("/Reeeabc/MiKVM/releases/tag/v2.3.0?foo=1"),
            Some((
                "v2.3.0".to_string(),
                "https://github.com/Reeeabc/MiKVM/releases/tag/v2.3.0?foo=1".to_string()
            ))
        );
        assert_eq!(
            extract_tag_from_redirect_url("https://github.com/Reeeabc/MiKVM/releases"),
            None
        );
    }

    #[test]
    fn atom_feed_extracts_clean_notes_and_strips_download_footer() {
        let atom = r#"<feed><entry><link href="https://github.com/Reeeabc/MiKVM/releases/tag/v2.4.0"/><title>v2.4.0</title><content type="html">&lt;h2&gt;亮点更新&lt;/h2&gt;&lt;ul&gt;&lt;li&gt;&lt;strong&gt;托盘自愈&lt;/strong&gt;：自动找回图标&lt;/li&gt;&lt;li&gt;直连 ADB 5037&lt;/li&gt;&lt;/ul&gt;&lt;h3&gt;下载与升级说明&lt;/h3&gt;&lt;p&gt;忽略此处&lt;/p&gt;</content></entry></feed>"#;
        let notes = extract_notes_from_atom(atom, "v2.4.0").expect("notes");
        assert!(notes.contains("亮点更新"));
        assert!(notes.contains("• 托盘自愈：自动找回图标"));
        assert!(notes.contains("• 直连 ADB 5037"));
        assert!(!notes.contains("忽略此处"));
    }

    #[test]
    fn markdown_notes_cleaner_formats_headings_and_bullets() {
        let md = "### 修复项\n- **托盘恢复**：支持 `TaskbarCreated`\n### 下载与升级说明\n- skip";
        let notes = clean_markdown_notes(md).expect("cleaned");
        assert!(notes.contains("【修复项】"));
        assert!(notes.contains("• 托盘恢复：支持 TaskbarCreated"));
        assert!(!notes.contains("skip"));
    }

    #[test]
    fn json_string_extractor_parses_release_fields() {
        let sample = r#"{"url":"https://api.github.com/...", "tag_name": "v2.3.0", "html_url": "https:\/\/github.com\/Reeeabc\/MiKVM\/releases\/tag\/v2.3.0"}"#;
        assert_eq!(extract_json_string(sample, "tag_name").as_deref(), Some("v2.3.0"));
        assert_eq!(
            extract_json_string(sample, "html_url").as_deref(),
            Some("https://github.com/Reeeabc/MiKVM/releases/tag/v2.3.0")
        );
        assert_eq!(extract_json_string(sample, "missing"), None);
    }

    #[test]
    fn sha256_matches_fips_180_4_test_vectors() {
        assert_eq!(
            sha256_hex(b""),
            "e3b0c44298fc1c149afbf4c8996fb92427ae41e4649b934ca495991b7852b855"
        );
        assert_eq!(
            sha256_hex(b"abc"),
            "ba7816bf8f01cfea414140de5dae2223b00361a396177a9cb410ff61f20015ad"
        );
        assert_eq!(
            sha256_hex(b"abcdbcdecdefdefgefghfghighijhijkijkljklmklmnlmnomnopnopq"),
            "248d6a61d20638b8e5c026930c3e6039a33ce45964ff2167f6ecedd419db06c1"
        );
    }

    #[test]
    fn sha256sums_parser_and_tag_validator() {
        let sums = "\u{FEFF}AAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAA  MiKVM-windows-x64-full.zip\r\n\
                    0123456789ABCDEF0123456789ABCDEF0123456789ABCDEF0123456789ABCDEF  *MiKVM-windows-x64-lite.zip\r\n\
                    short  MiKVM-bad.zip\r\n";
        assert_eq!(
            parse_sha256_for_asset(sums, LITE_ASSET_NAME).as_deref(),
            Some("0123456789abcdef0123456789abcdef0123456789abcdef0123456789abcdef")
        );
        assert_eq!(parse_sha256_for_asset(sums, "MiKVM-bad.zip"), None);
        assert_eq!(parse_sha256_for_asset(sums, "missing.zip"), None);

        assert!(is_safe_release_tag("v2.3.2"));
        assert!(is_safe_release_tag("v2.4.0-rc.1"));
        assert!(!is_safe_release_tag("../v2.3.2"));
        assert!(!is_safe_release_tag("v2.3.2?foo=1"));
        assert!(!is_safe_release_tag("not-a-tag"));
    }

    #[test]
    fn updater_hardening_checks_redirects_unicode_json_atom_miss_and_long_notes() {
        // 1. Redirect host whitelist blocks HTTP downgrade, host-delimiter spoofing, & third-party hosts
        assert_eq!(
            parse_https_redirect(
                "https://objects.githubusercontent.com/github-production-release-asset/foo.zip",
                "github.com"
            ),
            Some((
                "objects.githubusercontent.com".to_string(),
                "/github-production-release-asset/foo.zip".to_string()
            ))
        );
        assert_eq!(
            parse_https_redirect("HTTPS://GitHub.com?foo=bar", "github.com"),
            Some(("github.com".to_string(), "/?foo=bar".to_string()))
        );
        assert!(parse_https_redirect("http://github.com/Reeeabc/MiKVM", "github.com").is_none());
        assert!(parse_https_redirect("https://evil.example.com/payload.zip", "github.com").is_none());
        assert!(parse_https_redirect("https://evil.com?.github.com/payload.zip", "github.com").is_none());
        assert!(parse_https_redirect("https://evil.com#.github.com/payload.zip", "github.com").is_none());
        assert!(parse_https_redirect("https://evil.com\\.github.com/payload.zip", "github.com").is_none());
        assert!(parse_https_redirect("//evil.example.com/payload.zip", "github.com").is_none());
        assert!(parse_https_redirect("/\\evil.example.com/payload.zip", "github.com").is_none());
        // Non-ASCII bytes crossing index 8 must never panic on UTF-8 char boundary slicing
        assert!(parse_https_redirect("https://中文路径", "github.com").is_none());
        assert!(parse_https_redirect("测试中文字符重定", "github.com").is_none());

        // 1a. SemVer prerelease ordering (rc.1 < rc.2 < rc.10 < stable)
        assert!(is_newer_version("2.4.0-rc.1", "2.4.0-rc.2"));
        assert!(is_newer_version("2.4.0-rc.2", "2.4.0-rc.10"));
        assert!(!is_newer_version("2.4.0-rc.2", "2.4.0-rc.1"));
        assert!(is_newer_version("2.4.0-rc.2", "2.4.0"));
        assert!(!is_newer_version("2.4.0", "2.4.0-rc.2"));

        // 1b. Updater script keeps backup intact across Copy-Item retries and logs rollback
        assert!(APPLY_UPDATE_SCRIPT.contains("$backedUpExe"));
        assert!(APPLY_UPDATE_SCRIPT.contains("if ($backedUpExe -and (Test-Path -LiteralPath $bakExe))"));
        assert!(APPLY_UPDATE_SCRIPT.contains("Write-UpdLog"));

        // 2. JSON extractor decodes \uXXXX (including UTF-16 surrogate pairs / emoji) and ignores nested keys
        let json = r#"{"body":"fake \"tag_name\":\"v9.9.9\" \u003cok\u003e \uD83D\uDE80","tag_name":"v2.5.0"}"#;
        assert_eq!(extract_json_string(json, "tag_name").as_deref(), Some("v2.5.0"));
        assert_eq!(
            extract_json_string(json, "body").as_deref(),
            Some("fake \"tag_name\":\"v9.9.9\" <ok> 🚀")
        );

        // 3. Atom feed must NOT fall back to an older release's notes if target tag is missing
        let atom = r#"<feed><entry><link href="https://github.com/Reeeabc/MiKVM/releases/tag/v2.3.0"/><content>old notes</content></entry></feed>"#;
        assert_eq!(extract_notes_from_atom(atom, "v2.4.0"), None);

        // 4. Even a single line exceeding MAX_NOTES_CHARS is bounded cleanly
        let huge = "A".repeat(MAX_NOTES_CHARS + 100);
        let clipped = format_notes_summary(&huge).unwrap();
        assert!(clipped.lines().next().unwrap().chars().count() == MAX_NOTES_CHARS);
        assert!(clipped.contains("……"));
    }

    #[test]
    fn apply_update_script_rolls_back_exe_and_aux_on_failure_and_logs() {
        let Some(ps_exe) = system32_exe(r"WindowsPowerShell\v1.0\powershell.exe") else {
            return;
        };
        let stamp = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .map(|d| d.as_nanos())
            .unwrap_or(0);
        let base = std::env::temp_dir().join(format!("mikvm_upd_test_{}_{}", std::process::id(), stamp));
        struct Cleanup(PathBuf);
        impl Drop for Cleanup {
            fn drop(&mut self) {
                let _ = fs::remove_dir_all(&self.0);
            }
        }
        let _cleanup = Cleanup(base.clone());

        let run_script_opts = |case_dir: &Path, staging: &Path, install: &Path, temp_root: &Path, log: &Path, no_launch: bool| {
            let script = case_dir.join("apply_update.ps1");
            fs::write(&script, APPLY_UPDATE_SCRIPT.as_bytes()).unwrap();
            let mut cmd = Command::new(&ps_exe);
            cmd.args([
                "-NoProfile",
                "-NonInteractive",
                "-ExecutionPolicy",
                "Bypass",
                "-File",
            ])
            .arg(&script)
            .args(["-OldPid", "-1"])
            .arg("-StagingDir")
            .arg(staging)
            .arg("-InstallDir")
            .arg(install)
            .arg("-TargetExe")
            .arg(install.join("MiKVM.exe"))
            .arg("-TempRoot")
            .arg(temp_root)
            .arg("-LogPath")
            .arg(log)
            .args(["-MaxRetries", "2", "-RetryDelayMs", "10"]);
            if no_launch {
                cmd.arg("-NoLaunch");
            }
            let out = cmd.creation_flags(CREATE_NO_WINDOW).output().unwrap();
            assert!(
                out.status.success(),
                "apply_update.ps1 failed: {}",
                String::from_utf8_lossy(&out.stderr)
            );
        };
        let run_script = |case_dir: &Path, staging: &Path, install: &Path, temp_root: &Path, log: &Path| {
            run_script_opts(case_dir, staging, install, temp_root, log, true);
        };

        // Case 1: Move-Item $TargetExe -> .upd.bak succeeds, Copy-Item stagedExe fails across 2 retries.
        // Backup must NEVER be deleted across retries, original exe must be rolled back, and log written.
        let c1 = base.join("case1_exe_copy_fail");
        let c1_stage = c1.join("tmp\\stage");
        let c1_inst = c1.join("install");
        let c1_log = c1.join("mikvm.log");
        fs::create_dir_all(&c1_stage).unwrap();
        fs::create_dir_all(&c1_inst).unwrap();
        fs::write(c1_inst.join("MiKVM.exe"), b"OLD_EXE_BYTES").unwrap();
        // Deliberately omit staged MiKVM.exe so Copy-Item throws on every retry after Move-Item succeeded
        run_script(&c1, &c1_stage, &c1_inst, &c1.join("tmp"), &c1_log);
        assert_eq!(fs::read(c1_inst.join("MiKVM.exe")).unwrap(), b"OLD_EXE_BYTES");
        assert!(!c1_inst.join("MiKVM.exe.upd.bak").exists());
        let log1 = fs::read_to_string(&c1_log).unwrap();
        assert!(log1.contains("[UPDATER] Update failed after retries"));
        assert!(log1.contains("Rolled back MiKVM.exe"));

        // Case 2: EXE + existing aux file + newly created sibling file (sorted BEFORE blocker)
        // succeed on Retry 1, then a later aux file fails and triggers Retry 2.
        // Rollback must restore EXE & existing aux AND remove newly created files & empty dirs
        // without mistakenly backing up the Retry-1 created file into $auxBackups!
        let c2 = base.join("case2_aux_fail");
        let c2_stage = c2.join("tmp\\stage");
        let c2_inst = c2.join("install");
        let c2_log = c2.join("mikvm.log");
        fs::create_dir_all(c2_stage.join("assets\\new_sub")).unwrap();
        fs::create_dir_all(c2_inst.join("assets\\z_blocker.jar")).unwrap(); // directory blocks Copy-Item
        fs::write(c2_inst.join("MiKVM.exe"), b"OLD_EXE_2").unwrap();
        fs::write(c2_inst.join("assets\\a_good.jar"), b"OLD_JAR_2").unwrap();
        fs::write(c2_stage.join("MiKVM.exe"), b"NEW_EXE_2").unwrap();
        fs::write(c2_stage.join("assets\\a_brand_new.txt"), b"BRAND_NEW_SIBLING").unwrap();
        fs::write(c2_stage.join("assets\\a_good.jar"), b"NEW_JAR_2").unwrap();
        fs::write(c2_stage.join("assets\\new_sub\\extra.txt"), b"BRAND_NEW").unwrap();
        fs::write(c2_stage.join("assets\\z_blocker.jar"), b"NEW_BLOCKER").unwrap();
        run_script(&c2, &c2_stage, &c2_inst, &c2.join("tmp"), &c2_log);
        assert_eq!(fs::read(c2_inst.join("MiKVM.exe")).unwrap(), b"OLD_EXE_2");
        assert_eq!(fs::read(c2_inst.join("assets\\a_good.jar")).unwrap(), b"OLD_JAR_2");
        assert!(!c2_inst.join("assets\\a_brand_new.txt").exists());
        assert!(!c2_inst.join("assets\\a_brand_new.txt.upd.bak").exists());
        assert!(!c2_inst.join("assets\\new_sub\\extra.txt").exists());
        assert!(!c2_inst.join("assets\\new_sub").exists());
        assert!(!c2_inst.join("MiKVM.exe.upd.bak").exists());
        assert!(!c2_inst.join("assets\\a_good.jar.upd.bak").exists());

        // Case 3: Normal update replaces EXE and aux files cleanly with no lingering .upd.bak files.
        let c3 = base.join("case3_success");
        let c3_stage = c3.join("tmp\\stage");
        let c3_inst = c3.join("install");
        let c3_log = c3.join("mikvm.log");
        fs::create_dir_all(c3_stage.join("assets")).unwrap();
        fs::create_dir_all(c3_inst.join("assets")).unwrap();
        fs::write(c3_inst.join("MiKVM.exe"), b"OLD_EXE_3").unwrap();
        fs::write(c3_inst.join("assets\\a.jar"), b"OLD_JAR_3").unwrap();
        fs::write(c3_stage.join("MiKVM.exe"), b"NEW_EXE_3").unwrap();
        fs::write(c3_stage.join("assets\\a.jar"), b"NEW_JAR_3").unwrap();
        run_script(&c3, &c3_stage, &c3_inst, &c3.join("tmp"), &c3_log);
        assert_eq!(fs::read(c3_inst.join("MiKVM.exe")).unwrap(), b"NEW_EXE_3");
        assert_eq!(fs::read(c3_inst.join("assets\\a.jar")).unwrap(), b"NEW_JAR_3");
        assert!(!c3_inst.join("MiKVM.exe.upd.bak").exists());
        assert!(!c3_inst.join("assets\\a.jar.upd.bak").exists());
        assert!(!c3_log.exists());

        // Case 4: Copy succeeds, but launching the new EXE fails (e.g. corrupt/blocked binary);
        // backups must still be present to roll back BOTH MiKVM.exe and aux files!
        let c4 = base.join("case4_launch_fail_rollback");
        let c4_stage = c4.join("tmp\\stage");
        let c4_inst = c4.join("install");
        let c4_log = c4.join("mikvm.log");
        fs::create_dir_all(c4_stage.join("assets\\extra_dir")).unwrap();
        fs::create_dir_all(c4_inst.join("assets")).unwrap();
        fs::write(c4_inst.join("MiKVM.exe"), b"OLD_EXE_4").unwrap();
        fs::write(c4_inst.join("assets\\a.jar"), b"OLD_JAR_4").unwrap();
        fs::write(c4_stage.join("MiKVM.exe"), b"CORRUPT_NEW_EXE_4").unwrap();
        fs::write(c4_stage.join("assets\\a.jar"), b"NEW_JAR_4").unwrap();
        fs::write(c4_stage.join("assets\\extra_dir\\new.txt"), b"NEW_FILE_4").unwrap();
        run_script_opts(&c4, &c4_stage, &c4_inst, &c4.join("tmp"), &c4_log, false);
        assert_eq!(fs::read(c4_inst.join("MiKVM.exe")).unwrap(), b"OLD_EXE_4");
        assert_eq!(fs::read(c4_inst.join("assets\\a.jar")).unwrap(), b"OLD_JAR_4");
        assert!(!c4_inst.join("assets\\extra_dir\\new.txt").exists());
        assert!(!c4_inst.join("assets\\extra_dir").exists());
        assert!(!c4_inst.join("MiKVM.exe.upd.bak").exists());
        let log4 = fs::read_to_string(&c4_log).unwrap();
        assert!(log4.contains("rolling back"));
        assert!(log4.contains("Rolled back MiKVM.exe"));
    }

    #[test]
    fn apply_update_script_retry_never_backs_up_newly_created_files_or_subdirs() {
        let Some(ps_exe) = system32_exe(r"WindowsPowerShell\v1.0\powershell.exe") else {
            return;
        };
        fn has_any_upd_bak(dir: &Path) -> bool {
            let Ok(rd) = fs::read_dir(dir) else {
                return false;
            };
            for entry in rd.flatten() {
                let p = entry.path();
                if p.is_dir() {
                    if has_any_upd_bak(&p) {
                        return true;
                    }
                } else if p
                    .file_name()
                    .and_then(|s| s.to_str())
                    .is_some_and(|n| n.to_ascii_lowercase().ends_with(".upd.bak"))
                {
                    return true;
                }
            }
            false
        }

        let stamp = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .map(|d| d.as_nanos())
            .unwrap_or(0);
        let base = std::env::temp_dir().join(format!(
            "mikvm_upd_retry_new_test_{}_{}",
            std::process::id(),
            stamp
        ));
        struct Cleanup(PathBuf);
        impl Drop for Cleanup {
            fn drop(&mut self) {
                let _ = fs::remove_dir_all(&self.0);
            }
        }
        let _cleanup = Cleanup(base.clone());

        let run_case = |case_dir: &Path, staging: &Path, install: &Path, temp_root: &Path, log: &Path| {
            let script = case_dir.join("apply_update.ps1");
            fs::write(&script, APPLY_UPDATE_SCRIPT.as_bytes()).unwrap();
            let out = Command::new(&ps_exe)
                .args([
                    "-NoProfile",
                    "-NonInteractive",
                    "-ExecutionPolicy",
                    "Bypass",
                    "-File",
                ])
                .arg(&script)
                .args(["-OldPid", "-1"])
                .arg("-StagingDir")
                .arg(staging)
                .arg("-InstallDir")
                .arg(install)
                .arg("-TargetExe")
                .arg(install.join("MiKVM.exe"))
                .arg("-TempRoot")
                .arg(temp_root)
                .arg("-LogPath")
                .arg(log)
                .args(["-MaxRetries", "3", "-RetryDelayMs", "10", "-NoLaunch"])
                .creation_flags(CREATE_NO_WINDOW)
                .output()
                .unwrap();
            assert!(
                out.status.success(),
                "apply_update.ps1 failed: {}",
                String::from_utf8_lossy(&out.stderr)
            );
        };

        // Regression A: Newly added sibling file `assets\a_brand_new.txt` enumerates BEFORE
        // `assets\z_blocker.jar` in PS 5.1, so Retry 1 creates it on disk before failing, and
        // Retry 2/3 encounter it already on disk. Rollback must erase it completely.
        let ca = base.join("sibling_before_blocker");
        let ca_stage = ca.join("tmp\\stage");
        let ca_inst = ca.join("install");
        let ca_log = ca.join("mikvm.log");
        fs::create_dir_all(ca_stage.join("assets")).unwrap();
        fs::create_dir_all(ca_inst.join("assets\\z_blocker.jar")).unwrap();
        fs::write(ca_inst.join("MiKVM.exe"), b"OLD_EXE_A").unwrap();
        fs::write(ca_inst.join("assets\\m_existing.jar"), b"OLD_JAR_A").unwrap();
        fs::write(ca_stage.join("MiKVM.exe"), b"NEW_EXE_A").unwrap();
        fs::write(ca_stage.join("assets\\a_brand_new.txt"), b"NEW_SIBLING_A").unwrap();
        fs::write(ca_stage.join("assets\\m_existing.jar"), b"NEW_JAR_A").unwrap();
        fs::write(ca_stage.join("assets\\z_blocker.jar"), b"BLOCKER_A").unwrap();
        run_case(&ca, &ca_stage, &ca_inst, &ca.join("tmp"), &ca_log);
        assert_eq!(fs::read(ca_inst.join("MiKVM.exe")).unwrap(), b"OLD_EXE_A");
        assert_eq!(fs::read(ca_inst.join("assets\\m_existing.jar")).unwrap(), b"OLD_JAR_A");
        assert!(!ca_inst.join("assets\\a_brand_new.txt").exists());
        assert!(ca_inst.join("assets\\z_blocker.jar").is_dir());
        assert!(!has_any_upd_bak(&ca_inst));

        // Regression B: Newly added nested subdir `00_new_sub\nested\extra.txt` enumerates BEFORE
        // `zz_dir\z_blocker.jar` in PS 5.1, forcing Retry 1 to create both directories and file
        // before throwing on `zz_dir\z_blocker.jar` and entering Retry 2/3.
        let cb = base.join("new_subdir_before_blocker");
        let cb_stage = cb.join("tmp\\stage");
        let cb_inst = cb.join("install");
        let cb_log = cb.join("mikvm.log");
        fs::create_dir_all(cb_stage.join("00_new_sub\\nested")).unwrap();
        fs::create_dir_all(cb_stage.join("assets")).unwrap();
        fs::create_dir_all(cb_stage.join("zz_dir")).unwrap();
        fs::create_dir_all(cb_inst.join("assets")).unwrap();
        fs::create_dir_all(cb_inst.join("zz_dir\\z_blocker.jar")).unwrap();
        fs::write(cb_inst.join("MiKVM.exe"), b"OLD_EXE_B").unwrap();
        fs::write(cb_inst.join("assets\\a_good.jar"), b"OLD_JAR_B").unwrap();
        fs::write(cb_stage.join("MiKVM.exe"), b"NEW_EXE_B").unwrap();
        fs::write(cb_stage.join("00_new_sub\\nested\\extra.txt"), b"NEW_NESTED_B").unwrap();
        fs::write(cb_stage.join("assets\\a_good.jar"), b"NEW_JAR_B").unwrap();
        fs::write(cb_stage.join("zz_dir\\z_blocker.jar"), b"BLOCKER_B").unwrap();
        run_case(&cb, &cb_stage, &cb_inst, &cb.join("tmp"), &cb_log);
        assert_eq!(fs::read(cb_inst.join("MiKVM.exe")).unwrap(), b"OLD_EXE_B");
        assert_eq!(fs::read(cb_inst.join("assets\\a_good.jar")).unwrap(), b"OLD_JAR_B");
        assert!(!cb_inst.join("00_new_sub\\nested\\extra.txt").exists());
        assert!(!cb_inst.join("00_new_sub\\nested").exists());
        assert!(!cb_inst.join("00_new_sub").exists());
        assert!(cb_inst.join("zz_dir\\z_blocker.jar").is_dir());
        assert!(!has_any_upd_bak(&cb_inst));
        let log_b = fs::read_to_string(&cb_log).unwrap();
        assert!(log_b.contains("Update failed after retries"));
        assert!(log_b.contains("Rolled back MiKVM.exe"));
    }

    #[test]
    fn apply_update_script_requires_ready_handshake_and_rolls_back_early_exit0_or_hang() {
        // 1. Direct unit check of Rust-side ready marker writer.
        let stamp = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .map(|d| d.as_nanos())
            .unwrap_or(0);
        let base = std::env::temp_dir().join(format!(
            "mikvm_upd_ready_test_{}_{}",
            std::process::id(),
            stamp
        ));
        struct Cleanup(PathBuf);
        impl Drop for Cleanup {
            fn drop(&mut self) {
                let _ = fs::remove_dir_all(&self.0);
            }
        }
        let _cleanup = Cleanup(base.clone());
        fs::create_dir_all(&base).unwrap();

        let marker = base.join("ready.txt");
        write_update_ready_marker(&marker).expect("write ready marker");
        let text = fs::read_to_string(&marker).unwrap();
        assert!(text.starts_with(&format!("READY pid={} ver={}", std::process::id(), CURRENT_VERSION)));
        assert!(!marker.with_extension("tmp").exists());

        let Some(ps_exe) = system32_exe(r"WindowsPowerShell\v1.0\powershell.exe") else {
            return;
        };

        let run_launch_case = |case_dir: &Path, staging: &Path, install: &Path, temp_root: &Path, log: &Path, ready_timeout_ms: u32| {
            let script = case_dir.join("apply_update.ps1");
            fs::write(&script, APPLY_UPDATE_SCRIPT.as_bytes()).unwrap();
            let out = Command::new(&ps_exe)
                .args([
                    "-NoProfile",
                    "-NonInteractive",
                    "-ExecutionPolicy",
                    "Bypass",
                    "-File",
                ])
                .arg(&script)
                .args(["-OldPid", "-1"])
                .arg("-StagingDir")
                .arg(staging)
                .arg("-InstallDir")
                .arg(install)
                .arg("-TargetExe")
                .arg(install.join("MiKVM.exe"))
                .arg("-TempRoot")
                .arg(temp_root)
                .arg("-LogPath")
                .arg(log)
                .args([
                    "-MaxRetries",
                    "2",
                    "-RetryDelayMs",
                    "10",
                    "-LaunchReadyTimeoutMs",
                    &ready_timeout_ms.to_string(),
                ])
                .creation_flags(CREATE_NO_WINDOW)
                .output()
                .unwrap();
            assert!(
                out.status.success(),
                "apply_update.ps1 failed: {}",
                String::from_utf8_lossy(&out.stderr)
            );
        };

        // 2. Early exit with code 0 (simulating single-instance mutex collision or CreateWindowExW failure)
        //    WITHOUT writing MIKVM_UPDATE_READY_FILE MUST roll back instead of deleting backups!
        if let Some(exit0_exe) = system32_exe("hostname.exe") {
            let ce = base.join("case_early_exit0");
            let ce_stage = ce.join("tmp\\stage");
            let ce_inst = ce.join("install");
            let ce_log = ce.join("mikvm.log");
            fs::create_dir_all(ce_stage.join("assets")).unwrap();
            fs::create_dir_all(ce_inst.join("assets")).unwrap();
            fs::write(ce_inst.join("MiKVM.exe"), b"OLD_EXE_EXIT0").unwrap();
            fs::write(ce_inst.join("assets\\a.jar"), b"OLD_JAR_EXIT0").unwrap();
            fs::copy(&exit0_exe, ce_stage.join("MiKVM.exe")).unwrap();
            fs::write(ce_stage.join("assets\\a.jar"), b"NEW_JAR_EXIT0").unwrap();
            run_launch_case(&ce, &ce_stage, &ce_inst, &ce.join("tmp"), &ce_log, 1500);
            assert_eq!(fs::read(ce_inst.join("MiKVM.exe")).unwrap(), b"OLD_EXE_EXIT0");
            assert_eq!(fs::read(ce_inst.join("assets\\a.jar")).unwrap(), b"OLD_JAR_EXIT0");
            assert!(!ce_inst.join("MiKVM.exe.upd.bak").exists());
            let log_e = fs::read_to_string(&ce_log).unwrap();
            assert!(log_e.contains("exited before signaling ready (code=0)"));
            assert!(log_e.contains("Rolled back MiKVM.exe"));
        }

        // 3 & 4. Use built-in .NET csc.exe (present on Windows 10/11 & CI) to build tiny real stub
        //        EXEs testing BOTH startup hang timeout rollback AND full ready-handshake success.
        let csc = Path::new(r"C:\Windows\Microsoft.NET\Framework64\v4.0.30319\csc.exe");
        if csc.exists() {
            let compile_stub = |name: &str, body: &str| -> PathBuf {
                let cs_path = base.join(format!("{}.cs", name));
                let exe_path = base.join(format!("{}.exe", name));
                let src = format!(
                    "using System; using System.Diagnostics; using System.IO; using System.Threading;\n\
                     class Stub {{ static int Main() {{ {} }} }}\n",
                    body
                );
                fs::write(&cs_path, src).unwrap();
                let out = Command::new(csc)
                    .args(["/nologo", "/optimize+", "/target:exe"])
                    .arg(format!("/out:{}", exe_path.display()))
                    .arg(&cs_path)
                    .creation_flags(CREATE_NO_WINDOW)
                    .output()
                    .unwrap();
                assert!(
                    out.status.success(),
                    "csc failed for {}: {}",
                    name,
                    String::from_utf8_lossy(&out.stdout)
                );
                exe_path
            };

            // 3. Hung startup (stays alive without signaling ready) -> helper terminates it,
            //    releases exe lock, rolls back to OLD_EXE, and logs timeout.
            let hang_exe = compile_stub("hang_stub", "Thread.Sleep(15000); return 0;");
            let ch = base.join("case_hang_timeout");
            let ch_stage = ch.join("tmp\\stage");
            let ch_inst = ch.join("install");
            let ch_log = ch.join("mikvm.log");
            fs::create_dir_all(ch_stage.join("assets")).unwrap();
            fs::create_dir_all(ch_inst.join("assets")).unwrap();
            fs::write(ch_inst.join("MiKVM.exe"), b"OLD_EXE_HANG").unwrap();
            fs::write(ch_inst.join("assets\\a.jar"), b"OLD_JAR_HANG").unwrap();
            fs::copy(&hang_exe, ch_stage.join("MiKVM.exe")).unwrap();
            fs::write(ch_stage.join("assets\\a.jar"), b"NEW_JAR_HANG").unwrap();
            run_launch_case(&ch, &ch_stage, &ch_inst, &ch.join("tmp"), &ch_log, 350);
            assert_eq!(fs::read(ch_inst.join("MiKVM.exe")).unwrap(), b"OLD_EXE_HANG");
            assert_eq!(fs::read(ch_inst.join("assets\\a.jar")).unwrap(), b"OLD_JAR_HANG");
            assert!(!ch_inst.join("MiKVM.exe.upd.bak").exists());
            let log_h = fs::read_to_string(&ch_log).unwrap();
            assert!(log_h.contains("did not signal ready within 350ms"));
            assert!(log_h.contains("Rolled back MiKVM.exe"));

            // 4. Genuine ready handshake (writes READY pid=<pid> ver=test and stays alive > 150ms)
            //    -> helper accepts launch, keeps NEW_EXE & NEW_JAR, and removes all .upd.bak files.
            let ok_exe = compile_stub(
                "ready_stub",
                "var f = Environment.GetEnvironmentVariable(\"MIKVM_UPDATE_READY_FILE\"); \
                 if (!string.IsNullOrEmpty(f)) File.WriteAllText(f, \"READY pid=\" + Process.GetCurrentProcess().Id + \" ver=test\\n\"); \
                 Thread.Sleep(600); return 0;",
            );
            let ok_bytes = fs::read(&ok_exe).unwrap();
            let cok = base.join("case_ready_ok");
            let cok_stage = cok.join("tmp\\stage");
            let cok_inst = cok.join("install");
            let cok_log = cok.join("mikvm.log");
            fs::create_dir_all(cok_stage.join("assets")).unwrap();
            fs::create_dir_all(cok_inst.join("assets")).unwrap();
            fs::write(cok_inst.join("MiKVM.exe"), b"OLD_EXE_OK").unwrap();
            fs::write(cok_inst.join("assets\\a.jar"), b"OLD_JAR_OK").unwrap();
            fs::copy(&ok_exe, cok_stage.join("MiKVM.exe")).unwrap();
            fs::write(cok_stage.join("assets\\a.jar"), b"NEW_JAR_OK").unwrap();
            run_launch_case(&cok, &cok_stage, &cok_inst, &cok.join("tmp"), &cok_log, 3000);
            assert_eq!(fs::read(cok_inst.join("MiKVM.exe")).unwrap(), ok_bytes);
            assert_eq!(fs::read(cok_inst.join("assets\\a.jar")).unwrap(), b"NEW_JAR_OK");
            assert!(!cok_inst.join("MiKVM.exe.upd.bak").exists());
            assert!(!cok_inst.join("assets\\a.jar.upd.bak").exists());
            assert!(!cok_log.exists());
        }
    }
}
