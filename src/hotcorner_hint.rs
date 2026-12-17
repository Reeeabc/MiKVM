//! Liquid-glass hot-corner bloom for the PC top-left corner.
//!
//! A layered, click-through, always-on-top glass mass anchored exactly at the
//! monitor origin. Its SDF is one large circle whose centre lies OUTSIDE the
//! screen corner, so the visible part is a single smooth arc sweeping from the
//! top edge down to the left edge -- the glass reads as flowing in from beyond
//! the corner with no seam and no margin. The optics follow the measured
//! iOS-style model of shayann07/liquidglass:
//!   - one-pixel box-ramp coverage: clamp(0.5 - d, 0, 1)
//!   - bright inner rim with a soft tail along the free arc
//!   - staggered RGB dispersion peaks (refraction chroma split)
//!   - cool translucent body, lens highlight, soft directional shadow
//! Text is composited with a 1-bpp monochrome mask to keep glyphs crisp.

use crate::config::to_wide;
use std::cell::RefCell;
use std::ptr;
use std::sync::atomic::{AtomicUsize, Ordering};
use windows_sys::Win32::Foundation::{HWND, LPARAM, LRESULT, POINT, RECT, SIZE, WPARAM};
use windows_sys::Win32::Graphics::Gdi::{
    BitBlt, CreateBitmap, CreateCompatibleDC, CreateDIBSection, CreateFontW, DeleteDC,
    DeleteObject, DrawTextW, GetBitmapBits, SelectObject, SetBkMode, SetTextColor, AC_SRC_ALPHA,
    AC_SRC_OVER, BI_RGB, DIB_RGB_COLORS, BLENDFUNCTION, BITMAPINFOHEADER, BITMAPINFO,
    DEFAULT_CHARSET, DT_CENTER, DT_SINGLELINE, DT_VCENTER, FW_NORMAL, TRANSPARENT,
};
use windows_sys::Win32::System::LibraryLoader::GetModuleHandleW;
use windows_sys::Win32::UI::WindowsAndMessaging::{
    CreateWindowExW, DefWindowProcW, DestroyWindow, RegisterClassW, ShowWindow, UnregisterClassW,
    UpdateLayeredWindow, SW_HIDE, SW_SHOWNA, ULW_ALPHA, WNDCLASSW, WS_EX_LAYERED, WS_EX_NOACTIVATE,
    WS_EX_TOOLWINDOW, WS_EX_TOPMOST, WS_EX_TRANSPARENT, WS_POPUP,
};

const HINT_CLASS: &str = "MiKVMHotCornerHint";
const W: i32 = 200;
const H: i32 = 160;

// Circle centre outside the top-left corner; the visible arc crosses the
// top edge near x=144 and the left edge near y=144.
const CX: f32 = -28.0;
const CY: f32 = -28.0;
const R: f32 = 172.0;

static HINT_HWND: AtomicUsize = AtomicUsize::new(0);

struct RenderCtx {
    hdc: isize,
    hbmp: isize,
    bits: *mut u8,
    glass: Vec<u8>,
}

impl Drop for RenderCtx {
    fn drop(&mut self) {
        unsafe {
            if self.hbmp != 0 {
                DeleteObject(self.hbmp as _);
            }
            if self.hdc != 0 {
                DeleteDC(self.hdc as _);
            }
        }
    }
}

thread_local! {
    static HINT_LABEL: RefCell<String> = const { RefCell::new(String::new()) };
    static CTX: RefCell<Option<RenderCtx>> = const { RefCell::new(None) };
}

#[inline]
fn smoothstep(edge0: f32, edge1: f32, x: f32) -> f32 {
    let t = ((x - edge0) / (edge1 - edge0)).clamp(0.0, 1.0);
    t * t * (3.0 - 2.0 * t)
}

/// Signed distance to the glass mass, in top-down window coordinates.
#[inline]
fn blob_d(x: f32, y: f32) -> f32 {
    ((x - CX) * (x - CX) + (y - CY) * (y - CY)).sqrt() - R
}

