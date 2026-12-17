//! Liquid-glass hot-corner bloom for the PC top-left corner.
//!
//! Five organic "liquid" silhouettes (style 1..=5) that pour in seamlessly from
//! beyond the top-left screen corner, using signed-distance shapes blended with
//! smooth-min (gooey metaball fusion, domain-warped ripples, tapered capsules)
//! modelled after the WebGL2 gooey lens look of bilalgursen/liquid-glass and the
//! measured rim/dispersion optics of shayann07/liquidglass:
//!   - one-pixel box-ramp coverage: clamp(0.5 - d, 0, 1)
//!   - bright inner rim with a soft tail along every free edge
//!   - staggered RGB dispersion peaks (refraction chroma split)
//!   - translucent milky body, drifting caustic light streaks, diagonal sheen
//!   - soft directional shadow + cool edge bloom
//!
//! The bloom is animated, not shown as a static sticker: hovering the corner
//! starts a liquid pour whose wobbly, finger-shaped front creeps out of the
//! corner along a smooth-max intersection with a growing radial front; while
//! visible the body keeps sloshing (pinned-corner domain warp), the caustic
//! streaks slide down the flow direction and rim glints travel around it.
//! Leaving retracts the liquid back into the corner, then hides the window.
//!
//! Text is composited with a 1-bpp monochrome mask plus a drop shadow so glyphs
//! stay crisp over the glass; it fades in once the liquid covers the label area.

use crate::config::to_wide;
use std::cell::RefCell;
use std::ptr;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::time::Instant;
use windows_sys::Win32::Foundation::{HWND, LPARAM, LRESULT, POINT, RECT, SIZE, WPARAM};
use windows_sys::Win32::Graphics::Gdi::{
    BitBlt, CreateBitmap, CreateCompatibleDC, CreateDIBSection, CreateFontW, DeleteDC,
    DeleteObject, DrawTextW, GetBitmapBits, SelectObject, SetBkMode, SetTextColor, AC_SRC_ALPHA,
    AC_SRC_OVER, BI_RGB, DIB_RGB_COLORS, BLENDFUNCTION, BITMAPINFOHEADER, BITMAPINFO,
    DEFAULT_CHARSET, DT_CENTER, DT_SINGLELINE, DT_VCENTER, TRANSPARENT,
};
use windows_sys::Win32::System::LibraryLoader::GetModuleHandleW;
use windows_sys::Win32::UI::WindowsAndMessaging::{
    CreateWindowExW, DefWindowProcW, DestroyWindow, KillTimer, RegisterClassW, SetTimer,
    ShowWindow, UnregisterClassW, UpdateLayeredWindow, SW_HIDE, SW_SHOWNA, ULW_ALPHA, WM_TIMER,
    WNDCLASSW, WS_EX_LAYERED, WS_EX_NOACTIVATE, WS_EX_TOOLWINDOW, WS_EX_TOPMOST,
    WS_EX_TRANSPARENT, WS_POPUP,
};

const HINT_CLASS: &str = "MiKVMHotCornerHint";
const W: i32 = 240;
const H: i32 = 200;
/// Right edge of the label box (left edge is 8): centre ≈ x 65, tight to the
/// top-left corner where the liquid pours in.
const TEXT_RIGHT: i32 = 122;

/// Largest corner radius any silhouette reaches; the pour front sweeps past it.
const MAX_R: f32 = 300.0;
/// Pour-in and retract durations (seconds).
const GROW_SECS: f32 = 1.00;
const RETRACT_SECS: f32 = 0.30;
/// Internal 60 Hz animation timer running while the bloom is visible.
const TIMER_ANIM: usize = 1;
const ANIM_MS: u32 = 16;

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
    static CTX: RefCell<Option<RenderCtx>> = const { RefCell::new(None) };
}

/// Animation state for the pour-in / retract / idle-flow lifecycle. Owned by
/// the UI thread (same thread that owns the layered window and its timer).
struct Anim {
    target: bool,
    grow: f32,
    t: f32,
    last: Instant,
    left: i32,
    top: i32,
    style: u8,
    label: String,
    pixels: Vec<(i32, i32)>,
    shown: bool,
    running: bool,
}

thread_local! {
    static ANIM: RefCell<Option<Anim>> = const { RefCell::new(None) };
}

// ---------------------------------------------------------------------------
// SDF helpers
// ---------------------------------------------------------------------------

#[inline]
fn smoothstep(edge0: f32, edge1: f32, x: f32) -> f32 {
    let t = ((x - edge0) / (edge1 - edge0)).clamp(0.0, 1.0);
    t * t * (3.0 - 2.0 * t)
}

