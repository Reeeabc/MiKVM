//! Dynamically loaded WinHTTP HTTPS client with strict trusted-GitHub redirect validation.

use super::CURRENT_VERSION;
use crate::config::{from_wide, to_wide};
use crate::sys_dll::SystemDll;
use std::ffi::c_void;
use std::ptr;
use std::sync::OnceLock;
use windows_sys::Win32::Foundation::{GetLastError, BOOL, ERROR_INSUFFICIENT_BUFFER};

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

pub(super) fn fetch_redirect_location(host: &str, path: &str) -> Result<String, String> {
    let api = load_winhttp().ok_or_else(|| "无法加载系统 WinHTTP 组件".to_string())?;
    unsafe {
        let session = open_winhttp_session_with_timeout(api, 6000)?;
        let (_conn, req, status) =
            open_and_send_https(api, &session, "HEAD", host, path, None)?;
        if status != 301 && status != 302 && status != 307 && status != 308 {
            return Err(format!("GitHub 返回 HTTP {}", status));
        }
        query_location_header(api, req.raw).ok_or_else(|| "未获取到重定向地址".to_string())
    }
}

pub(super) fn fetch_https_bytes(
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

        read_bounded_stream(max_bytes, |dst| {
            let mut read: u32 = 0;
            if (api.read_data)(
                req.raw,
                dst.as_mut_ptr() as *mut c_void,
                dst.len() as u32,
                &mut read,
            ) == 0
            {
                return Err("下载中断，读取响应数据失败".to_string());
            }
            Ok((read as usize).min(dst.len()))
        })
    }
}

fn read_bounded_stream<F>(max_bytes: usize, mut read_chunk: F) -> Result<Vec<u8>, String>
where
    F: FnMut(&mut [u8]) -> Result<usize, String>,
{
    let mut body = Vec::new();
    let mut buf = [0u8; 16384];
    loop {
        let remaining = max_bytes.saturating_sub(body.len());
        if remaining == 0 {
            // Probe 1 more byte so an exact-limit payload succeeds while an oversized body errors.
            let extra = read_chunk(&mut buf[..1])?;
            if extra == 0 {
                break;
            }
            return Err("下载文件体积超出预期上限".to_string());
        }
        let to_read = remaining.min(buf.len());
        let read = read_chunk(&mut buf[..to_read])?;
        if read == 0 {
            break;
        }
        body.extend_from_slice(&buf[..read]);
    }
    Ok(body)
}

pub(super) fn fetch_https_get(
    host: &str,
    path: &str,
    accept: Option<&str>,
) -> Result<String, String> {
    let bytes = fetch_https_bytes(host, path, accept, MAX_RESPONSE_BYTES, 6000)?;
    Ok(String::from_utf8_lossy(&bytes).into_owned())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn redirect_host_whitelist_blocks_downgrade_spoofing_and_non_ascii() {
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
    }

    #[test]
    fn bounded_stream_handles_empty_exact_limit_oversize_and_disconnect() {
        // Empty response
        let empty = read_bounded_stream(64, |_| Ok(0)).unwrap();
        assert!(empty.is_empty());

        // Exact limit across multiple chunks
        let payload = vec![0x5Au8; 20_000];
        let mut off = 0usize;
        let exact = read_bounded_stream(payload.len(), |dst| {
            let n = (payload.len() - off).min(dst.len()).min(7000);
            dst[..n].copy_from_slice(&payload[off..off + n]);
            off += n;
            Ok(n)
        })
        .unwrap();
        assert_eq!(exact, payload);

        // One byte over limit must error instead of silently truncating
        let over_payload = vec![0xA5u8; 65];
        let mut off2 = 0usize;
        let over_err = read_bounded_stream(64, |dst| {
            let n = (over_payload.len() - off2).min(dst.len());
            dst[..n].copy_from_slice(&over_payload[off2..off2 + n]);
            off2 += n;
            Ok(n)
        })
        .unwrap_err();
        assert!(over_err.contains("上限"));

        // Mid-stream read error propagates cleanly
        let mut calls = 0usize;
        let err = read_bounded_stream(128, |dst| {
            calls += 1;
            if calls == 1 {
                dst[..4].copy_from_slice(b"part");
                Ok(4)
            } else {
                Err("下载中断，读取响应数据失败".to_string())
            }
        })
        .unwrap_err();
        assert!(err.contains("中断"));
    }
}
