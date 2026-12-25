use crate::config::{from_wide, to_wide};
use std::ptr;
use std::sync::OnceLock;
use std::time::Duration;
use windows_sys::Win32::Foundation::{GlobalFree, HWND};
use windows_sys::Win32::System::DataExchange::{
    CloseClipboard, EmptyClipboard, GetClipboardData, GetClipboardSequenceNumber,
    IsClipboardFormatAvailable, OpenClipboard, RegisterClipboardFormatW, SetClipboardData,
};
use windows_sys::Win32::System::Memory::{
    GlobalAlloc, GlobalLock, GlobalSize, GlobalUnlock, GMEM_MOVEABLE,
};

const CF_UNICODETEXT_FMT: u32 = 13;
const MAX_CLIPBOARD_U16: usize = 131_072;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) struct ClipboardPrivacyFlags {
    pub exclude_monitor_present: bool,
    /// DWORD value of `CanIncludeInClipboardHistory`, or `None` if format is absent/unreadable.
    pub can_include_in_history: Option<u32>,
}

impl ClipboardPrivacyFlags {
    /// Returns `true` if Windows clipboard privacy formats indicate sensitive content
    /// (e.g., password manager entry) that must not be synced across devices.
    pub(crate) fn is_sensitive(self) -> bool {
        self.exclude_monitor_present || self.can_include_in_history == Some(0)
    }
}

pub(crate) fn decode_unicode_clipboard_slice(buf: &[u16]) -> Option<String> {
    let capped = &buf[..buf.len().min(MAX_CLIPBOARD_U16)];
    let len = capped.iter().position(|&c| c == 0).unwrap_or(capped.len());
    let text = from_wide(&capped[..len]);
    if text.is_empty() {
        None
    } else {
        Some(text)
    }
}

fn exclude_monitor_format() -> u32 {
    static FMT: OnceLock<u32> = OnceLock::new();
    *FMT.get_or_init(|| unsafe {
        RegisterClipboardFormatW(
            to_wide("ExcludeClipboardContentFromMonitorProcessing").as_ptr(),
        )
    })
}

fn exclude_history_format() -> u32 {
    static FMT: OnceLock<u32> = OnceLock::new();
    *FMT.get_or_init(|| unsafe {
        RegisterClipboardFormatW(to_wide("CanIncludeInClipboardHistory").as_ptr())
    })
}

unsafe fn open_clipboard_with_retry(owner: HWND) -> bool {
    for attempt in 0..3 {
        if OpenClipboard(owner) != 0 {
            return true;
        }
        if attempt < 2 {
            std::thread::sleep(Duration::from_millis(10));
        }
    }
    false
}

pub fn clipboard_sequence() -> u32 {
    unsafe { GetClipboardSequenceNumber() }
}

/// Reads UTF-8 text from Windows clipboard unless marked sensitive by a password manager.
pub fn read_pc_clipboard_text() -> Option<String> {
    unsafe {
        if IsClipboardFormatAvailable(CF_UNICODETEXT_FMT) == 0 {
            return None;
        }
        let ex_mon = exclude_monitor_format();
        let ex_hist = exclude_history_format();
        if !open_clipboard_with_retry(ptr::null_mut()) {
            return None;
        }
        let exclude_monitor_present = ex_mon != 0 && IsClipboardFormatAvailable(ex_mon) != 0;
        let mut can_include_in_history = None;
        if !exclude_monitor_present && ex_hist != 0 && IsClipboardFormatAvailable(ex_hist) != 0 {
            let h = GetClipboardData(ex_hist);
            if !h.is_null() && GlobalSize(h) >= std::mem::size_of::<u32>() {
                let p = GlobalLock(h) as *const u32;
                if !p.is_null() {
                    can_include_in_history = Some(ptr::read_unaligned(p));
                    GlobalUnlock(h);
                }
            }
        }
        let privacy = ClipboardPrivacyFlags {
            exclude_monitor_present,
            can_include_in_history,
        };
        let mut result = None;
        if !privacy.is_sensitive() {
            let h = GetClipboardData(CF_UNICODETEXT_FMT);
            if !h.is_null() {
                let max_u16 = (GlobalSize(h) / 2).min(MAX_CLIPBOARD_U16);
                if max_u16 > 0 {
                    let ptr_u16 = GlobalLock(h) as *const u16;
                    if !ptr_u16.is_null() {
                        let slice = std::slice::from_raw_parts(ptr_u16, max_u16);
                        result = decode_unicode_clipboard_slice(slice);
                        GlobalUnlock(h);
                    }
                }
            }
        }
        CloseClipboard();
        result
    }
}

/// Writes UTF-8 text to Windows clipboard owned by `owner` and returns the new sequence number.
/// Prepares and fills the `HGLOBAL` buffer BEFORE opening/emptying the clipboard so allocation
/// failures never wipe the user's existing clipboard contents.
pub fn write_pc_clipboard_text(owner: HWND, text: &str) -> Option<u32> {
    let wide = to_wide(text);
    let bytes = wide.len() * 2;
    unsafe {
        let hmem = GlobalAlloc(GMEM_MOVEABLE, bytes);
        if hmem.is_null() {
            return None;
        }
        let dst = GlobalLock(hmem) as *mut u16;
        if dst.is_null() {
            GlobalFree(hmem);
            return None;
        }
        ptr::copy_nonoverlapping(wide.as_ptr(), dst, wide.len());
        GlobalUnlock(hmem);

        if !open_clipboard_with_retry(owner) {
            GlobalFree(hmem);
            return None;
        }
        if EmptyClipboard() == 0 {
            CloseClipboard();
            GlobalFree(hmem);
            return None;
        }
        if SetClipboardData(CF_UNICODETEXT_FMT, hmem).is_null() {
            GlobalFree(hmem);
            CloseClipboard();
            return None;
        }
        CloseClipboard();
        Some(GetClipboardSequenceNumber())
    }
}