#[inline]
fn sd_circle(x: f32, y: f32, cx: f32, cy: f32, r: f32) -> f32 {
    ((x - cx) * (x - cx) + (y - cy) * (y - cy)).sqrt() - r
}

/// Polynomial smooth minimum: merges two masses like surface-tension goo.
#[inline]
fn smin(a: f32, b: f32, k: f32) -> f32 {
    let h = (0.5 + 0.5 * (b - a) / k).clamp(0.0, 1.0);
    b * (1.0 - h) + a * h - k * h * (1.0 - h)
}

/// Tapered capsule (a circle sweeping from radius `ra` at A to `rb` at B).
#[inline]
fn sd_capsule(x: f32, y: f32, ax: f32, ay: f32, bx: f32, by: f32, ra: f32, rb: f32) -> f32 {
    let vx = bx - ax;
    let vy = by - ay;
    let len2 = (vx * vx + vy * vy).max(1e-4);
    let t = (((x - ax) * vx + (y - ay) * vy) / len2).clamp(0.0, 1.0);
    let px = ax + vx * t;
    let py = ay + vy * t;
    ((x - px) * (x - px) + (y - py) * (y - py)).sqrt() - (ra + (rb - ra) * t)
}

/// Signed distance (negative inside) to the liquid-glass mass for a style.
/// Coordinates are top-down window pixels, (0,0) = monitor corner.
fn blob_d(x: f32, y: f32, style: u8) -> f32 {
    match style {
        // Style 2 — 水舌拖尾: diagonal tongue with a bead chain breaking off.
        2 => {
            let mut d = sd_circle(x, y, -2.0, -2.0, 78.0);
            d = smin(d, sd_circle(x, y, 54.0, 56.0, 62.0), 40.0);
            d = smin(d, sd_circle(x, y, 106.0, 30.0, 42.0), 36.0);
            d = smin(d, sd_circle(x, y, 104.0, 88.0, 36.0), 30.0);
            d = smin(d, sd_circle(x, y, 146.0, 112.0, 20.0), 22.0);
            d = smin(d, sd_circle(x, y, 172.0, 136.0, 13.0), 16.0);
            d.min(sd_circle(x, y, 196.0, 160.0, 9.0))
                .min(sd_circle(x, y, 212.0, 182.0, 6.0))
                .min(sd_circle(x, y, 224.0, 150.0, 4.5))
        }
        // Style 3 — 波纹水洼: rippled pool, edges undulate under surface tension.
        3 => {
            let wx = x + 7.0 * (y * 0.085 + 0.7).sin() + 3.0 * (y * 0.19 + 1.3).sin();
            let wy = y + 7.0 * (x * 0.075 + 0.4).sin() + 3.0 * (x * 0.17 + 2.1).sin();
            let mut d = sd_circle(wx, wy, 50.0, 44.0, 86.0);
            d = smin(d, sd_circle(wx, wy, 124.0, 34.0, 46.0), 42.0);
            d = smin(d, sd_circle(wx, wy, 38.0, 104.0, 50.0), 40.0);
            d = smin(d, sd_circle(wx, wy, 112.0, 96.0, 34.0), 36.0);
            d
        }
        // Style 4 — 角落渗流: seepage fingers running along top and left edges.
        4 => {
            let mut d = sd_capsule(x, y, 16.0, 14.0, 154.0, 15.0, 36.0, 13.0);
            d = smin(d, sd_capsule(x, y, 15.0, 22.0, 14.0, 138.0, 34.0, 12.0), 30.0);
            d = smin(d, sd_circle(x, y, 60.0, 54.0, 84.0), 44.0);
            d = smin(d, sd_capsule(x, y, 92.0, 82.0, 142.0, 102.0, 26.0, 11.0), 28.0);
            d = smin(d, sd_circle(x, y, 160.0, 114.0, 15.0), 18.0);
            d.min(sd_circle(x, y, 184.0, 132.0, 8.0))
                .min(sd_circle(x, y, 118.0, 150.0, 10.0))
                .min(sd_circle(x, y, 62.0, 162.0, 7.0))
        }
        // Style 5 — 垂流水痕: the liquid runs down the left side in dripping streams.
        5 => {
            let mut d = sd_circle(x, y, 40.0, 30.0, 70.0);
            d = smin(d, sd_circle(x, y, 104.0, 30.0, 40.0), 34.0);
            d = smin(d, sd_capsule(x, y, 30.0, 70.0, 24.0, 172.0, 26.0, 9.0), 30.0);
            d = smin(d, sd_capsule(x, y, 84.0, 74.0, 92.0, 150.0, 18.0, 7.0), 24.0);
            d = smin(d, sd_circle(x, y, 120.0, 88.0, 30.0), 24.0);
            d.min(sd_circle(x, y, 96.0, 172.0, 6.0))
                .min(sd_circle(x, y, 150.0, 122.0, 8.0))
        }
        // Style 1 (default) — 融团流: gooey corner mass with lobes + lead droplets.
        _ => {
            let mut d = sd_circle(x, y, 46.0, 40.0, 80.0);
            d = smin(d, sd_circle(x, y, 118.0, 38.0, 46.0), 38.0);
            d = smin(d, sd_circle(x, y, 118.0, 92.0, 30.0), 26.0);
            d = smin(d, sd_circle(x, y, 32.0, 104.0, 38.0), 32.0);
            d.min(sd_circle(x, y, 170.0, 126.0, 14.0))
                .min(sd_circle(x, y, 194.0, 152.0, 8.0))
                .min(sd_circle(x, y, 150.0, 166.0, 6.0))
        }
    }
}