/// Rasterise the glass bloom into bottom-up 32-bpp BGRA pixels.
fn rasterise_glass() -> Vec<u8> {
    let mut px = vec![0u8; (W * H * 4) as usize];
    for row in 0..H {
        let y = (H - 1 - row) as f32; // DIB rows are bottom-up
        for x in 0..W {
            let xf = x as f32;
            let d = blob_d(xf, y);
            let idx = ((row * W + x) * 4) as usize;

            if d > 1.0 {
                // Soft directional shadow: shape offset down-right by (5,7).
                let sd = blob_d(xf - 5.0, y - 7.0);
                if sd < 0.0 && d < 14.0 {
                    let t = 1.0 - d / 14.0;
                    px[idx] = 4;      // B
                    px[idx + 1] = 9;  // G
                    px[idx + 2] = 16; // R
                    px[idx + 3] = (t * t * 70.0) as u8;
                }
                continue;
            }

            // One-pixel box-ramp coverage (matches the measured iOS outline).
            let cover = (0.5 - d).clamp(0.0, 1.0);
            let depth = (-d).max(0.0);

            // Cool translucent body, brighter toward the interior.
            let inner = (depth / 60.0).clamp(0.0, 1.0);
            let mut b = 130.0 + 52.0 * inner;
            let mut g = 102.0 + 56.0 * inner;
            let mut r = 66.0 + 52.0 * inner;

            // Soft upper-left illumination.
            let lit = (1.0 - (xf / W as f32) * 0.35 - (y / H as f32) * 0.35).clamp(0.0, 1.0);
            r += lit * 14.0;
            g += lit * 16.0;
            b += lit * 14.0;

            // Bright inner rim with a short outward tail (iOS rim profile).
            let rim = smoothstep(0.0, 2.0, depth) * (1.0 - smoothstep(2.8, 9.0, depth));
            let rv = rim * 140.0;
            r += rv;
            g += rv;
            b += rv;

            // Chromatic dispersion: R/G/B peaks at staggered depths.
            let dr = (-((depth - 1.0) / 1.9).powi(2)).exp() * 62.0;
            let dg = (-((depth - 2.6) / 1.9).powi(2)).exp() * 46.0;
            let db = (-((depth - 4.4) / 2.1).powi(2)).exp() * 80.0;
            r += dr;
            g += dg;
            b += db;

            // Gentle lens highlight across the free surface.
            let lens = smoothstep(14.0, 40.0, depth) * (1.0 - smoothstep(60.0, 105.0, depth));
            r += lens * 10.0;
            g += lens * 14.0;
            b += lens * 18.0;

            let a = (cover * (155.0 + rim * 70.0 + lens * 16.0)).clamp(0.0, 255.0);
            px[idx] = b.clamp(0.0, 255.0) as u8;
            px[idx + 1] = g.clamp(0.0, 255.0) as u8;
            px[idx + 2] = r.clamp(0.0, 255.0) as u8;
            px[idx + 3] = a as u8;
        }
    }
    px
}

fn ensure_ctx() -> Option<()> {
    if CTX.with(|c| c.borrow().is_some()) {
        return Some(());
    }
    unsafe {
        let screen = CreateCompatibleDC(ptr::null_mut());
        if screen.is_null() {
            return None;
        }
        let mut bmi: BITMAPINFO = std::mem::zeroed();
        bmi.bmiHeader.biSize = std::mem::size_of::<BITMAPINFOHEADER>() as u32;
        bmi.bmiHeader.biWidth = W;
        bmi.bmiHeader.biHeight = H;
        bmi.bmiHeader.biPlanes = 1;
        bmi.bmiHeader.biBitCount = 32;
        bmi.bmiHeader.biCompression = BI_RGB;

        let mut bits: *mut core::ffi::c_void = ptr::null_mut();
        let hbmp = CreateDIBSection(screen, &bmi, DIB_RGB_COLORS, &mut bits, ptr::null_mut(), 0);
        DeleteDC(screen);
        if hbmp.is_null() || bits.is_null() {
            return None;
        }
        let mem = CreateCompatibleDC(ptr::null_mut());
        if mem.is_null() {
            DeleteObject(hbmp as _);
            return None;
        }
        SelectObject(mem, hbmp as _);
        CTX.with(|c| {
            *c.borrow_mut() = Some(RenderCtx {
                hdc: mem as isize,
                hbmp: hbmp as isize,
                bits: bits as *mut u8,
                glass: rasterise_glass(),
            });
        });
        Some(())
    }
}

