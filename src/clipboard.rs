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
        let mut sensitive = ex_mon != 0 && IsClipboardFormatAvailable(ex_mon) != 0;
        if !sensitive && ex_hist != 0 && IsClipboardFormatAvailable(ex_hist) != 0 {
            let h = GetClipboardData(ex_hist);
            if !h.is_null() && GlobalSize(h) >= std::mem::size_of::<u32>() {
                let p = GlobalLock(h) as *const u32;
                if !p.is_null() {
                    if ptr::read_unaligned(p) == 0 {
                        sensitive = true;
                    }
                    GlobalUnlock(h);
                }
            }
        }
        let mut result = None;
        if !sensitive {
            let h = GetClipboardData(CF_UNICODETEXT_FMT);
            if !h.is_null() {
                let max_u16 = (GlobalSize(h) / 2).min(131_072);
                if max_u16 > 0 {
                    let ptr_u16 = GlobalLock(h) as *const u16;
                    if !ptr_u16.is_null() {
                        let mut len = 0usize;
                        while len < max_u16 && *ptr_u16.add(len) != 0 {
                            len += 1;
                        }
                        let slice = std::slice::from_raw_parts(ptr_u16, len);
                        let text = from_wide(slice);
                        if !text.is_empty() {
                            result = Some(text);
                        }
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