/// Smooth maximum (SDF intersection): keeps the pour front surface-taut.
#[inline]
fn smax(a: f32, b: f32, k: f32) -> f32 {
    -smin(-a, -b, k)
}

/// Animated SDF: sloshing body warp plus the growing pour front.
///
/// `grow` is 0..=1 (0 = nothing emerged yet, 1 = fully poured); `t` is the
/// elapsed visible time in seconds and drives every motion so frames loop-free.
/// Coordinates stay pinned at the monitor corner (0,0) so the seam never opens.
fn anim_d(x: f32, y: f32, style: u8, grow: f32, t: f32) -> f32 {
    // Pivot weight: zero at the corner, full once away from the edge, so the
    // liquid swells and sways without ever detaching from the screen corner.
    let r0 = (x * x + y * y).sqrt();
    let sw = smoothstep(0.0, 46.0, r0);
    let ph = t * 2.05;
    let xw = x
        + sw * (2.4 * (y * 0.050 + ph * 0.55).sin() + 1.2 * (y * 0.118 - ph * 0.40).sin());
    let yw = y
        + sw * (2.4 * (x * 0.050 - ph * 0.50).sin() + 1.2 * (x * 0.118 + ph * 0.36).sin());

    let mut d = blob_d(xw, yw, style);
    if grow < 1.0 {
        let g = smoothstep(0.0, 1.0, grow);
        // Integer angular frequencies keep these waves continuous at the atan2
        // branch cut (a full turn changes the phase by an integer multiple of 2π).
        let ang = yw.atan2(xw);
        // Travelling fingers: crests race ahead of the front, troughs lag behind.
        let finger = smoothstep(0.10, 0.92, (ang * 6.0 - t * 3.1 + 0.4).sin()) * 20.0;
        let wob = (6.5 * (ang * 9.0 + t * 4.2).sin()
            + 4.0 * (ang * 14.0 - t * 5.4 + 0.9).sin()
            + finger)
            * (0.20 + 0.80 * (1.0 - g));
        // Front starts slightly behind the corner and sweeps beyond MAX_R.
        let front = -26.0 + g * (MAX_R + 26.0);
        let rr = (xw * xw + yw * yw).sqrt();
        d = smax(d, rr - (front + wob), 18.0);
    }
    d
}

// ---------------------------------------------------------------------------
// Glass optics (software rasteriser, premultiplied BGRA, bottom-up)
// ---------------------------------------------------------------------------

/// Rasterise the animated glass bloom into bottom-up 32-bpp premultiplied BGRA.
fn rasterise_glass(style: u8, grow: f32, t: f32) -> Vec<u8> {
    let mut px = vec![0u8; (W * H * 4) as usize];
    rasterise_glass_into(&mut px, style, grow, t);
    px
}