unsafe fn blit_text(base: &mut [u8], text: &str) {
    // 1-bpp mask: stable monochrome glyphs, no ClearType sub-pixel pollution.
    let mem = CreateCompatibleDC(ptr::null_mut());
    if mem.is_null() {
        return;
    }
    let hbmp = CreateBitmap(W, H, 1, 1, ptr::null_mut());
    if hbmp.is_null() {
        DeleteDC(mem);
        return;
    }
    let old_bmp = SelectObject(mem, hbmp);
    BitBlt(mem, 0, 0, W, H, ptr::null_mut(), 0, 0, 0x0100_0000); // BLACKNESS
    SetBkMode(mem, TRANSPARENT as i32);
    SetTextColor(mem, 0x00FF_FFFF);

    let font = CreateFontW(
        -18, 0, 0, 0, FW_NORMAL as i32, 0, 0, 0, DEFAULT_CHARSET as u32,
        0, 0, 1, 0, to_wide("Microsoft YaHei").as_ptr(), // NONANTIALIASED_QUALITY
    );
    let old_font = SelectObject(mem, font);

    let lines: Vec<&str> = text.split('\n').filter(|s| !s.is_empty()).take(2).collect();
    if lines.len() >= 2 {
        let mut rc1 = RECT { left: 20, top: 34, right: 150, bottom: 76 };
        let w1 = to_wide(lines[0]);
        DrawTextW(mem, w1.as_ptr(), -1, &mut rc1, DT_CENTER | DT_VCENTER | DT_SINGLELINE);
        let small = CreateFontW(
            -12, 0, 0, 0, FW_NORMAL as i32, 0, 0, 0, DEFAULT_CHARSET as u32,
            0, 0, 1, 0, to_wide("Microsoft YaHei").as_ptr(),
        );
        SelectObject(mem, small);
        let mut rc2 = RECT { left: 20, top: 74, right: 150, bottom: 104 };
        let w2 = to_wide(lines[1]);
        DrawTextW(mem, w2.as_ptr(), -1, &mut rc2, DT_CENTER | DT_VCENTER | DT_SINGLELINE);
        SelectObject(mem, old_font);
        DeleteObject(small as _);
    } else if let Some(line) = lines.first() {
        let mut rc = RECT { left: 20, top: 48, right: 150, bottom: 90 };
        let w = to_wide(line);
        DrawTextW(mem, w.as_ptr(), -1, &mut rc, DT_CENTER | DT_VCENTER | DT_SINGLELINE);
        SelectObject(mem, old_font);
    }

    let stride = ((W + 31) / 32) * 4;
    let mut mask = vec![0u8; (stride * H) as usize];
    GetBitmapBits(hbmp, (stride * H) as i32, mask.as_mut_ptr() as *mut core::ffi::c_void);
    for y in 0..H {
        let row = &mask[(y * stride) as usize..((y + 1) * stride) as usize];
        for x in 0..W {
            if (row[(x / 8) as usize] & (0x80 >> (x % 8))) == 0 {
                continue;
            }
            let dst_y = H - 1 - y; // monochrome DIB top-down; base bottom-up
            let o = ((dst_y * W + x) * 4) as usize;
            base[o] = 252;
            base[o + 1] = 254;
            base[o + 2] = 255;
            base[o + 3] = 255;
        }
    }

    SelectObject(mem, old_bmp);
    DeleteObject(hbmp as _);
    DeleteDC(mem);
    DeleteObject(font as _);
}

