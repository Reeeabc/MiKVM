//! On-demand manual GitHub Release update checker via dynamically loaded `winhttp.dll`.
//! Never makes background network requests; only runs when the user explicitly clicks
//! "检查更新" in the Settings dialog.

use crate::config::to_wide;
use std::ffi::c_void;
use std::ptr;
use std::sync::OnceLock;
use windows_sys::Win32::Foundation::BOOL;
use windows_sys::Win32::System::LibraryLoader::{GetProcAddress, LoadLibraryW};

pub const CURRENT_VERSION: &str = env!("CARGO_PKG_VERSION");
const GITHUB_WEB_HOST: &str = "github.com";
const GITHUB_WEB_LATEST_PATH: &str = "/Reeeabc/MiKVM/releases/latest";
const GITHUB_WEB_ATOM_PATH: &str = "/Reeeabc/MiKVM/releases.atom";
const GITHUB_API_HOST: &str = "api.github.com";
const GITHUB_API_LATEST_PATH: &str = "/repos/Reeeabc/MiKVM/releases/latest";
const FALLBACK_RELEASE_URL: &str = "https://github.com/Reeeabc/MiKVM/releases/latest";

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
            let hmod = LoadLibraryW(to_wide("winhttp.dll").as_ptr());
            if hmod.is_null() {
                return None;
            }
            macro_rules! sym {
                ($name:literal, $ty:ty) => {
                    std::mem::transmute::<*const c_void, $ty>(
                        GetProcAddress(hmod, concat!($name, "\0").as_ptr())? as *const c_void,
                    )
                };
            }
            Some(WinHttpApi {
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
            })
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

pub fn parse_semver(tag: &str) -> Option<(u32, u32, u32)> {
    let clean = tag.trim().trim_start_matches(['v', 'V']);
    let core = clean.split(['-', '+']).next()?;
    let mut parts = core.split('.');
    let major = parts.next()?.parse::<u32>().ok()?;
    let minor = parts.next().and_then(|s| s.parse::<u32>().ok()).unwrap_or(0);
    let patch = parts.next().and_then(|s| s.parse::<u32>().ok()).unwrap_or(0);
    Some((major, minor, patch))
}

pub fn is_newer_version(current: &str, latest: &str) -> bool {
    match (parse_semver(current), parse_semver(latest)) {
        (Some(c), Some(l)) => l > c,
        _ => false,
    }
}

/// Minimal zero-dependency JSON string field extractor (sufficient for GitHub Release API).
pub fn extract_json_string(json: &str, key: &str) -> Option<String> {
    let pattern = format!("\"{}\"", key);
    let mut search_from = 0usize;
    while let Some(rel) = json[search_from..].find(&pattern) {
        let mut idx = search_from + rel + pattern.len();
        let bytes = json.as_bytes();
        while idx < bytes.len() && bytes[idx].is_ascii_whitespace() {
            idx += 1;
        }
        if idx >= bytes.len() || bytes[idx] != b':' {
            search_from = idx;
            continue;
        }
        idx += 1;
        while idx < bytes.len() && bytes[idx].is_ascii_whitespace() {
            idx += 1;
        }
        if idx >= bytes.len() || bytes[idx] != b'"' {
            search_from = idx;
            continue;
        }
        idx += 1;
        let mut out = String::new();
        let mut escaped = false;
        for ch in json[idx..].chars() {
            if escaped {
                match ch {
                    '"' => out.push('"'),
                    '\\' => out.push('\\'),
                    '/' => out.push('/'),
                    'n' => out.push('\n'),
                    'r' => out.push('\r'),
                    't' => out.push('\t'),
                    other => out.push(other),
                }
                escaped = false;
            } else if ch == '\\' {
                escaped = true;
            } else if ch == '"' {
                return Some(out);
            } else {
                out.push(ch);
            }
        }
        return None;
    }
    None
}