fn rasterise_glass_into(px: &mut [u8], style: u8, grow: f32, t: f32) {
    let g = grow.clamp(0.0, 1.0);
    for row in 0..H {
        let y = (H - 1 - row) as f32; // DIB rows are bottom-up
        for x in 0..W {
            let xf = x as f32;
            let d = anim_d(xf, y, style, g, t);
            let idx = ((row * W + x) * 4) as usize;

            // Everything past the shadow + glow reach is fully transparent.
            if d > 30.0 {
                px[idx] = 0;
                px[idx + 1] = 0;
                px[idx + 2] = 0;
                px[idx + 3] = 0;
                continue;
            }

            if d > 1.0 {
                // Soft directional drop shadow, shifted down-right by (7, 9).
                let sd = anim_d(xf - 7.0, y - 9.0, style, g, t);
                let sh_t = (1.0 - sd / 16.0).clamp(0.0, 1.0);
                let sh_a = sh_t * sh_t * 0.44 * (1.0 - (d - 1.0) / 28.0).clamp(0.0, 1.0);
                // Cool light bloom hugging the outline.
                let glow = (-(d - 0.5) / 3.2).exp() * 0.17;

                // Composite glow over shadow (both premultiplied).
                let out_a = sh_a + glow * (1.0 - sh_a);
                let sb = 18.0 * sh_a;
                let sg = 10.0 * sh_a;
                let sr = 6.0 * sh_a;
                let gk = glow * (1.0 - sh_a);
                let ob = sb + 218.0 * gk;
                let og = sg + 188.0 * gk;
                let or = sr + 150.0 * gk;
                px[idx] = ob.clamp(0.0, 255.0) as u8;
                px[idx + 1] = og.clamp(0.0, 255.0) as u8;
                px[idx + 2] = or.clamp(0.0, 255.0) as u8;
                px[idx + 3] = (out_a * 255.0).clamp(0.0, 255.0) as u8;
                continue;
            }

            // One-pixel box-ramp coverage (matches the measured iOS outline).
            let cover = (0.5 - d).clamp(0.0, 1.0);
            let depth = (-d).max(0.0);

            // Clear liquid body: very translucent so the desktop shows through,
            // with a cool milky lift near the edge.
            let body_t = smoothstep(4.0, 72.0, depth);
            let mut r = 206.0 + (160.0 - 206.0) * body_t;
            let mut g_c = 232.0 + (194.0 - 232.0) * body_t;
            let mut b = 248.0 + (222.0 - 248.0) * body_t;

            // Refraction wall just inside the outline: a tight darker lens band
            // that separates the bright rim from the clear interior.
            let wall = (-((depth - 6.0) / 4.2).powi(2)).exp();
            let dim = 1.0 - 0.28 * wall;
            r *= dim;
            g_c *= dim;
            b *= dim;

            // Thin flowing caustic light streaks: sinuous diagonal lines that
            // slide along the flow direction (down-right) and shimmer in time.
            let flow = y - 0.60 * xf;
            let w1 = 10.0 * (xf * 0.042 + t * 0.90).sin() + 4.5 * (xf * 0.101 - t * 1.35).sin();
            let c1 = 34.0 + 13.0 * (t * 0.95).sin();
            let c2 = 78.0 + 13.0 * (t * 0.82 + 1.7).sin();
            let c3 = -12.0 + 8.0 * (t * 1.06 + 3.1).sin();
            let c4 = 122.0 + 11.0 * (t * 0.88 + 4.3).sin();
            let l1 = (-((flow - c1 + w1) / 2.6).powi(2)).exp();
            let l2 = (-((flow - c2 + w1 * 0.7) / 1.8).powi(2)).exp();
            let l3 = (-((flow - c3 + w1 * 0.45) / 1.3).powi(2)).exp();
            let l4 = (-((flow - c4 + w1 * 0.5) / 1.2).powi(2)).exp();
            let line_mask =
                smoothstep(3.0, 15.0, depth) * (1.0 - 0.55 * smoothstep(46.0, 96.0, depth));
            // Brightness pulses travelling down the streaks.
            let run = 0.72 + 0.28 * (flow * 0.045 - t * 2.6).sin();
            let caustic =
                (l1 * 0.42 + l2 * 0.34 + l3 * 0.26 + l4 * 0.18) * line_mask * run;

            // Soft diagonal sheen: light grazing a curved liquid surface, slowly
            // rocking back and forth.
            let s = xf * 0.62 + y * 0.78 + 12.0 * (t * 0.60).sin();
            let sheen = ((-((s - 62.0) / 20.0).powi(2)).exp() * 0.34
                + (-((s - 98.0) / 8.0).powi(2)).exp() * 0.22)
                * smoothstep(1.5, 13.0, depth);

            // Broad specular bloom near the corner where the liquid pours in.
            let hl = (-((xf - 22.0).powi(2) + (y - 20.0).powi(2)) / (40.0 * 40.0)).exp()
                * smoothstep(1.0, 7.0, depth)
                * (0.84 + 0.16 * (t * 2.1).sin());

            r += caustic * 172.0 + sheen * 96.0 + hl * 62.0;
            g_c += caustic * 192.0 + sheen * 104.0 + hl * 68.0;
            b += caustic * 208.0 + sheen * 112.0 + hl * 74.0;

            // Bright inner rim with a soft tail; a glint sweeps around the
            // perimeter as the liquid flows.
            let ang = y.atan2(xf);
            let glint = 0.80 + 0.20 * (ang * 5.0 - t * 2.4).sin();
            let rim = ((-(depth / 1.45).powi(2)).exp() * 0.88
                + (-(depth / 5.5).powi(2)).exp() * 0.22
                + (-((depth - 11.5) / 2.2).powi(2)).exp() * 0.20)
                * glint;
            // Chromatic dispersion: staggered R/G/B peaks near the edge.
            let dr = (-((depth - 1.2) / 1.6).powi(2)).exp();
            let dg = (-((depth - 2.4) / 1.7).powi(2)).exp();
            let db = (-((depth - 4.1) / 2.0).powi(2)).exp();
            r += rim * 170.0 + dr * 84.0;
            g_c += rim * 178.0 + dg * 60.0;
            b += rim * 190.0 + db * 112.0;

            // Mostly clear interior, denser glass near the outline.
            let a = (cover
                * (0.12 + 0.20 * (1.0 - body_t) + rim * 0.36 + wall * 0.10 + caustic * 0.24))
                .clamp(0.0, 1.0);
            let r_p = r.clamp(0.0, 255.0) * a;
            let g_p = g_c.clamp(0.0, 255.0) * a;
            let b_p = b.clamp(0.0, 255.0) * a;
            px[idx] = b_p as u8;
            px[idx + 1] = g_p as u8;
            px[idx + 2] = r_p as u8;
            px[idx + 3] = (a * 255.0) as u8;
        }
    }
}