unsafe extern "system" fn hint_proc(hwnd: HWND, msg: u32, wp: WPARAM, lp: LPARAM) -> LRESULT {
    DefWindowProcW(hwnd, msg, wp, lp)
}

/// Creates the hidden window. Must be called from the UI thread.
pub fn create() -> Option<HWND> {
    unsafe {
        ensure_ctx()?;
        let hinst = GetModuleHandleW(ptr::null());
        let cls = to_wide(HINT_CLASS);
        let wc = WNDCLASSW {
            lpfnWndProc: Some(hint_proc),
            hInstance: hinst,
            lpszClassName: cls.as_ptr(),
            ..std::mem::zeroed()
        };
        RegisterClassW(&wc); // ERROR_CLASS_ALREADY_EXISTS is harmless here.

        let hwnd = CreateWindowExW(
            WS_EX_LAYERED | WS_EX_TRANSPARENT | WS_EX_TOPMOST | WS_EX_NOACTIVATE
                | WS_EX_TOOLWINDOW,
            cls.as_ptr(),
            to_wide("MiKVM Liquid Glass Corner").as_ptr(),
            WS_POPUP,
            0, 0, W, H,
            ptr::null_mut(), ptr::null_mut(), hinst, ptr::null(),
        );
        if hwnd.is_null() {
            return None;
        }
        HINT_HWND.store(hwnd as usize, Ordering::Release);
        Some(hwnd)
    }
}

/// Shows or hides the bloom. `left/top/size` describe the active monitor's
/// hotspot; the window is anchored at the exact monitor origin (seamless).
pub fn update(
    cursor_x: i32,
    cursor_y: i32,
    left: i32,
    top: i32,
    size: i32,
    text: &str,
    enabled: bool,
) {
    let raw = HINT_HWND.load(Ordering::Acquire);
    if raw == 0 {
        return;
    }
    let hwnd = raw as HWND;
    let inside = enabled
        && size > 0
        && cursor_x >= left
        && cursor_y >= top
        && (cursor_x - left) <= size
        && (cursor_y - top) <= size;

    unsafe {
        if !inside {
            ShowWindow(hwnd, SW_HIDE);
            return;
        }
        if ensure_ctx().is_none() {
            return;
        }

        let label = HINT_LABEL.with(|c| {
            let mut b = c.borrow_mut();
            if b.as_str() != text {
                *b = text.to_string();
            }
            b.clone()
        });

        CTX.with(|c| {
            let mut guard = c.borrow_mut();
            let ctx = match guard.as_mut() {
                Some(x) => x,
                None => return,
            };
            let buf = std::slice::from_raw_parts_mut(ctx.bits, (W * H * 4) as usize);
            buf.copy_from_slice(&ctx.glass);
            blit_text(buf, &label);

            let size_struct = SIZE { cx: W, cy: H };
            let pt = POINT { x: left, y: top }; // seamless: no margin from corner
            let src = POINT { x: 0, y: 0 };
            let blend = BLENDFUNCTION {
                BlendOp: AC_SRC_OVER as u8,
                BlendFlags: 0,
                SourceConstantAlpha: 255,
                AlphaFormat: AC_SRC_ALPHA as u8,
            };
            UpdateLayeredWindow(
                hwnd, ptr::null_mut(), &pt, &size_struct, ctx.hdc as _, &src, 0, &blend, ULW_ALPHA,
            );
        });
        ShowWindow(hwnd, SW_SHOWNA);
    }
}

pub fn destroy() {
    let raw = HINT_HWND.swap(0, Ordering::AcqRel);
    if raw != 0 {
        unsafe {
            ShowWindow(raw as HWND, SW_HIDE);
            DestroyWindow(raw as HWND);
            UnregisterClassW(to_wide(HINT_CLASS).as_ptr(), GetModuleHandleW(ptr::null()));
        }
        CTX.with(|c| *c.borrow_mut() = None);
    }
}
