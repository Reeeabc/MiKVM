use crate::config::{to_wide, DeviceStatus, SignalSource};
use crate::display::visible_work_area_for_cursor;
use crate::gdi::*;
use crate::takeover::TakeoverMode;
use std::cell::RefCell;
use std::ptr;
use std::sync::Arc;
use std::time::Instant;
use windows_sys::Win32::Foundation::{HWND, LPARAM, LRESULT, WPARAM};
const WM_MOUSELEAVE_MSG: u32 = 0x02A3;
use windows_sys::Win32::Graphics::Dwm::{DwmSetWindowAttribute, DWMWA_WINDOW_CORNER_PREFERENCE};
use windows_sys::Win32::Graphics::Gdi::{
    BeginPaint, BitBlt, CreateCompatibleBitmap, CreateCompatibleDC, DeleteDC, DeleteObject,
    EndPaint, GetDC, GetDeviceCaps, InvalidateRect, ReleaseDC, SelectObject, LOGPIXELSX,
    PAINTSTRUCT, SRCCOPY,
};
use windows_sys::Win32::Graphics::GdiPlus::{
    GdipCreateFromHDC, GdipDeleteGraphics, GdipSetSmoothingMode, GdipSetTextRenderingHint,
    SmoothingModeAntiAlias, StringAlignmentCenter, StringAlignmentFar, StringAlignmentNear,
    TextRenderingHintClearTypeGridFit,
};
use windows_sys::Win32::System::LibraryLoader::GetModuleHandleW;
use windows_sys::Win32::UI::Input::KeyboardAndMouse::{
    ReleaseCapture, SetCapture, TrackMouseEvent, TME_LEAVE, TRACKMOUSEEVENT, VK_ESCAPE,
};
use windows_sys::Win32::UI::WindowsAndMessaging::*;