// ---------------------------------------------------------------------------
// Crisp text via 1-bpp mask + drop shadow
// ---------------------------------------------------------------------------

/// Rasterise the two-line hint label into a 1-bpp mask and return glyph pixels
/// in top-down window coordinates.
fn build_text_pixels(text: &str) -> Vec<(i32, i32)> {
    let mut out = Vec::new();
    unsafe {
        let mem = CreateCompatibleDC(ptr::null_mut());
        if mem.is_null() {
            return out;
        }
        let hbmp = CreateBitmap(W, H, 1, 1, ptr::null_mut());
        if hbmp.is_null() {
            DeleteDC(mem);
            return out;
        }
        let old_bmp = SelectObject(mem, hbmp);
        BitBlt(mem, 0, 0, W, H, ptr::null_mut(), 0, 0, 0x0100_0000); // clear to 0
        SetBkMode(mem, TRANSPARENT as i32);
        SetTextColor(mem, 0x00FF_FFFF);

        let lines: Vec<&str> = text.split('\n').filter(|s| !s.is_empty()).take(2).collect();
        let mut draw_line = |line: &str, height: i32, weight: i32, top: i32, bottom: i32| {
            let font = CreateFontW(
                -height,
                0,
                0,
                0,
                weight,
                0,
                0,
                0,
                DEFAULT_CHARSET as u32,
                0,
                0,
                1, // NONANTIALIASED_QUALITY: clean 1-bpp glyphs
                0,
                to_wide("Microsoft YaHei").as_ptr(),
            );
            let old = SelectObject(mem, font);
            // Label sits tight against the top-left corner (not window centre).
            let mut rc = RECT {
                left: 8,
                top,
                right: TEXT_RIGHT,
                bottom,
            };
            let w = to_wide(line);
            DrawTextW(mem, w.as_ptr(), -1, &mut rc, DT_CENTER | DT_VCENTER | DT_SINGLELINE);
            SelectObject(mem, old);
            DeleteObject(font as _);
        };

        if lines.len() >= 2 {
            draw_line(lines[0], 18, 700, 14, 44);
            draw_line(lines[1], 11, 600, 42, 62);
        } else if let Some(line) = lines.first() {
            draw_line(line, 18, 700, 16, 56);
        }

        // CreateBitmap rows are WORD-aligned (not DWORD): 1-bpp stride is 16-bit based.
        let stride = ((W + 15) / 16) * 2;
        let mut mask = vec![0u8; (stride * H) as usize];
        GetBitmapBits(hbmp, (stride * H) as i32, mask.as_mut_ptr() as *mut core::ffi::c_void);
        for y in 0..H {
            let row = &mask[(y * stride) as usize..((y + 1) * stride) as usize];
            for x in 0..W {
                if (row[(x / 8) as usize] & (0x80 >> (x % 8))) != 0 {
                    out.push((x, y));
                }
            }
        }

        SelectObject(mem, old_bmp);
        DeleteObject(hbmp as _);
        DeleteDC(mem);
    }
    out
}