pub fn extract_tag_from_redirect_url(location: &str) -> Option<(String, String)> {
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

unsafe fn open_winhttp_session(api: &'static WinHttpApi) -> Result<HttpHandle<'static>, String> {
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
    let _ = (api.set_timeouts)(session.raw, 4000, 4000, 4000, 6000);
    Ok(session)
}

/// Primary method: probe `https://github.com/Reeeabc/MiKVM/releases/latest` without following
/// redirects and extract the latest tag from the HTTP 302 `Location` header.
/// This bypasses `api.github.com` anonymous IP rate limits (60 req/hr) that often trigger HTTP 403
/// on shared proxy exit nodes.
fn fetch_latest_via_web_redirect() -> Result<(String, String), String> {
    let api = load_winhttp().ok_or_else(|| "无法加载系统 WinHTTP 组件".to_string())?;
    unsafe {
        let session = open_winhttp_session(api)?;
        let host = to_wide(GITHUB_WEB_HOST);
        let raw_conn = (api.connect)(session.raw, host.as_ptr(), INTERNET_DEFAULT_HTTPS_PORT, 0);
        if raw_conn.is_null() {
            return Err("连接 GitHub 失败".to_string());
        }
        let conn = HttpHandle { api, raw: raw_conn };

        let verb = to_wide("HEAD");
        let path = to_wide(GITHUB_WEB_LATEST_PATH);
        let raw_req = (api.open_request)(
            conn.raw,
            verb.as_ptr(),
            path.as_ptr(),
            ptr::null(),
            ptr::null(),
            ptr::null(),
            WINHTTP_FLAG_SECURE,
        );
        if raw_req.is_null() {
            return Err("创建请求失败".to_string());
        }
        let req = HttpHandle { api, raw: raw_req };

        let disable = WINHTTP_DISABLE_REDIRECTS;
        let _ = (api.set_option)(
            req.raw,
            WINHTTP_OPTION_DISABLE_FEATURE,
            &disable as *const u32 as *const c_void,
            std::mem::size_of::<u32>() as u32,
        );

        if (api.send_request)(req.raw, ptr::null(), 0, ptr::null_mut(), 0, 0, 0) == 0 {
            return Err("无法访问 GitHub（请检查网络或代理）".to_string());
        }
        if (api.receive_response)(req.raw, ptr::null_mut()) == 0 {
            return Err("读取 GitHub 响应超时".to_string());
        }

        let mut status: u32 = 0;
        let mut status_len = std::mem::size_of::<u32>() as u32;
        if (api.query_headers)(
            req.raw,
            WINHTTP_QUERY_STATUS_CODE | WINHTTP_QUERY_FLAG_NUMBER,
            ptr::null(),
            &mut status as *mut u32 as *mut c_void,
            &mut status_len,
            ptr::null_mut(),
        ) == 0
        {
            return Err("读取状态码失败".to_string());
        }
        if status != 301 && status != 302 && status != 307 && status != 308 {
            return Err(format!("GitHub 返回 HTTP {}", status));
        }

        let mut loc_buf = [0u16; 512];
        let mut loc_bytes = (loc_buf.len() * 2) as u32;
        if (api.query_headers)(
            req.raw,
            WINHTTP_QUERY_LOCATION,
            ptr::null(),
            loc_buf.as_mut_ptr() as *mut c_void,
            &mut loc_bytes,
            ptr::null_mut(),
        ) == 0
        {
            return Err("未获取到重定向地址".to_string());
        }
        let len_u16 = (loc_bytes as usize / 2).min(loc_buf.len());
        let location = String::from_utf16_lossy(&loc_buf[..len_u16]);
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
        if lines.len() >= MAX_NOTES_LINES || (total_chars + len > MAX_NOTES_CHARS && !lines.is_empty()) {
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
pub fn extract_notes_from_atom(atom_xml: &str, target_tag: &str) -> Option<String> {
    let needle_tag = format!("/releases/tag/{}", target_tag);
    let mut matched_entry: Option<&str> = None;
    let mut first_entry: Option<&str> = None;

    let mut rest = atom_xml;
    while let Some(start) = rest.find("<entry>") {
        let after_start = &rest[start + "<entry>".len()..];
        let Some(end) = after_start.find("</entry>") else {
            break;
        };
        let entry = &after_start[..end];
        if first_entry.is_none() {
            first_entry = Some(entry);
        }
        if entry.contains(&needle_tag) || entry.contains(&format!(">{}</title>", target_tag)) {
            matched_entry = Some(entry);
            break;
        }
        rest = &after_start[end + "</entry>".len()..];
    }

    let entry = matched_entry.or(first_entry)?;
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

pub fn clean_markdown_notes(md: &str) -> Option<String> {
    format_notes_summary(md)
}

fn fetch_https_get(host: &str, path: &str, accept: Option<&str>) -> Result<String, String> {
    let api = load_winhttp().ok_or_else(|| "无法加载系统 WinHTTP 组件".to_string())?;
    unsafe {
        let session = open_winhttp_session(api)?;

        let host_w = to_wide(host);
        let raw_conn = (api.connect)(session.raw, host_w.as_ptr(), INTERNET_DEFAULT_HTTPS_PORT, 0);
        if raw_conn.is_null() {
            return Err("连接 GitHub 失败".to_string());
        }
        let conn = HttpHandle { api, raw: raw_conn };

        let verb = to_wide("GET");
        let path_w = to_wide(path);
        let raw_req = (api.open_request)(
            conn.raw,
            verb.as_ptr(),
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

        let mut status: u32 = 0;
        let mut status_len = std::mem::size_of::<u32>() as u32;
        if (api.query_headers)(
            req.raw,
            WINHTTP_QUERY_STATUS_CODE | WINHTTP_QUERY_FLAG_NUMBER,
            ptr::null(),
            &mut status as *mut u32 as *mut c_void,
            &mut status_len,
            ptr::null_mut(),
        ) != 0
            && status != 200
        {
            return Err(format!("GitHub 返回 HTTP {}", status));
        }

        let mut body = Vec::new();
        loop {
            let mut avail: u32 = 0;
            if (api.query_data_available)(req.raw, &mut avail) == 0 || avail == 0 {
                break;
            }
            let remaining = MAX_RESPONSE_BYTES.saturating_sub(body.len());
            if remaining == 0 {
                break;
            }
            let to_read = (avail as usize).min(remaining).min(8192);
            let mut chunk = vec![0u8; to_read];
            let mut read: u32 = 0;
            if (api.read_data)(
                req.raw,
                chunk.as_mut_ptr() as *mut c_void,
                to_read as u32,
                &mut read,
            ) == 0
                || read == 0
            {
                break;
            }
            body.extend_from_slice(&chunk[..read as usize]);
        }
        Ok(String::from_utf8_lossy(&body).into_owned())
    }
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

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn semver_parsing_and_comparison() {
        assert_eq!(parse_semver("v2.2.1"), Some((2, 2, 1)));
        assert_eq!(parse_semver("2.3.0-beta.1"), Some((2, 3, 0)));
        assert_eq!(parse_semver("invalid"), None);

        assert!(is_newer_version("2.2.1", "v2.2.2"));
        assert!(is_newer_version("2.2.1", "v2.3.0"));
        assert!(is_newer_version("2.2.1", "v3.0.0"));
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
}