pub(crate) const FLYOUT_CLASS: &str = "MiKVMFluentFlyout";
const SLIDER_THROTTLE_MS: u128 = 35;
const DWMWCP_ROUND: i32 = 2;
const TIMER_ANIM: usize = 109;
const ANIM_DURATION_MS: f32 = 135.0;
const ANIM_OFFSET_DIP: f32 = 14.0;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum FlyoutAction {
    SwitchSource(SignalSource),
    SetBacklight(i32, bool),
    SetVolume(i32),
    ToggleBlockEdgeFullscreen(bool),
    OpenSettings,
    Refresh,
    VisibilityChanged(bool),
    Exit,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum HitPart {
    None,
    StatusReconnect,
    Tile(SignalSource),
    SliderBacklight,
    SliderVolume,
    BtnSettings,
    BtnFullscreenBlock,
    BtnExit,
}

#[derive(Clone, Copy)]
struct RectF4 {
    x: f32,
    y: f32,
    w: f32,
    h: f32,
}

impl RectF4 {
    fn contains(&self, px: f32, py: f32) -> bool {
        px >= self.x && px <= self.x + self.w && py >= self.y && py <= self.y + self.h
    }
}

struct FlyoutLayout {
    s: f32,
    w: i32,
    h: i32,
    pad: f32,
    status_row: RectF4,
    tiles: [(SignalSource, &'static str, RectF4, RectF4); 4], // (src, label, full_hit, card_rect)
    bl_slider: RectF4,
    vol_slider: RectF4,
    footer_y: f32,
    btn_settings: RectF4,
    btn_fs_block: RectF4,
    btn_exit: RectF4,
}

impl FlyoutLayout {
    fn new(s: f32) -> Self {
        let w = (376.0 * s).round() as i32;
        let h = (422.0 * s).round() as i32;
        let wf = w as f32;
        let hf = h as f32;
        let pad = 20.0 * s;
        let inner_w = wf - pad * 2.0;
        let col_gap = 14.0 * s;
        let tile_w = (inner_w - col_gap) / 2.0;
        let tile_h = 78.0 * s;
        let card_h = tile_h - 26.0 * s;
        let grid_top = 84.0 * s;
        let row2 = grid_top + tile_h + 12.0 * s;

        let make_tile = |src, label, x, y| {
            (
                src,
                label,
                RectF4 { x, y, w: tile_w, h: tile_h },
                RectF4 { x, y, w: tile_w, h: card_h },
            )
        };

        let icon_w = 26.0 * s;
        let val_w = 34.0 * s;
        let slider_x = pad + icon_w + 6.0 * s;
        let slider_w = inner_w - icon_w - val_w - 12.0 * s;

        let footer_h = 52.0 * s;
        let footer_y = hf - footer_h;
        let btn_y = footer_y + 10.0 * s;
        let btn_h = 31.0 * s;

        Self {
            s,
            w,
            h,
            pad,
            status_row: RectF4 { x: pad - 6.0 * s, y: 8.0 * s, w: inner_w + 12.0 * s, h: 34.0 * s },
            tiles: [
                make_tile(SignalSource::TvSystem, "电视系统", pad, grid_top),
                make_tile(SignalSource::Dp, "电脑 DP", pad + tile_w + col_gap, grid_top),
                make_tile(SignalSource::Hdmi1, "HDMI 1", pad, row2),
                make_tile(SignalSource::Hdmi2, "HDMI 2", pad + tile_w + col_gap, row2),
            ],
            bl_slider: RectF4 { x: slider_x, y: 280.0 * s, w: slider_w, h: 26.0 * s },
            vol_slider: RectF4 { x: slider_x, y: 334.0 * s, w: slider_w, h: 26.0 * s },
            footer_y,
            btn_settings: RectF4 { x: pad, y: btn_y, w: 94.0 * s, h: btn_h },
            btn_fs_block: RectF4 { x: pad + 104.0 * s, y: btn_y, w: 156.0 * s, h: btn_h },
            btn_exit: RectF4 { x: wf - pad - 66.0 * s, y: btn_y, w: 66.0 * s, h: btn_h },
        }
    }

    fn hit_test(&self, px: f32, py: f32, can_reconnect: bool) -> HitPart {
        if can_reconnect && self.status_row.contains(px, py) {
            return HitPart::StatusReconnect;
        }
        for (src, _, hit, _) in &self.tiles {
            if hit.contains(px, py) {
                return HitPart::Tile(*src);
            }
        }
        if self.bl_slider.contains(px, py) {
            return HitPart::SliderBacklight;
        }
        if self.vol_slider.contains(px, py) {
            return HitPart::SliderVolume;
        }
        if self.btn_settings.contains(px, py) {
            return HitPart::BtnSettings;
        }
        if self.btn_fs_block.contains(px, py) {
            return HitPart::BtnFullscreenBlock;
        }
        if self.btn_exit.contains(px, py) {
            return HitPart::BtnExit;
        }
        HitPart::None
    }

    fn slider_value_from_x(&self, r: &RectF4, px: f32) -> i32 {
        let pad = 11.0 * self.s;
        let track_w = (r.w - pad * 2.0).max(1.0);
        let ratio = ((px - (r.x + pad)) / track_w).clamp(0.0, 1.0);
        (ratio * 100.0).round() as i32
    }
}

struct FlyoutState {
    hwnd: HWND,
    layout: FlyoutLayout,
    palette: ThemePalette,
    connected: bool,
    refreshing: bool,
    status_text: String,
    active_source: SignalSource,
    backlight: Option<i32>,
    volume: Option<i32>,
    block_edge_on_fullscreen: bool,
    hover: HitPart,
    pressed: HitPart,
    dragging_bl: bool,
    dragging_vol: bool,
    last_bl_emit: Option<Instant>,
    last_vol_emit: Option<Instant>,
    visible: bool,
    suppress_deactivate: bool,
    last_hidden: Option<Instant>,
    anim_start: Option<Instant>,
    anim_target_x: i32,
    anim_target_y: i32,
    anim_offset_px: i32,
    on_action: Option<Arc<dyn Fn(FlyoutAction)>>,
}

thread_local! {
    static FLYOUT_STATE: RefCell<Option<FlyoutState>> = const { RefCell::new(None) };
}

fn current_dpi_scale() -> f32 {
    unsafe {
        let hdc = GetDC(ptr::null_mut());
        let dpi = if !hdc.is_null() {
            let d = GetDeviceCaps(hdc, LOGPIXELSX as i32);
            ReleaseDC(ptr::null_mut(), hdc);
            d
        } else {
            96
        };
        (dpi as f32 / 96.0).max(1.0)
    }
}

pub fn create_flyout<F>(initial_block_edge_fs: bool, on_action: F)
where
    F: Fn(FlyoutAction) + 'static,
{
    unsafe {
        let hinst = GetModuleHandleW(ptr::null());
        let cls_w = to_wide(FLYOUT_CLASS);
        let wc = WNDCLASSW {
            style: CS_HREDRAW | CS_VREDRAW | CS_DROPSHADOW,
            lpfnWndProc: Some(flyout_wnd_proc),
            hInstance: hinst,
            hCursor: LoadCursorW(ptr::null_mut(), IDC_ARROW),
            lpszClassName: cls_w.as_ptr(),
            ..std::mem::zeroed()
        };
        RegisterClassW(&wc);

        let scale = current_dpi_scale();
        let layout = FlyoutLayout::new(scale);
        let palette = ThemePalette::current();

        let hwnd = CreateWindowExW(
            WS_EX_TOPMOST | WS_EX_TOOLWINDOW | WS_EX_LAYERED,
            cls_w.as_ptr(),
            to_wide("MiKVM").as_ptr(),
            WS_POPUP,
            0,
            0,
            layout.w,
            layout.h,
            ptr::null_mut(),
            ptr::null_mut(),
            hinst,
            ptr::null(),
        );

        let pref = DWMWCP_ROUND;
        let _ = DwmSetWindowAttribute(
            hwnd,
            DWMWA_WINDOW_CORNER_PREFERENCE as u32,
            &pref as *const i32 as *const _,
            std::mem::size_of::<i32>() as u32,
        );
        apply_dwm_dark_titlebar(hwnd, palette.dark);
        apply_dwm_border_color(hwnd, palette.dwm_border_bgr);
        SetLayeredWindowAttributes(hwnd, 0, 255, LWA_ALPHA);

        FLYOUT_STATE.with(|cell| {
            *cell.borrow_mut() = Some(FlyoutState {
                hwnd,
                layout,
                palette,
                connected: false,
                refreshing: false,
                status_text: "正在连接...".to_string(),
                active_source: SignalSource::Unknown,
                backlight: None,
                volume: None,
                block_edge_on_fullscreen: initial_block_edge_fs,
                hover: HitPart::None,
                pressed: HitPart::None,
                dragging_bl: false,
                dragging_vol: false,
                last_bl_emit: None,
                last_vol_emit: None,
                visible: false,
                suppress_deactivate: false,
                last_hidden: None,
                anim_start: None,
                anim_target_x: 0,
                anim_target_y: 0,
                anim_offset_px: 0,
                on_action: Some(Arc::new(on_action)),
            });
        });
    }
}

pub fn refresh_flyout_theme() {
    let pal = ThemePalette::current();
    let info = FLYOUT_STATE.with(|c| {
        let mut b = c.borrow_mut();
        b.as_mut().map(|st| {
            st.palette = pal;
            (st.hwnd, st.visible)
        })
    });
    if let Some((hwnd, visible)) = info {
        unsafe {
            apply_dwm_dark_titlebar(hwnd, pal.dark);
            apply_dwm_border_color(hwnd, pal.dwm_border_bgr);
            if visible {
                InvalidateRect(hwnd, ptr::null(), 0);
            }
        }
    }
}

pub fn is_flyout_visible() -> bool {
    FLYOUT_STATE.with(|c| c.borrow().as_ref().map(|s| s.visible).unwrap_or(false))
}

pub fn was_just_hidden() -> bool {
    FLYOUT_STATE.with(|c| {
        c.borrow()
            .as_ref()
            .and_then(|s| s.last_hidden)
            .map(|t| t.elapsed().as_millis() < 220)
            .unwrap_or(false)
    })
}

pub fn show_flyout_near_tray(avoid_tv_ghost: bool, tv_hint: &str, lid_open: bool) {
    let pal = ThemePalette::current();
    let (wa, scale) = visible_work_area_for_cursor(avoid_tv_ghost, tv_hint, lid_open);
    let info = FLYOUT_STATE.with(|c| {
        let mut borrow = c.borrow_mut();
        borrow.as_mut().map(|st| {
            st.palette = pal;
            if (st.layout.s - scale).abs() > 0.01 {
                st.layout = FlyoutLayout::new(scale);
            }
            st.suppress_deactivate = true;
            st.visible = true;
            (st.hwnd, st.layout.w, st.layout.h, st.layout.s)
        })
    });
    if let Some((hwnd, w, h, s)) = info {
        let (x, y, offset_px) = unsafe {
            apply_dwm_dark_titlebar(hwnd, pal.dark);
            apply_dwm_border_color(hwnd, pal.dwm_border_bgr);
            let margin = (12.0 * s).round() as i32;
            let tx = (wa.right - w - margin).max(wa.left);
            let ty = (wa.bottom - h - margin).max(wa.top);
            let off = (ANIM_OFFSET_DIP * s).round() as i32;
            SetLayeredWindowAttributes(hwnd, 0, 24, LWA_ALPHA);
            SetWindowPos(hwnd, HWND_TOPMOST, tx, ty + off, w, h, SWP_SHOWWINDOW);
            SetForegroundWindow(hwnd);
            InvalidateRect(hwnd, ptr::null(), 0);
            (tx, ty, off)
        };
        FLYOUT_STATE.with(|c| {
            if let Some(st) = c.borrow_mut().as_mut() {
                st.suppress_deactivate = false;
                st.anim_start = Some(Instant::now());
                st.anim_target_x = x;
                st.anim_target_y = y;
                st.anim_offset_px = offset_px;
            }
        });
        unsafe {
            SetTimer(hwnd, TIMER_ANIM, 15, None);
        }
        emit_action(FlyoutAction::VisibilityChanged(true));
    }
}

pub fn hide_flyout() {
    let hide_info = FLYOUT_STATE.with(|c| {
        let mut borrow = c.borrow_mut();
        if let Some(st) = borrow.as_mut() {
            if st.visible {
                let was_dragging_bl = st.dragging_bl;
                let was_dragging_vol = st.dragging_vol;
                let final_action = if was_dragging_bl {
                    st.backlight.map(|v| FlyoutAction::SetBacklight(v, true))
                } else if was_dragging_vol {
                    st.volume.map(FlyoutAction::SetVolume)
                } else {
                    None
                };
                st.visible = false;
                st.hover = HitPart::None;
                st.pressed = HitPart::None;
                st.dragging_bl = false;
                st.dragging_vol = false;
                st.anim_start = None;
                st.last_hidden = Some(Instant::now());
                return Some((st.hwnd, was_dragging_bl || was_dragging_vol, final_action));
            }
        }
        None
    });
    if let Some((hwnd, was_dragging, final_action)) = hide_info {
        unsafe {
            if was_dragging {
                ReleaseCapture();
            }
            KillTimer(hwnd, TIMER_ANIM);
            ShowWindow(hwnd, SW_HIDE);
        }
        if let Some(a) = final_action {
            emit_action(a);
        }
        emit_action(FlyoutAction::VisibilityChanged(false));
    }
}

pub fn set_flyout_refreshing(addr: &str, silent_if_connected: bool) {
    let hwnd = FLYOUT_STATE.with(|c| {
        let mut borrow = c.borrow_mut();
        if let Some(st) = borrow.as_mut() {
            if silent_if_connected && st.connected {
                return None;
            }
            st.refreshing = true;
            st.status_text = format!("正在刷新 {}...", addr);
            return Some(st.hwnd);
        }
        None
    });
    if let Some(h) = hwnd {
        unsafe { InvalidateRect(h, ptr::null(), 0); }
    }
}

fn format_connected_status(mode: TakeoverMode, src: SignalSource, addr: &str) -> String {
    match mode {
        TakeoverMode::TvFocused | TakeoverMode::TvLocked => {
            format!("控制电视中 · 当前：{}", src.label())
        }
        TakeoverMode::TvStandby => {
            format!("电视待命 (焦点在电脑) · 当前：{}", src.label())
        }
        TakeoverMode::Idle => {
            format!("已连接 {} · 当前：{}", addr, src.label())
        }
    }
}

pub fn update_flyout_status(ds: &DeviceStatus, addr: &str, mode: TakeoverMode) {
    let hwnd = FLYOUT_STATE.with(|c| {
        let mut borrow = c.borrow_mut();
        if let Some(st) = borrow.as_mut() {
            st.refreshing = false;
            st.connected = ds.connected;
            st.active_source = ds.active_source;
            st.status_text = if !ds.connected {
                format!("未连接 {}（点击重连）", addr)
            } else {
                format_connected_status(mode, ds.active_source, addr)
            };
            if let Some(b) = ds.backlight {
                if !st.dragging_bl {
                    st.backlight = Some(b);
                }
            }
            if let Some(v) = ds.volume {
                if !st.dragging_vol {
                    st.volume = Some(v);
                }
            }
            return Some(st.hwnd);
        }
        None
    });
    if let Some(h) = hwnd {
        unsafe { InvalidateRect(h, ptr::null(), 0); }
    }
}

pub fn set_flyout_source(src: SignalSource, addr: &str, mode: TakeoverMode) {
    let hwnd = FLYOUT_STATE.with(|c| {
        let mut borrow = c.borrow_mut();
        if let Some(st) = borrow.as_mut() {
            st.connected = true;
            st.refreshing = false;
            st.active_source = src;
            st.status_text = format_connected_status(mode, src, addr);
            return Some(st.hwnd);
        }
        None
    });
    if let Some(h) = hwnd {
        unsafe { InvalidateRect(h, ptr::null(), 0); }
    }
}

fn emit_action(act: FlyoutAction) {
    let cb = FLYOUT_STATE.with(|c| {
        c.borrow()
            .as_ref()
            .and_then(|s| s.on_action.as_ref().map(Arc::clone))
    });
    if let Some(f) = cb {
        f(act);
    }
}

unsafe fn paint_flyout(st: &FlyoutState, hdc: windows_sys::Win32::Graphics::Gdi::HDC) {
    let l = &st.layout;
    let s = l.s;
    let mem_dc = CreateCompatibleDC(hdc);
    let mem_bmp = CreateCompatibleBitmap(hdc, l.w, l.h);
    let old_bmp = SelectObject(mem_dc, mem_bmp);

    let mut g: *mut windows_sys::Win32::Graphics::GdiPlus::GpGraphics = ptr::null_mut();
    GdipCreateFromHDC(mem_dc, &mut g);
    GdipSetSmoothingMode(g, SmoothingModeAntiAlias);
    GdipSetTextRenderingHint(g, TextRenderingHintClearTypeGridFit);

    let p = &st.palette;

    // Background + Footer (native DWMWA_BORDER_COLOR draws the rounded 1px outer rim)
    fill_rect(g, 0.0, 0.0, l.w as f32, l.h as f32, p.surface_bg);
    fill_rect(g, 0.0, l.footer_y, l.w as f32, l.h as f32 - l.footer_y, p.footer_bg);
    draw_line(g, 0.0, l.footer_y, l.w as f32, l.footer_y, p.divider, 1.0);

    // Status row (clickable to reconnect when disconnected)
    let can_reconnect = !st.connected && !st.refreshing;
    if can_reconnect && (st.hover == HitPart::StatusReconnect || st.pressed == HitPart::StatusReconnect) {
        let bg = if st.pressed == HitPart::StatusReconnect { p.reconnect_pressed } else { p.reconnect_hover };
        fill_round_rect(g, l.status_row.x, l.status_row.y, l.status_row.w, l.status_row.h, 6.0 * s, bg);
    }
    let dot_col = if st.refreshing {
        p.status_amber
    } else if st.connected {
        p.status_green
    } else {
        p.status_red
    };
    let dot_d = 8.5 * s;
    fill_ellipse(g, l.pad, 26.0 * s - dot_d / 2.0, dot_d, dot_d, dot_col);
    draw_text(
        g,
        &st.status_text,
        l.pad + dot_d + 8.0 * s,
        10.0 * s,
        l.w as f32 - l.pad * 2.0 - dot_d - 8.0 * s,
        32.0 * s,
        12.5 * s,
        false,
        p.text_primary,
        StringAlignmentNear,
        StringAlignmentCenter,
    );
    draw_line(g, l.pad, 48.0 * s, l.w as f32 - l.pad, 48.0 * s, p.divider, 1.0);

    // Section labels
    draw_text(g, "信号源", l.pad, 56.0 * s, 100.0 * s, 20.0 * s, 12.0 * s, false, p.text_secondary, StringAlignmentNear, StringAlignmentCenter);
    draw_text(g, "背光", l.pad, 256.0 * s, 100.0 * s, 20.0 * s, 12.0 * s, false, p.text_secondary, StringAlignmentNear, StringAlignmentCenter);
    draw_text(g, "音量", l.pad, 310.0 * s, 100.0 * s, 20.0 * s, 12.0 * s, false, p.text_secondary, StringAlignmentNear, StringAlignmentCenter);

    // 2x2 Source tiles
    for (src, label, hit, card) in &l.tiles {
        let active = st.connected && st.active_source == *src;
        let hov = st.hover == HitPart::Tile(*src);
        let prs = st.pressed == HitPart::Tile(*src);
        let fill = if active {
            if hov { p.accent_hover } else { p.accent }
        } else if prs {
            p.card_pressed
        } else if hov {
            p.card_hover
        } else {
            p.card_bg
        };
        let border = if active { fill } else { p.card_border };
        let icon_col = if active { p.active_icon } else { p.text_primary };

        fill_round_rect(g, card.x, card.y, card.w, card.h, 7.0 * s, fill);
        draw_round_rect(g, card.x, card.y, card.w, card.h, 7.0 * s, border, 1.0);

        let icx = card.x + card.w / 2.0;
        let icy = card.y + card.h / 2.0;
        if *src == SignalSource::TvSystem {
            draw_tv_icon(g, icx, icy, icon_col, s);
        } else {
            draw_monitor_icon(g, icx, icy, icon_col, s);
        }

        draw_text(
            g,
            label,
            hit.x,
            card.y + card.h + 4.0 * s,
            hit.w,
            22.0 * s,
            12.2 * s,
            active,
            if active { p.accent_text } else { p.text_primary },
            StringAlignmentCenter,
            StringAlignmentCenter,
        );
    }

    // Backlight row
    draw_sun_icon(g, l.pad + 12.0 * s, l.bl_slider.y + l.bl_slider.h / 2.0, p.text_secondary, s);
    paint_slider(
        g,
        &l.bl_slider,
        st.backlight.unwrap_or(50),
        st.hover == HitPart::SliderBacklight,
        st.dragging_bl,
        p,
        s,
    );
    let bl_txt = st.backlight.map(|v| v.to_string()).unwrap_or_else(|| "--".to_string());
    draw_text(
        g,
        &bl_txt,
        l.w as f32 - l.pad - 36.0 * s,
        l.bl_slider.y,
        36.0 * s,
        l.bl_slider.h,
        12.5 * s,
        false,
        p.text_secondary,
        StringAlignmentFar,
        StringAlignmentCenter,
    );

    // Volume row
    draw_speaker_icon(g, l.pad + 12.0 * s, l.vol_slider.y + l.vol_slider.h / 2.0, p.text_secondary, s);
    paint_slider(
        g,
        &l.vol_slider,
        st.volume.unwrap_or(15),
        st.hover == HitPart::SliderVolume,
        st.dragging_vol,
        p,
        s,
    );
    let vol_txt = st.volume.map(|v| v.to_string()).unwrap_or_else(|| "--".to_string());
    draw_text(
        g,
        &vol_txt,
        l.w as f32 - l.pad - 36.0 * s,
        l.vol_slider.y,
        36.0 * s,
        l.vol_slider.h,
        12.5 * s,
        false,
        p.text_secondary,
        StringAlignmentFar,
        StringAlignmentCenter,
    );

    // Footer buttons: Settings + Fullscreen edge-block toggle + Exit
    paint_btn(g, &l.btn_settings, "ADB 设置...", st.hover == HitPart::BtnSettings, st.pressed == HitPart::BtnSettings, p, s);
    paint_toggle_btn(
        g,
        &l.btn_fs_block,
        "全屏防跨屏",
        st.block_edge_on_fullscreen,
        st.hover == HitPart::BtnFullscreenBlock,
        st.pressed == HitPart::BtnFullscreenBlock,
        p,
        s,
    );
    paint_btn(g, &l.btn_exit, "退出", st.hover == HitPart::BtnExit, st.pressed == HitPart::BtnExit, p, s);

    GdipDeleteGraphics(g);
    BitBlt(hdc, 0, 0, l.w, l.h, mem_dc, 0, 0, SRCCOPY);
    SelectObject(mem_dc, old_bmp);
    DeleteObject(mem_bmp);
    DeleteDC(mem_dc);
}

unsafe fn paint_slider(
    g: *mut windows_sys::Win32::Graphics::GdiPlus::GpGraphics,
    r: &RectF4,
    value: i32,
    hovered: bool,
    dragging: bool,
    p: &ThemePalette,
    s: f32,
) {
    let pad = 11.0 * s;
    let track_h = 4.0 * s;
    let cy = r.y + r.h / 2.0;
    let track_w = (r.w - pad * 2.0).max(1.0);
    let ratio = (value.clamp(0, 100) as f32) / 100.0;
    let tx = r.x + pad + track_w * ratio;

    fill_round_rect(g, r.x + pad, cy - track_h / 2.0, track_w, track_h, track_h / 2.0, p.track_bg);
    if tx > r.x + pad + 1.0 {
        fill_round_rect(g, r.x + pad, cy - track_h / 2.0, tx - (r.x + pad), track_h, track_h / 2.0, p.accent);
    }

    let outer_r = 9.0 * s;
    fill_ellipse(g, tx - outer_r, cy - outer_r, outer_r * 2.0, outer_r * 2.0, p.thumb_outer);
    draw_ellipse(g, tx - outer_r, cy - outer_r, outer_r * 2.0, outer_r * 2.0, p.thumb_border, 1.1);

    let inner_r = if dragging { 4.2 } else if hovered { 5.6 } else { 4.8 } * s;
    fill_ellipse(g, tx - inner_r, cy - inner_r, inner_r * 2.0, inner_r * 2.0, p.accent);
}

unsafe fn paint_btn(
    g: *mut windows_sys::Win32::Graphics::GdiPlus::GpGraphics,
    r: &RectF4,
    text: &str,
    hovered: bool,
    pressed: bool,
    p: &ThemePalette,
    s: f32,
) {
    let fill = if pressed {
        p.btn_pressed
    } else if hovered {
        p.btn_hover
    } else {
        p.btn_bg
    };
    fill_round_rect(g, r.x, r.y, r.w, r.h, 5.0 * s, fill);
    draw_round_rect(g, r.x, r.y, r.w, r.h, 5.0 * s, p.btn_border, 1.0);
    draw_text(g, text, r.x, r.y, r.w, r.h, 12.0 * s, false, p.text_primary, StringAlignmentCenter, StringAlignmentCenter);
}

unsafe fn paint_toggle_btn(
    g: *mut windows_sys::Win32::Graphics::GdiPlus::GpGraphics,
    r: &RectF4,
    text: &str,
    checked: bool,
    hovered: bool,
    pressed: bool,
    p: &ThemePalette,
    s: f32,
) {
    let fill = if pressed {
        p.btn_pressed
    } else if hovered {
        p.btn_hover
    } else {
        p.btn_bg
    };
    let border = if checked { p.accent } else { p.btn_border };
    fill_round_rect(g, r.x, r.y, r.w, r.h, 5.0 * s, fill);
    draw_round_rect(g, r.x, r.y, r.w, r.h, 5.0 * s, border, 1.0);

    // Compact Win11 pill toggle switch + label
    let pill_w = 24.0 * s;
    let pill_h = 13.0 * s;
    let pill_x = r.x + 28.0 * s;
    let pill_y = r.y + (r.h - pill_h) / 2.0;
    let pill_bg = if checked { p.accent } else { p.track_bg };
    fill_round_rect(g, pill_x, pill_y, pill_w, pill_h, pill_h / 2.0, pill_bg);

    let knob_pad = 2.0 * s;
    let knob_d = pill_h - knob_pad * 2.0;
    let knob_x = if checked {
        pill_x + pill_w - knob_pad - knob_d
    } else {
        pill_x + knob_pad
    };
    let knob_col = if checked { p.active_icon } else { p.thumb_outer };
    fill_ellipse(g, knob_x, pill_y + knob_pad, knob_d, knob_d, knob_col);

    let text_x = pill_x + pill_w + 7.0 * s;
    let text_w = (r.x + r.w - text_x - 8.0 * s).max(1.0);
    let text_col = if checked { p.accent_text } else { p.text_primary };
    draw_text(g, text, text_x, r.y, text_w, r.h, 11.8 * s, checked, text_col, StringAlignmentNear, StringAlignmentCenter);
}

unsafe extern "system" fn flyout_wnd_proc(hwnd: HWND, msg: u32, wp: WPARAM, lp: LPARAM) -> LRESULT {
    match msg {
        WM_PAINT => {
            let mut ps: PAINTSTRUCT = std::mem::zeroed();
            let hdc = BeginPaint(hwnd, &mut ps);
            FLYOUT_STATE.with(|c| {
                if let Some(st) = c.borrow().as_ref() {
                    paint_flyout(st, hdc);
                }
            });
            EndPaint(hwnd, &ps);
            0
        }
        WM_ERASEBKGND => 1,
        WM_ACTIVATE => {
            let active = (wp & 0xFFFF) as u32;
            if active == WA_INACTIVE {
                let should_hide = FLYOUT_STATE.with(|c| {
                    c.borrow().as_ref().map(|s| !s.suppress_deactivate).unwrap_or(false)
                });
                if should_hide {
                    hide_flyout();
                }
            }
            0
        }
        WM_KEYDOWN => {
            if wp as u16 == VK_ESCAPE {
                hide_flyout();
            }
            0
        }
        WM_MOUSEMOVE => {
            let px = (lp as i16) as f32;
            let py = ((lp >> 16) as i16) as f32;
            let mut tme = TRACKMOUSEEVENT {
                cbSize: std::mem::size_of::<TRACKMOUSEEVENT>() as u32,
                dwFlags: TME_LEAVE,
                hwndTrack: hwnd,
                dwHoverTime: 0,
            };
            TrackMouseEvent(&mut tme);

            let mut need_repaint = false;
            let mut action: Option<FlyoutAction> = None;
            let mut use_hand = false;
            FLYOUT_STATE.with(|c| {
                if let Some(st) = c.borrow_mut().as_mut() {
                    if st.dragging_bl {
                        let v = st
                            .layout
                            .slider_value_from_x(&st.layout.bl_slider, px)
                            .max(crate::adb::MIN_BACKLIGHT);
                        if st.backlight != Some(v) {
                            st.backlight = Some(v);
                            need_repaint = true;
                            let allow = st
                                .last_bl_emit
                                .map(|t| t.elapsed().as_millis() >= SLIDER_THROTTLE_MS)
                                .unwrap_or(true);
                            if allow {
                                st.last_bl_emit = Some(Instant::now());
                                action = Some(FlyoutAction::SetBacklight(v, false));
                            }
                        }
                    } else if st.dragging_vol {
                        let v = st.layout.slider_value_from_x(&st.layout.vol_slider, px);
                        if st.volume != Some(v) {
                            st.volume = Some(v);
                            need_repaint = true;
                            let allow = st
                                .last_vol_emit
                                .map(|t| t.elapsed().as_millis() >= SLIDER_THROTTLE_MS)
                                .unwrap_or(true);
                            if allow {
                                st.last_vol_emit = Some(Instant::now());
                                action = Some(FlyoutAction::SetVolume(v));
                            }
                        }
                    } else {
                        let can_reconnect = !st.connected && !st.refreshing;
                        let hit = st.layout.hit_test(px, py, can_reconnect);
                        if st.hover != hit {
                            st.hover = hit;
                            need_repaint = true;
                        }
                    }
                    use_hand = st.hover != HitPart::None || st.dragging_bl || st.dragging_vol;
                }
            });
            SetCursor(LoadCursorW(ptr::null_mut(), if use_hand { IDC_HAND } else { IDC_ARROW }));
            if need_repaint {
                InvalidateRect(hwnd, ptr::null(), 0);
            }
            if let Some(a) = action {
                emit_action(a);
            }
            0
        }
        WM_SETCURSOR => {
            if (lp & 0xFFFF) as u32 == HTCLIENT {
                let use_hand = FLYOUT_STATE.with(|c| {
                    c.borrow()
                        .as_ref()
                        .is_some_and(|st| st.hover != HitPart::None || st.dragging_bl || st.dragging_vol)
                });
                SetCursor(LoadCursorW(
                    ptr::null_mut(),
                    if use_hand { IDC_HAND } else { IDC_ARROW },
                ));
                return 1;
            }
            DefWindowProcW(hwnd, msg, wp, lp)
        }
        WM_MOUSELEAVE_MSG => {
            let need_repaint = FLYOUT_STATE.with(|c| {
                if let Some(st) = c.borrow_mut().as_mut() {
                    let changed = st.hover != HitPart::None
                        || (!st.dragging_bl && !st.dragging_vol && st.pressed != HitPart::None);
                    st.hover = HitPart::None;
                    if !st.dragging_bl && !st.dragging_vol {
                        st.pressed = HitPart::None;
                    }
                    return changed;
                }
                false
            });
            if need_repaint {
                InvalidateRect(hwnd, ptr::null(), 0);
            }
            0
        }
        WM_LBUTTONDOWN => {
            let px = (lp as i16) as f32;
            let py = ((lp >> 16) as i16) as f32;
            let mut capture = false;
            let mut action: Option<FlyoutAction> = None;
            FLYOUT_STATE.with(|c| {
                if let Some(st) = c.borrow_mut().as_mut() {
                    let can_reconnect = !st.connected && !st.refreshing;
                    let hit = st.layout.hit_test(px, py, can_reconnect);
                    st.pressed = hit;
                    if hit == HitPart::SliderBacklight {
                        st.dragging_bl = true;
                        capture = true;
                        let v = st
                            .layout
                            .slider_value_from_x(&st.layout.bl_slider, px)
                            .max(crate::adb::MIN_BACKLIGHT);
                        st.backlight = Some(v);
                        st.last_bl_emit = Some(Instant::now());
                        action = Some(FlyoutAction::SetBacklight(v, false));
                    } else if hit == HitPart::SliderVolume {
                        st.dragging_vol = true;
                        capture = true;
                        let v = st.layout.slider_value_from_x(&st.layout.vol_slider, px);
                        st.volume = Some(v);
                        st.last_vol_emit = Some(Instant::now());
                        action = Some(FlyoutAction::SetVolume(v));
                    }
                }
            });
            if capture {
                SetCapture(hwnd);
            }
            InvalidateRect(hwnd, ptr::null(), 0);
            if let Some(a) = action {
                emit_action(a);
            }
            0
        }
        WM_LBUTTONUP => {
            let px = (lp as i16) as f32;
            let py = ((lp >> 16) as i16) as f32;
            let mut action: Option<FlyoutAction> = None;
            let mut release_cap = false;
            let mut should_hide = false;
            FLYOUT_STATE.with(|c| {
                if let Some(st) = c.borrow_mut().as_mut() {
                    if st.dragging_bl {
                        st.dragging_bl = false;
                        release_cap = true;
                        let v = st
                            .layout
                            .slider_value_from_x(&st.layout.bl_slider, px)
                            .max(crate::adb::MIN_BACKLIGHT);
                        st.backlight = Some(v);
                        action = Some(FlyoutAction::SetBacklight(v, true));
                    } else if st.dragging_vol {
                        st.dragging_vol = false;
                        release_cap = true;
                        let v = st.layout.slider_value_from_x(&st.layout.vol_slider, px);
                        st.volume = Some(v);
                        action = Some(FlyoutAction::SetVolume(v));
                    } else {
                        let can_reconnect = !st.connected && !st.refreshing;
                        let hit = st.layout.hit_test(px, py, can_reconnect);
                        if hit == st.pressed {
                            action = match hit {
                                HitPart::StatusReconnect => Some(FlyoutAction::Refresh),
                                HitPart::Tile(src) => Some(FlyoutAction::SwitchSource(src)),
                                HitPart::BtnSettings => {
                                    should_hide = true;
                                    Some(FlyoutAction::OpenSettings)
                                }
                                HitPart::BtnFullscreenBlock => {
                                    st.block_edge_on_fullscreen = !st.block_edge_on_fullscreen;
                                    Some(FlyoutAction::ToggleBlockEdgeFullscreen(
                                        st.block_edge_on_fullscreen,
                                    ))
                                }
                                HitPart::BtnExit => {
                                    should_hide = true;
                                    Some(FlyoutAction::Exit)
                                }
                                _ => None,
                            };
                        }
                    }
                    st.pressed = HitPart::None;
                    let can_reconnect = !st.connected && !st.refreshing;
                    st.hover = st.layout.hit_test(px, py, can_reconnect);
                }
            });
            if release_cap {
                ReleaseCapture();
            }
            InvalidateRect(hwnd, ptr::null(), 0);
            if should_hide {
                hide_flyout();
            }
            if let Some(a) = action {
                emit_action(a);
            }
            0
        }
        WM_CAPTURECHANGED => {
            let (changed, final_action) = FLYOUT_STATE.with(|c| {
                if let Some(st) = c.borrow_mut().as_mut() {
                    let was_bl = st.dragging_bl;
                    let was_vol = st.dragging_vol;
                    let was = was_bl || was_vol || st.pressed != HitPart::None;
                    let act = if was_bl {
                        st.backlight.map(|v| FlyoutAction::SetBacklight(v, true))
                    } else if was_vol {
                        st.volume.map(FlyoutAction::SetVolume)
                    } else {
                        None
                    };
                    st.dragging_bl = false;
                    st.dragging_vol = false;
                    st.pressed = HitPart::None;
                    return (was, act);
                }
                (false, None)
            });
            if changed {
                InvalidateRect(hwnd, ptr::null(), 0);
            }
            if let Some(a) = final_action {
                emit_action(a);
            }
            0
        }
        WM_TIMER => {
            if wp == TIMER_ANIM {
                let frame = FLYOUT_STATE.with(|c| {
                    let mut b = c.borrow_mut();
                    let st = b.as_mut()?;
                    let start = st.anim_start?;
                    let t = (start.elapsed().as_secs_f32() * 1000.0 / ANIM_DURATION_MS).clamp(0.0, 1.0);
                    let eased = 1.0 - (1.0 - t).powi(3);
                    let cur_y = st.anim_target_y + ((1.0 - eased) * st.anim_offset_px as f32).round() as i32;
                    let alpha = (24.0 + eased * 231.0).round().clamp(0.0, 255.0) as u8;
                    let done = t >= 1.0;
                    if done {
                        st.anim_start = None;
                    }
                    Some((st.anim_target_x, cur_y, alpha, done))
                });
                if let Some((x, y, alpha, done)) = frame {
                    SetWindowPos(hwnd, ptr::null_mut(), x, y, 0, 0, SWP_NOZORDER | SWP_NOACTIVATE | SWP_NOSIZE);
                    SetLayeredWindowAttributes(hwnd, 0, alpha, LWA_ALPHA);
                    if done {
                        KillTimer(hwnd, TIMER_ANIM);
                    }
                } else {
                    KillTimer(hwnd, TIMER_ANIM);
                }
            }
            0
        }
        _ => DefWindowProcW(hwnd, msg, wp, lp),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn flyout_layout_hit_test_and_slider_bounds() {
        let lay = FlyoutLayout::new(1.0);
        // Tiles resolve cleanly by center
        let tv_cx = lay.tiles[0].2.x + lay.tiles[0].2.w * 0.5;
        let tv_cy = lay.tiles[0].2.y + lay.tiles[0].2.h * 0.5;
        assert_eq!(lay.hit_test(tv_cx, tv_cy, false), HitPart::Tile(SignalSource::TvSystem));

        // Status row only hits when disconnected & not refreshing
        let st_cx = lay.status_row.x + lay.status_row.w * 0.5;
        let st_cy = lay.status_row.y + lay.status_row.h * 0.5;
        assert_eq!(lay.hit_test(st_cx, st_cy, false), HitPart::None);
        assert_eq!(lay.hit_test(st_cx, st_cy, true), HitPart::StatusReconnect);

        // Slider x mapping clamps cleanly to 0..=100
        assert_eq!(lay.slider_value_from_x(&lay.bl_slider, lay.bl_slider.x - 50.0), 0);
        assert_eq!(
            lay.slider_value_from_x(&lay.bl_slider, lay.bl_slider.x + lay.bl_slider.w * 0.5),
            50
        );
        assert_eq!(
            lay.slider_value_from_x(&lay.bl_slider, lay.bl_slider.x + lay.bl_slider.w + 50.0),
            100
        );
    }
}