#[inline]
fn blend_px(px: &mut [u8], o: usize, r: f32, g: f32, b: f32, a: f32) {
    let inv = 1.0 - a;
    px[o] = (b * a + px[o] as f32 * inv).clamp(0.0, 255.0) as u8;
    px[o + 1] = (g * a + px[o + 1] as f32 * inv).clamp(0.0, 255.0) as u8;
    px[o + 2] = (r * a + px[o + 2] as f32 * inv).clamp(0.0, 255.0) as u8;
    px[o + 3] = (255.0 * a + px[o + 3] as f32 * inv).clamp(0.0, 255.0) as u8;
}

/// Paint the label shadow then the white glyphs onto a premultiplied BGRA buffer.
fn paint_text(px: &mut [u8], pixels: &[(i32, i32)], alpha: f32) {
    let alpha = alpha.clamp(0.0, 1.0);
    if alpha <= 0.0 {
        return;
    }
    for &(x, y) in pixels {
        let (dx, dy) = (x + 1, y + 2);
        if dx >= 0 && dx < W && dy >= 0 && dy < H {
            let o = (((H - 1 - dy) * W + dx) * 4) as usize;
            blend_px(px, o, 2.0, 6.0, 14.0, 0.58 * alpha);
        }
    }
    for &(x, y) in pixels {
        if x >= 0 && x < W && y >= 0 && y < H {
            let o = (((H - 1 - y) * W + x) * 4) as usize;
            blend_px(px, o, 252.0, 253.0, 255.0, alpha);
        }
    }
}

// ---------------------------------------------------------------------------
// Window lifecycle
// ---------------------------------------------------------------------------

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
                glass: vec![0u8; (W * H * 4) as usize],
            });
        });
        Some(())
    }
}

unsafe extern "system" fn hint_proc(hwnd: HWND, msg: u32, wp: WPARAM, lp: LPARAM) -> LRESULT {
    if msg == WM_TIMER && wp == TIMER_ANIM {
        anim_tick(hwnd);
        return 0;
    }
    DefWindowProcW(hwnd, msg, wp, lp)
}

/// Eased pour progress used for pixels: smoothstep so the liquid creeps out
/// slowly, runs fastest mid-pour, and settles gently when full.
#[inline]
fn ease_grow(g: f32) -> f32 {
    let x = g.clamp(0.0, 1.0);
    x * x * (3.0 - 2.0 * x)
}

/// Renders the current animation frame and presents it via the layered window.
fn render_frame(hwnd: HWND, st: &mut Anim) {
    if ensure_ctx().is_none() {
        return;
    }
    let eased = ease_grow(st.grow);
    // Glyphs fade in only after the liquid has reached the label area.
    let text_a = smoothstep(0.42, 0.88, eased);

    CTX.with(|c| {
        let mut guard = c.borrow_mut();
        let ctx = match guard.as_mut() {
            Some(x) => x,
            None => return,
        };
        rasterise_glass_into(&mut ctx.glass, st.style, eased, st.t);
        paint_text(&mut ctx.glass, &st.pixels, text_a);
        unsafe {
            let buf = std::slice::from_raw_parts_mut(ctx.bits, (W * H * 4) as usize);
            buf.copy_from_slice(&ctx.glass);

            let size_struct = SIZE { cx: W, cy: H };
            let pt = POINT { x: st.left, y: st.top }; // seamless: no margin from corner
            let src = POINT { x: 0, y: 0 };
            let blend = BLENDFUNCTION {
                BlendOp: AC_SRC_OVER as u8,
                BlendFlags: 0,
                SourceConstantAlpha: 255,
                AlphaFormat: AC_SRC_ALPHA as u8,
            };
            UpdateLayeredWindow(
                hwnd,
                ptr::null_mut(),
                &pt,
                &size_struct,
                ctx.hdc as _,
                &src,
                0,
                &blend,
                ULW_ALPHA,
            );
        }
    });

    if !st.shown {
        unsafe {
            ShowWindow(hwnd, SW_SHOWNA);
        }
        st.shown = true;
    }
}

/// 60 Hz timer body: advance the pour/retract clock, keep the idle flow alive
/// while visible, and hide + stop the timer once the liquid has retracted.
fn anim_tick(hwnd: HWND) {
    let mut stop = false;
    ANIM.with(|a| {
        let mut guard = a.borrow_mut();
        let st = match guard.as_mut() {
            Some(s) => s,
            None => return,
        };
        let now = Instant::now();
        let dt = (now - st.last).as_secs_f32().clamp(0.0, 0.05);
        st.last = now;
        st.t += dt;
        if st.target {
            st.grow = (st.grow + dt / GROW_SECS).min(1.0);
        } else {
            st.grow = (st.grow - dt / RETRACT_SECS).max(0.0);
            if st.grow <= 0.0 {
                stop = true;
                return;
            }
        }
        render_frame(hwnd, st);
    });
    if stop {
        unsafe {
            ShowWindow(hwnd, SW_HIDE);
            KillTimer(hwnd, TIMER_ANIM);
        }
        ANIM.with(|a| {
            if let Some(st) = a.borrow_mut().as_mut() {
                st.running = false;
                st.shown = false;
                st.t = 0.0;
            }
        });
    }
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
            WS_EX_LAYERED
                | WS_EX_TRANSPARENT
                | WS_EX_TOPMOST
                | WS_EX_NOACTIVATE
                | WS_EX_TOOLWINDOW,
            cls.as_ptr(),
            to_wide("MiKVM Liquid Glass Corner").as_ptr(),
            WS_POPUP,
            0,
            0,
            W,
            H,
            ptr::null_mut(),
            ptr::null_mut(),
            hinst,
            ptr::null(),
        );
        if hwnd.is_null() {
            return None;
        }
        HINT_HWND.store(hwnd as usize, Ordering::Release);
        Some(hwnd)
    }
}

/// Feed the hover state into the bloom animation. Called from the 40 ms host
/// poll: entering the hotspot starts the liquid pour, staying keeps the idle
/// flow running (60 Hz internal timer), leaving retracts and hides it.
/// `left/top/size` describe the active monitor's hotspot; the window is
/// anchored at the exact monitor origin (seamless).
/// `style` (1..=5) selects the liquid silhouette.
#[allow(clippy::too_many_arguments)]
pub fn update(
    cursor_x: i32,
    cursor_y: i32,
    left: i32,
    top: i32,
    size: i32,
    text: &str,
    style: i32,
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
    let style = style.clamp(1, 5) as u8;

    if inside && ensure_ctx().is_none() {
        return;
    }

    let mut hide_now = false;
    let mut start_timer = false;
    let mut kick = false;

    ANIM.with(|a| {
        let mut guard = a.borrow_mut();
        if guard.is_none() {
            *guard = Some(Anim {
                target: false,
                grow: 0.0,
                t: 0.0,
                last: Instant::now(),
                left,
                top,
                style,
                label: String::new(),
                pixels: Vec::new(),
                shown: false,
                running: false,
            });
        }
        let st = guard.as_mut().unwrap();
        if inside {
            st.left = left;
            st.top = top;
            st.style = style;
            if st.label != text {
                st.label.clear();
                st.label.push_str(text);
                st.pixels = build_text_pixels(text);
            }
            if !st.target {
                // Entering the hotspot (or re-entering mid-retract): pour out.
                st.target = true;
                if !st.running {
                    if st.grow <= 0.0 {
                        st.t = 0.0;
                    }
                    st.last = Instant::now();
                    st.running = true;
                    start_timer = true;
                    kick = true;
                }
            }
        } else {
            st.target = false;
            if st.grow <= 0.0 {
                if st.shown {
                    hide_now = true;
                }
                if st.running {
                    st.running = false;
                    unsafe {
                        KillTimer(hwnd, TIMER_ANIM);
                    }
                }
            } else if !st.running {
                // Mid-pour when the cursor left: keep ticking so it retracts.
                st.last = Instant::now();
                st.running = true;
                start_timer = true;
            }
        }
    });

    // Any hover update also nudges a frame, so the animation still advances
    // (at 25 fps) even if the internal timer could not be installed.
    let kick = inside;
    if start_timer {
        unsafe {
            SetTimer(hwnd, TIMER_ANIM, ANIM_MS, None);
        }
    }
    if hide_now {
        unsafe {
            ShowWindow(hwnd, SW_HIDE);
        }
    } else if kick {
        // Draw the first frame immediately instead of waiting one timer tick.
        anim_tick(hwnd);
    }
}

pub fn destroy() {
    let raw = HINT_HWND.swap(0, Ordering::AcqRel);
    if raw != 0 {
        unsafe {
            KillTimer(raw as HWND, TIMER_ANIM);
            ShowWindow(raw as HWND, SW_HIDE);
            DestroyWindow(raw as HWND);
            UnregisterClassW(to_wide(HINT_CLASS).as_ptr(), GetModuleHandleW(ptr::null()));
        }
        CTX.with(|c| *c.borrow_mut() = None);
        ANIM.with(|a| *a.borrow_mut() = None);
    }
}

// ---------------------------------------------------------------------------
// Built-in preview exporter (MIKVM_HINT_EXPORT=<dir>)
// ---------------------------------------------------------------------------

fn preview_bg(x: i32, y: i32) -> (f32, f32, f32) {
    let u = x as f32 / W as f32;
    let v = y as f32 / H as f32;
    let mut r = 28.0 + 22.0 * (1.0 - v) + 10.0 * u;
    let mut g = 34.0 + 30.0 * (1.0 - v) + 12.0 * u;
    let mut b = 44.0 + 40.0 * (1.0 - v) + 16.0 * u;
    // Simulated desktop window behind the glass (lower right) to judge refraction.
    if x > 78 && y > 118 {
        r = 58.0;
        g = 72.0;
        b = 92.0;
        if y < 131 {
            r = 92.0;
            g = 124.0;
            b = 164.0;
        }
    }
    // Warm accent (desktop icon) to reveal the tint / translucency.
    let dx = x as f32 - 205.0;
    let dy = y as f32 - 158.0;
    if dx * dx + dy * dy < 14.0 * 14.0 {
        r = 226.0;
        g = 150.0;
        b = 74.0;
    }
    (r, g, b)
}

fn write_bmp24(path: &str, rows_bottom_up: &[u8]) {
    let stride = ((W * 3 + 3) / 4) * 4;
    let img_size = stride * H;
    let file_size = 54 + img_size;
    let mut out = Vec::with_capacity(file_size as usize);
    out.extend_from_slice(b"BM");
    out.extend_from_slice(&(file_size as u32).to_le_bytes());
    out.extend_from_slice(&0u32.to_le_bytes());
    out.extend_from_slice(&54u32.to_le_bytes());
    out.extend_from_slice(&40u32.to_le_bytes());
    out.extend_from_slice(&W.to_le_bytes());
    out.extend_from_slice(&H.to_le_bytes());
    out.extend_from_slice(&1u16.to_le_bytes());
    out.extend_from_slice(&24u16.to_le_bytes());
    out.extend_from_slice(&0u32.to_le_bytes());
    out.extend_from_slice(&(img_size as u32).to_le_bytes());
    out.extend_from_slice(&2835i32.to_le_bytes());
    out.extend_from_slice(&2835i32.to_le_bytes());
    out.extend_from_slice(&0u32.to_le_bytes());
    out.extend_from_slice(&0u32.to_le_bytes());
    out.extend_from_slice(rows_bottom_up);
    let _ = std::fs::write(path, &out);
}

/// One exported frame composited over the mock desktop.
fn export_frame(path: &str, style: u8, grow: f32, t: f32, pixels: &[(i32, i32)]) {
    let mut buf = rasterise_glass(style, grow, t);
    let text_a = smoothstep(0.42, 0.88, ease_grow(grow));
    paint_text(&mut buf, pixels, text_a);
    let stride = (((W * 3 + 3) / 4) * 4) as usize;
    let mut rows = vec![0u8; stride * H as usize];
    for row in 0..H {
        let y = H - 1 - row;
        for x in 0..W {
            let o = ((row * W + x) * 4) as usize;
            let (br, bg, bb) = preview_bg(x, y);
            let a = buf[o + 3] as f32 / 255.0;
            let pb = (buf[o] as f32 + bb * (1.0 - a)).clamp(0.0, 255.0) as u8;
            let pg = (buf[o + 1] as f32 + bg * (1.0 - a)).clamp(0.0, 255.0) as u8;
            let pr = (buf[o + 2] as f32 + br * (1.0 - a)).clamp(0.0, 255.0) as u8;
            let ro = row as usize * stride + x as usize * 3;
            rows[ro] = pb;
            rows[ro + 1] = pg;
            rows[ro + 2] = pr;
        }
    }
    write_bmp24(path, &rows);
}

/// Renders all five liquid styles (with label) over a mock desktop into `dir`
/// (invoked by setting `MIKVM_HINT_EXPORT=<dir>`):
///   - `hint-style{1..5}.bmp`            fully poured idle state
///   - `hint-style{n}-f{1..5}.bmp`       five pour-in stages (grow, flow time)
pub fn export_previews(dir: &str) {
    let _ = std::fs::create_dir_all(dir);
    let base = dir.trim_end_matches(['/', '\\']);
    let pixels = build_text_pixels("回电视\n点击切换");
    let stages: [(f32, f32); 5] = [
        (0.20, 0.18),
        (0.42, 0.36),
        (0.64, 0.55),
        (0.86, 0.74),
        (1.00, 1.10),
    ];
    for style in 1..=5u8 {
        for (i, &(grow, t)) in stages.iter().enumerate() {
            let name = if i == stages.len() - 1 {
                format!("{}/hint-style{}.bmp", base, style)
            } else {
                format!("{}/hint-style{}-f{}.bmp", base, style, i + 1)
            };
            export_frame(&name, style, grow, t, &pixels);
        }
    }
}
