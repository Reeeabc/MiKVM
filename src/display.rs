use crate::config::from_wide;
use std::ptr;
use std::sync::Arc;
use windows_sys::core::GUID;
use windows_sys::Win32::Devices::Display::{
    DisplayConfigGetDeviceInfo, GetDisplayConfigBufferSizes, QueryDisplayConfig, SetDisplayConfig,
    DISPLAYCONFIG_DEVICE_INFO_GET_TARGET_NAME, DISPLAYCONFIG_MODE_INFO,
    DISPLAYCONFIG_MODE_INFO_TYPE_SOURCE, DISPLAYCONFIG_PATH_INFO,
    DISPLAYCONFIG_TARGET_DEVICE_NAME, QDC_ONLY_ACTIVE_PATHS, SDC_ALLOW_CHANGES, SDC_APPLY,
    SDC_SAVE_TO_DATABASE, SDC_TOPOLOGY_EXTEND, SDC_TOPOLOGY_INTERNAL,
    SDC_USE_SUPPLIED_DISPLAY_CONFIG,
};
use windows_sys::Win32::Foundation::{BOOL, HWND, LPARAM, POINT, RECT, WPARAM};
use windows_sys::Win32::Graphics::Dwm::{DwmGetWindowAttribute, DWMWA_CLOAKED};
use windows_sys::Win32::Graphics::Gdi::{
    GetDC, GetDeviceCaps, GetMonitorInfoW, MonitorFromPoint, MonitorFromWindow, ReleaseDC,
    HMONITOR, LOGPIXELSX, MONITORINFO, MONITOR_DEFAULTTONEAREST,
};
use windows_sys::Win32::System::Power::{
    RegisterPowerSettingNotification, UnregisterPowerSettingNotification, HPOWERNOTIFY,
    POWERBROADCAST_SETTING,
};
use windows_sys::Win32::UI::HiDpi::{GetDpiForMonitor, MDT_EFFECTIVE_DPI};
use windows_sys::Win32::UI::WindowsAndMessaging::{
    EnumWindows, GetCursorPos, GetWindowLongW, GetWindowRect, IsIconic, IsWindowVisible,
    SystemParametersInfoW, DEVICE_NOTIFY_WINDOW_HANDLE, GWL_EXSTYLE, GWL_STYLE,
    PBT_POWERSETTINGCHANGE, SPI_GETWORKAREA, WM_POWERBROADCAST, WS_CAPTION, WS_EX_NOACTIVATE,
    WS_EX_TOOLWINDOW, WS_MAXIMIZE, WS_THICKFRAME,
};

// GUID_LIDSWITCH_STATE_CHANGE: {BA3E0F4D-B817-4094-A2D1-D56379E6A0F3}
const GUID_LIDSWITCH_STATE_CHANGE: GUID = GUID {
    data1: 0xBA3E0F4D,
    data2: 0xB817,
    data3: 0x4094,
    data4: [0xA2, 0xD1, 0xD5, 0x63, 0x79, 0xE6, 0xA0, 0xF3],
};

// Xiaomi / Redmi monitor EDID manufacturer ID ("XMI" in big-endian EDID)
const EDID_MFG_XIAOMI: u16 = 0xA961;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum EdgeSide {
    Left,
    Right,
    Top,
    Bottom,
}

impl EdgeSide {
    pub fn as_str(self) -> &'static str {
        match self {
            EdgeSide::Left => "Left",
            EdgeSide::Right => "Right",
            EdgeSide::Top => "Top",
            EdgeSide::Bottom => "Bottom",
        }
    }

    pub fn parse(s: &str) -> Option<Self> {
        match s.trim().to_ascii_lowercase().as_str() {
            "left" => Some(EdgeSide::Left),
            "right" => Some(EdgeSide::Right),
            "top" | "up" => Some(EdgeSide::Top),
            "bottom" | "down" => Some(EdgeSide::Bottom),
            _ => None,
        }
    }
}

#[derive(Clone)]
pub struct MonitorDesc {
    pub is_internal: bool,
    pub rect: RECT,
    pub work_area: RECT,
    pub dpi_scale: f32,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct SeamSegment {
    pub start: i32,
    pub end: i32,
    pub seam: i32,
}

#[derive(Clone)]
pub struct DisplayTopology {
    pub visible_pc_monitors: Vec<MonitorDesc>,
    pub tv_ghost_monitor: Option<MonitorDesc>,
    pub edge_side: Option<EdgeSide>,
    pub edge_trigger_rect: Option<RECT>,
    pub edge_trigger_is_ghost: bool,
    pub seam_coord: i32,
    /// Shared overlap interval `(start, end)` bounding box along the axis parallel to the seam
    /// (`Y` for Left/Right, `X` for Top/Bottom).
    pub seam_span: (i32, i32),
    /// Disjoint, sorted, non-empty overlap segments with each segment's exact monitor seam coord.
    /// Contiguous monitors with identical `seam` merge; separated or offset monitors stay distinct.
    pub seam_segments: Vec<SeamSegment>,
    pub return_cursor_pt: POINT,
    pub pc_fence_rect: Option<RECT>,
}

pub fn merge_seam_segments(mut segs: Vec<SeamSegment>) -> Vec<SeamSegment> {
    segs.retain(|s| s.end > s.start);
    segs.sort_unstable_by_key(|s| (s.start, s.end, s.seam));
    let mut merged: Vec<SeamSegment> = Vec::with_capacity(segs.len());
    for seg in segs {
        if let Some(last) = merged.last_mut() {
            if seg.seam == last.seam && seg.start <= last.end {
                last.end = last.end.max(seg.end);
                continue;
            }
        }
        merged.push(seg);
    }
    merged
}

/// Snaps `coord` onto the nearest valid integer point inside `segments` (each half-open `[start, end)`),
/// returning `(snapped_axis_coord, matched_seam_coord)`.
pub fn snap_point_to_seam_segments(segments: &[SeamSegment], coord: i32) -> (i32, i32) {
    let mut best: Option<(i64, i32, i32)> = None;
    for seg in segments {
        if seg.end <= seg.start {
            continue;
        }
        let clamped = coord.clamp(seg.start, seg.end - 1);
        let dist = (coord as i64 - clamped as i64).abs();
        if best.map(|(d, _, _)| dist < d).unwrap_or(true) {
            best = Some((dist, clamped, seg.seam));
        }
    }
    best.map(|(_, c, seam)| (c, seam))
        .unwrap_or((coord, segments.first().map(|s| s.seam).unwrap_or(0)))
}

fn map_ratio_to_segments(segments: &[SeamSegment], ratio_10k: usize) -> (i32, i32) {
    let ratio = (ratio_10k.min(10000) as f32) / 10000.0;
    let first_start = segments.first().map(|s| s.start).unwrap_or(0);
    let last_end = segments.last().map(|s| s.end).unwrap_or(first_start + 1);
    let total_len = (last_end - first_start).max(1);
    let raw_pos = first_start + (total_len as f32 * ratio).round() as i32;

    let mut best: Option<(i64, i32, i32)> = None;
    for seg in segments {
        if seg.end <= seg.start {
            continue;
        }
        let seg_len = (seg.end - seg.start).max(1);
        let margin = (seg_len / 4).min(8);
        let lo = seg.start + margin;
        let hi = (seg.end - margin).min(seg.end - 1).max(lo);
        let clamped = raw_pos.clamp(lo, hi);
        let dist = (raw_pos as i64 - clamped as i64).abs();
        if best.map(|(d, _, _)| dist < d).unwrap_or(true) {
            best = Some((dist, clamped, seg.seam));
        }
    }
    best.map(|(_, c, seam)| (c, seam))
        .unwrap_or((raw_pos, segments.first().map(|s| s.seam).unwrap_or(0)))
}

impl DisplayTopology {
    pub fn has_visible_pc(&self) -> bool {
        !self.visible_pc_monitors.is_empty()
    }

    /// Maps a normalized TV-edge ratio (`0..=10000`) back onto a visible PC monitor point
    /// along the actual shared overlap segments (`seam_segments`), never landing in a gap.
    pub fn point_on_pc_edge(&self, ratio_10k: usize) -> POINT {
        let fallback_rect = self
            .pc_fence_rect
            .or_else(|| self.visible_pc_monitors.first().map(|m| m.rect));
        let Some(def_r) = fallback_rect else {
            return self.return_cursor_pt;
        };
        let side = self.edge_side.unwrap_or(EdgeSide::Left);
        let fallback_seg = if self.seam_span.1 > self.seam_span.0 {
            SeamSegment {
                start: self.seam_span.0,
                end: self.seam_span.1,
                seam: self.seam_coord,
            }
        } else {
            let (s, e) = match side {
                EdgeSide::Left | EdgeSide::Right => (def_r.top, def_r.bottom),
                EdgeSide::Top | EdgeSide::Bottom => (def_r.left, def_r.right),
            };
            SeamSegment {
                start: s,
                end: e,
                seam: self.seam_coord,
            }
        };
        let (pos, matched_seam) = if self.seam_segments.is_empty() {
            map_ratio_to_segments(&[fallback_seg], ratio_10k)
        } else {
            map_ratio_to_segments(&self.seam_segments, ratio_10k)
        };

        let target_rect = self
            .visible_pc_monitors
            .iter()
            .find(|m| match side {
                EdgeSide::Left => {
                    (m.rect.left - matched_seam).abs() <= 4
                        && pos >= m.rect.top
                        && pos < m.rect.bottom
                }
                EdgeSide::Right => {
                    ((m.rect.right - 1) - matched_seam).abs() <= 4
                        && pos >= m.rect.top
                        && pos < m.rect.bottom
                }
                EdgeSide::Top => {
                    (m.rect.top - matched_seam).abs() <= 4
                        && pos >= m.rect.left
                        && pos < m.rect.right
                }
                EdgeSide::Bottom => {
                    ((m.rect.bottom - 1) - matched_seam).abs() <= 4
                        && pos >= m.rect.left
                        && pos < m.rect.right
                }
            })
            .map(|m| m.rect)
            .unwrap_or(def_r);

        match side {
            EdgeSide::Left => POINT {
                x: (target_rect.left + 14).min(target_rect.right - 1).max(target_rect.left),
                y: pos.clamp(target_rect.top, (target_rect.bottom - 1).max(target_rect.top)),
            },
            EdgeSide::Right => POINT {
                x: (target_rect.right - 15).max(target_rect.left).min(target_rect.right - 1),
                y: pos.clamp(target_rect.top, (target_rect.bottom - 1).max(target_rect.top)),
            },
            EdgeSide::Top => POINT {
                x: pos.clamp(target_rect.left, (target_rect.right - 1).max(target_rect.left)),
                y: (target_rect.top + 14).min(target_rect.bottom - 1).max(target_rect.top),
            },
            EdgeSide::Bottom => POINT {
                x: pos.clamp(target_rect.left, (target_rect.right - 1).max(target_rect.left)),
                y: (target_rect.bottom - 15).max(target_rect.top).min(target_rect.bottom - 1),
            },
        }
    }
}

fn is_internal_tech(tech: i32) -> bool {
    let u = tech as u32;
    // DISPLAYCONFIG_OUTPUT_TECHNOLOGY_INTERNAL = 0x80000000
    // DISPLAYCONFIG_OUTPUT_TECHNOLOGY_LVDS = 6
    // DISPLAYCONFIG_OUTPUT_TECHNOLOGY_DISPLAYPORT_EMBEDDED = 11
    // DISPLAYCONFIG_OUTPUT_TECHNOLOGY_UDI_EMBEDDED = 13
    (u & 0x8000_0000) != 0 || u == 6 || u == 11 || u == 13
}

fn monitor_work_and_dpi(rect: RECT) -> (RECT, f32) {
    unsafe {
        let center = POINT {
            x: rect.left + (rect.right - rect.left) / 2,
            y: rect.top + (rect.bottom - rect.top) / 2,
        };
        let hmon = MonitorFromPoint(center, MONITOR_DEFAULTTONEAREST);
        let mut wa = rect;
        let mut scale = 1.0f32;
        if !hmon.is_null() {
            let mut mi: MONITORINFO = std::mem::zeroed();
            mi.cbSize = std::mem::size_of::<MONITORINFO>() as u32;
            if GetMonitorInfoW(hmon, &mut mi) != 0 {
                wa = mi.rcWork;
            }
            scale = dpi_scale_for_monitor(hmon);
        }
        (wa, scale)
    }
}

fn dpi_scale_for_monitor(hmon: HMONITOR) -> f32 {
    unsafe {
        if !hmon.is_null() {
            let mut dpix: u32 = 96;
            let mut dpiy: u32 = 96;
            if GetDpiForMonitor(hmon, MDT_EFFECTIVE_DPI, &mut dpix, &mut dpiy) == 0 && dpix >= 96 {
                return (dpix as f32 / 96.0).max(1.0);
            }
        }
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

pub(crate) struct RawTarget {
    pub(crate) source_key: (u32, i32, u32),
    pub(crate) friendly_name: String,
    pub(crate) edid_mfg: u16,
    pub(crate) edid_product: u16,
    pub(crate) is_internal: bool,
    pub(crate) rect: RECT,
}

fn query_active_display_config() -> Option<(Vec<DISPLAYCONFIG_PATH_INFO>, Vec<DISPLAYCONFIG_MODE_INFO>)> {
    const ERROR_INSUFFICIENT_BUFFER: u32 = 122;
    unsafe {
        for _ in 0..3 {
            let mut path_count: u32 = 0;
            let mut mode_count: u32 = 0;
            if GetDisplayConfigBufferSizes(QDC_ONLY_ACTIVE_PATHS, &mut path_count, &mut mode_count) != 0
                || path_count == 0
            {
                return None;
            }
            let mut paths = vec![std::mem::zeroed::<DISPLAYCONFIG_PATH_INFO>(); path_count as usize];
            let mut modes = vec![std::mem::zeroed::<DISPLAYCONFIG_MODE_INFO>(); mode_count as usize];
            let rc = QueryDisplayConfig(
                QDC_ONLY_ACTIVE_PATHS,
                &mut path_count,
                paths.as_mut_ptr(),
                &mut mode_count,
                modes.as_mut_ptr(),
                ptr::null_mut(),
            );
            if rc == 0 {
                paths.truncate(path_count as usize);
                modes.truncate(mode_count as usize);
                return Some((paths, modes));
            }
            if rc != ERROR_INSUFFICIENT_BUFFER {
                return None;
            }
        }
    }
    None
}

fn query_active_targets() -> Vec<RawTarget> {
    let Some((paths, modes)) = query_active_display_config() else {
        return Vec::new();
    };
    unsafe {
        let mut out = Vec::with_capacity(paths.len());
        for p in &paths {
            let mode_idx = p.sourceInfo.Anonymous.modeInfoIdx as usize;
            if mode_idx >= modes.len()
                || modes[mode_idx].infoType != DISPLAYCONFIG_MODE_INFO_TYPE_SOURCE
            {
                continue;
            }
            let sm = modes[mode_idx].Anonymous.sourceMode;
            let rect = RECT {
                left: sm.position.x,
                top: sm.position.y,
                right: sm.position.x + sm.width as i32,
                bottom: sm.position.y + sm.height as i32,
            };

            let mut tgt_name: DISPLAYCONFIG_TARGET_DEVICE_NAME = std::mem::zeroed();
            tgt_name.header.r#type = DISPLAYCONFIG_DEVICE_INFO_GET_TARGET_NAME;
            tgt_name.header.size = std::mem::size_of::<DISPLAYCONFIG_TARGET_DEVICE_NAME>() as u32;
            tgt_name.header.adapterId = p.targetInfo.adapterId;
            tgt_name.header.id = p.targetInfo.id;
            let _ = DisplayConfigGetDeviceInfo(&mut tgt_name.header);
            let friendly_name = from_wide(&tgt_name.monitorFriendlyDeviceName);

            let source_key = (
                p.sourceInfo.adapterId.LowPart,
                p.sourceInfo.adapterId.HighPart,
                p.sourceInfo.id,
            );
            out.push(RawTarget {
                source_key,
                friendly_name,
                edid_mfg: tgt_name.edidManufactureId,
                edid_product: tgt_name.edidProductCodeId,
                is_internal: is_internal_tech(p.targetInfo.outputTechnology),
                rect,
            });
        }
        out
    }
}

fn rect_key(r: RECT) -> (i32, i32, i32, i32) {
    (r.left, r.top, r.right, r.bottom)
}

pub fn rects_overlap(a: RECT, b: RECT) -> bool {
    a.left < b.right && a.right > b.left && a.top < b.bottom && a.bottom > b.top
}

fn classify_tv_targets(raw: &[RawTarget], tv_hint: &str) -> Vec<bool> {
    let hint_lower = tv_hint.trim().to_ascii_lowercase();
    let mut flags = vec![false; raw.len()];

    // Pass 1: explicit TvMonitorHint match on external displays takes strict precedence
    // (avoids wiping a second Xiaomi/Redmi PC monitor when a specific hint is configured).
    if !hint_lower.is_empty() {
        let mut matched_hint = false;
        for (i, t) in raw.iter().enumerate() {
            if t.is_internal {
                continue;
            }
            let fname_lower = t.friendly_name.to_ascii_lowercase();
            if !fname_lower.is_empty() && fname_lower.contains(&hint_lower) {
                flags[i] = true;
                matched_hint = true;
            }
        }
        if matched_hint {
            return flags;
        }
    }

    // Pass 2: Xiaomi/Redmi EDID or friendly-name heuristics (external displays only —
    // never misclassify a Xiaomi/Redmi laptop's built-in eDP panel as the external TV).
    for (i, t) in raw.iter().enumerate() {
        if t.is_internal {
            continue;
        }
        let fname_lower = t.friendly_name.to_ascii_lowercase();
        if t.edid_mfg == EDID_MFG_XIAOMI
            || fname_lower.contains("mi monitor")
            || fname_lower.contains("redmi")
            || fname_lower.contains("xiaomi")
            || fname_lower.contains("mitv")
        {
            flags[i] = true;
        }
    }
    // Do NOT guess an unmatched sole external display as the TV: on a laptop + ordinary
    // non-Xiaomi external monitor using MiKVM over Wi-Fi ADB with a separate TV, guessing would
    // classify the real PC monitor as an invisible ghost TV screen and cover it with a topmost
    // edge-trigger window. Non-Xiaomi wired smart monitors remain supported via explicit `TvMonitorHint`.
    flags
}

/// Finds the desktop rectangle of the target Xiaomi/Redmi monitor across Extend, Duplicate,
/// and Second-screen-only topologies (used by rootless DDC/CI brightness control).
pub fn find_tv_monitor_rect(tv_hint: &str) -> Option<RECT> {
    let raw = query_active_targets();
    ddc_target_rect(&raw, tv_hint)
}

fn ddc_target_rect(raw: &[RawTarget], tv_hint: &str) -> Option<RECT> {
    let flags = classify_tv_targets(raw, tv_hint);
    let selected = &raw[flags.iter().position(|&matched| matched)?];
    // XMI27B3 (2025) and XMI3009 (2026): a successful VCP write is not reliable
    // evidence of a backlight change. Dxva2 opens the entire cloned surface, so
    // decline it as a whole and never silently pick a different monitor.
    for t in raw {
        if t.source_key != selected.source_key && rect_key(t.rect) != rect_key(selected.rect) {
            continue;
        }
        if (t.edid_mfg == EDID_MFG_XIAOMI && matches!(t.edid_product, 0x27B3 | 0x3009))
            || t.friendly_name.to_ascii_lowercase().contains("redmi g pro 27u")
        {
            return None;
        }
    }
    Some(selected.rect)
}

pub(crate) fn resolve_topology_from_targets(
    raw: &[RawTarget],
    tv_hint: &str,
    lid_open: bool,
    fallback_side: EdgeSide,
    work_dpi: impl Fn(RECT) -> (RECT, f32),
) -> DisplayTopology {
    let is_tv_flags = classify_tv_targets(raw, tv_hint);

    // Group targets sharing the same desktop surface:
    // - same `source_key` (single-GPU Clone/Duplicate), OR
    // - identical desktop `RECT` (cross-GPU iGPU+dGPU Optimus/MUXless Clone/Duplicate).
    let mut groups: Vec<Vec<usize>> = Vec::new();
    for (idx, t) in raw.iter().enumerate() {
        let rk = rect_key(t.rect);
        if let Some(group) = groups.iter_mut().find(|g| {
            g.iter()
                .any(|&j| raw[j].source_key == t.source_key || rect_key(raw[j].rect) == rk)
        }) {
            group.push(idx);
        } else {
            groups.push(vec![idx]);
        }
    }

    let mut visible_pc_monitors: Vec<MonitorDesc> = Vec::new();
    let mut tv_ghost_monitor: Option<MonitorDesc> = None;

    for group in groups {
        let visible_non_tv = group
            .iter()
            .copied()
            .find(|&idx| !is_tv_flags[idx] && !(raw[idx].is_internal && !lid_open));
        let tv_idx = group.iter().copied().find(|&idx| is_tv_flags[idx]);

        if let Some(idx) = visible_non_tv {
            let rep = &raw[idx];
            let (work_area, dpi_scale) = work_dpi(rep.rect);
            visible_pc_monitors.push(MonitorDesc {
                is_internal: rep.is_internal,
                rect: rep.rect,
                work_area,
                dpi_scale,
            });
        } else if let Some(idx) = tv_idx {
            let rep = &raw[idx];
            tv_ghost_monitor = Some(MonitorDesc {
                is_internal: false,
                rect: rep.rect,
                work_area: rep.rect,
                dpi_scale: 1.0,
            });
        }
    }

    // Defensive guard: a cloned TV surface overlapping a visible PC monitor is never a ghost screen.
    if let Some(ref tv) = tv_ghost_monitor {
        if visible_pc_monitors.iter().any(|pc| rects_overlap(pc.rect, tv.rect)) {
            tv_ghost_monitor = None;
        }
    }

    build_display_topology(visible_pc_monitors, tv_ghost_monitor, fallback_side)
}

pub fn query_display_topology(
    tv_hint: &str,
    lid_open: bool,
    fallback_side: EdgeSide,
) -> DisplayTopology {
    let raw = query_active_targets();
    resolve_topology_from_targets(&raw, tv_hint, lid_open, fallback_side, monitor_work_and_dpi)
}

fn build_display_topology(
    visible_pc_monitors: Vec<MonitorDesc>,
    tv_ghost_monitor: Option<MonitorDesc>,
    fallback_side: EdgeSide,
) -> DisplayTopology {
    // Compute edge trigger geometry, actual overlap seam span & safe return cursor position
    let mut edge_side = None;
    let mut edge_trigger_rect = None;
    let mut edge_trigger_is_ghost = false;
    let mut seam_coord = 0;
    let mut seam_span = (0, 0);
    let mut seam_segments: Vec<SeamSegment> = Vec::new();
    let mut return_cursor_pt = POINT { x: 100, y: 100 };
    let mut pc_fence_rect = None;

    if !visible_pc_monitors.is_empty() {
        if let Some(ref tv) = tv_ghost_monitor {
            // Find the visible PC monitor adjacent to the TV ghost screen
            let mut best: Option<(&MonitorDesc, EdgeSide, i32)> = None;
            for pc in &visible_pc_monitors {
                let v_ov = (pc.rect.bottom.min(tv.rect.bottom) - pc.rect.top.max(tv.rect.top)).max(0);
                let h_ov = (pc.rect.right.min(tv.rect.right) - pc.rect.left.max(tv.rect.left)).max(0);
                if (tv.rect.right - pc.rect.left).abs() <= 4 && v_ov > 0 {
                    if best.map(|b| v_ov > b.2).unwrap_or(true) {
                        best = Some((pc, EdgeSide::Left, v_ov));
                    }
                } else if (pc.rect.right - tv.rect.left).abs() <= 4 && v_ov > 0 {
                    if best.map(|b| v_ov > b.2).unwrap_or(true) {
                        best = Some((pc, EdgeSide::Right, v_ov));
                    }
                } else if (tv.rect.bottom - pc.rect.top).abs() <= 4 && h_ov > 0 {
                    if best.map(|b| h_ov > b.2).unwrap_or(true) {
                        best = Some((pc, EdgeSide::Top, h_ov));
                    }
                } else if (pc.rect.bottom - tv.rect.top).abs() <= 4 && h_ov > 0 {
                    if best.map(|b| h_ov > b.2).unwrap_or(true) {
                        best = Some((pc, EdgeSide::Bottom, h_ov));
                    }
                }
            }

            let had_touching_seam = best.is_some();
            let (adj_pc, side) = if let Some((pc, s, _)) = best {
                (pc, s)
            } else {
                // Fallback relative center comparison
                let pc = &visible_pc_monitors[0];
                let pc_cx = (pc.rect.left + pc.rect.right) / 2;
                let tv_cx = (tv.rect.left + tv.rect.right) / 2;
                let s = if tv_cx < pc_cx { EdgeSide::Left } else { EdgeSide::Right };
                (pc, s)
            };

            seam_coord = match side {
                EdgeSide::Left => adj_pc.rect.left,
                EdgeSide::Right => adj_pc.rect.right - 1,
                EdgeSide::Top => adj_pc.rect.top,
                EdgeSide::Bottom => adj_pc.rect.bottom - 1,
            };

            // Compute exact overlap intervals along the seam, preserving each monitor's exact seam
            // coordinate (handles both gaps and 1..4px edge tolerances between adjacent PC monitors).
            let mut raw_segs: Vec<SeamSegment> = Vec::new();
            if had_touching_seam {
                for pc in &visible_pc_monitors {
                    let touches = match side {
                        EdgeSide::Left => (tv.rect.right - pc.rect.left).abs() <= 4,
                        EdgeSide::Right => (pc.rect.right - tv.rect.left).abs() <= 4,
                        EdgeSide::Top => (tv.rect.bottom - pc.rect.top).abs() <= 4,
                        EdgeSide::Bottom => (pc.rect.bottom - tv.rect.top).abs() <= 4,
                    };
                    if !touches {
                        continue;
                    }
                    let (ov_start, ov_end) = match side {
                        EdgeSide::Left | EdgeSide::Right => {
                            (pc.rect.top.max(tv.rect.top), pc.rect.bottom.min(tv.rect.bottom))
                        }
                        EdgeSide::Top | EdgeSide::Bottom => {
                            (pc.rect.left.max(tv.rect.left), pc.rect.right.min(tv.rect.right))
                        }
                    };
                    let pc_seam = match side {
                        EdgeSide::Left => pc.rect.left,
                        EdgeSide::Right => pc.rect.right - 1,
                        EdgeSide::Top => pc.rect.top,
                        EdgeSide::Bottom => pc.rect.bottom - 1,
                    };
                    if ov_end > ov_start {
                        raw_segs.push(SeamSegment {
                            start: ov_start,
                            end: ov_end,
                            seam: pc_seam,
                        });
                    }
                }
            }

            seam_segments = merge_seam_segments(raw_segs);
            if seam_segments.is_empty() {
                let (s, e) = match side {
                    EdgeSide::Left | EdgeSide::Right => (adj_pc.rect.top, adj_pc.rect.bottom),
                    EdgeSide::Top | EdgeSide::Bottom => (adj_pc.rect.left, adj_pc.rect.right),
                };
                seam_segments.push(SeamSegment {
                    start: s,
                    end: e,
                    seam: seam_coord,
                });
            }
            seam_span = (
                seam_segments.first().map(|s| s.start).unwrap_or(0),
                seam_segments.last().map(|s| s.end).unwrap_or(0),
            );

            edge_side = Some(side);
            // Cover the ENTIRE invisible ghost TV monitor so even ultra-fast mouse flicks can't jump over it!
            edge_trigger_rect = Some(tv.rect);
            edge_trigger_is_ghost = true;
            // Only fence ClipCursor when there is a single visible PC monitor; on 3+ monitor setups
            // fencing a single PC monitor would trap the user out of their other visible PC screens.
            pc_fence_rect = if visible_pc_monitors.len() == 1 {
                Some(adj_pc.rect)
            } else {
                None
            };
        } else {
            // PC screen only / Duplicate / wireless TV with no active video path: no ghost screen
            // exists, so place a 2px strip on the OUTERMOST visible PC monitor in `fallback_side`
            // (never on an interior seam between two real PC monitors).
            let pc = match fallback_side {
                EdgeSide::Left => visible_pc_monitors
                    .iter()
                    .min_by_key(|m| m.rect.left)
                    .unwrap_or(&visible_pc_monitors[0]),
                EdgeSide::Right => visible_pc_monitors
                    .iter()
                    .max_by_key(|m| m.rect.right)
                    .unwrap_or(&visible_pc_monitors[0]),
                EdgeSide::Top => visible_pc_monitors
                    .iter()
                    .min_by_key(|m| m.rect.top)
                    .unwrap_or(&visible_pc_monitors[0]),
                EdgeSide::Bottom => visible_pc_monitors
                    .iter()
                    .max_by_key(|m| m.rect.bottom)
                    .unwrap_or(&visible_pc_monitors[0]),
            };
            edge_side = Some(fallback_side);
            edge_trigger_is_ghost = false;
            pc_fence_rect = None; // No ghost monitor to fall into!

            let (trig, seam, span, ret_pt) = match fallback_side {
                EdgeSide::Left => (
                    RECT { left: pc.rect.left, top: pc.rect.top, right: pc.rect.left + 2, bottom: pc.rect.bottom },
                    pc.rect.left,
                    (pc.rect.top, pc.rect.bottom),
                    POINT { x: pc.rect.left + 12, y: (pc.rect.top + pc.rect.bottom) / 2 },
                ),
                EdgeSide::Right => (
                    RECT { left: pc.rect.right - 2, top: pc.rect.top, right: pc.rect.right, bottom: pc.rect.bottom },
                    pc.rect.right - 1,
                    (pc.rect.top, pc.rect.bottom),
                    POINT { x: pc.rect.right - 13, y: (pc.rect.top + pc.rect.bottom) / 2 },
                ),
                EdgeSide::Top => (
                    RECT { left: pc.rect.left, top: pc.rect.top, right: pc.rect.right, bottom: pc.rect.top + 2 },
                    pc.rect.top,
                    (pc.rect.left, pc.rect.right),
                    POINT { x: (pc.rect.left + pc.rect.right) / 2, y: pc.rect.top + 12 },
                ),
                EdgeSide::Bottom => (
                    RECT { left: pc.rect.left, top: pc.rect.bottom - 2, right: pc.rect.right, bottom: pc.rect.bottom },
                    pc.rect.bottom - 1,
                    (pc.rect.left, pc.rect.right),
                    POINT { x: (pc.rect.left + pc.rect.right) / 2, y: pc.rect.bottom - 13 },
                ),
            };
            edge_trigger_rect = Some(trig);
            seam_coord = seam;
            seam_span = span;
            seam_segments = vec![SeamSegment {
                start: span.0,
                end: span.1,
                seam,
            }];
            return_cursor_pt = ret_pt;
        }
    }

    let mut topo = DisplayTopology {
        visible_pc_monitors,
        tv_ghost_monitor,
        edge_side,
        edge_trigger_rect,
        edge_trigger_is_ghost,
        seam_coord,
        seam_span,
        seam_segments,
        return_cursor_pt,
        pc_fence_rect,
    };
    if topo.edge_trigger_is_ghost {
        topo.return_cursor_pt = topo.point_on_pc_edge(5000);
    }
    topo
}

pub fn rect_contains(r: &RECT, x: i32, y: i32) -> bool {
    x >= r.left && x < r.right && y >= r.top && y < r.bottom
}

/// Returns `(work_area, dpi_scale)` for the best visible PC monitor near the cursor.
/// When `avoid_tv_ghost` is true, ensures popups/flyouts NEVER land on the invisible 27U ghost primary monitor!
pub fn visible_work_area_for_cursor(
    avoid_tv_ghost: bool,
    tv_hint: &str,
    lid_open: bool,
) -> (RECT, f32) {
    unsafe {
        let mut pt: POINT = std::mem::zeroed();
        GetCursorPos(&mut pt);

        if avoid_tv_ghost {
            let topo = query_display_topology(tv_hint, lid_open, EdgeSide::Left);
            if !topo.visible_pc_monitors.is_empty() {
                if let Some(m) = topo
                    .visible_pc_monitors
                    .iter()
                    .find(|m| rect_contains(&m.rect, pt.x, pt.y))
                {
                    return (m.work_area, m.dpi_scale);
                }
                let m = &topo.visible_pc_monitors[0];
                return (m.work_area, m.dpi_scale);
            }
        }

        let hmon = MonitorFromPoint(pt, MONITOR_DEFAULTTONEAREST);
        if !hmon.is_null() {
            let mut mi: MONITORINFO = std::mem::zeroed();
            mi.cbSize = std::mem::size_of::<MONITORINFO>() as u32;
            if GetMonitorInfoW(hmon, &mut mi) != 0 {
                return (mi.rcWork, dpi_scale_for_monitor(hmon));
            }
        }

        let mut wa: RECT = std::mem::zeroed();
        SystemParametersInfoW(SPI_GETWORKAREA, 0, &mut wa as *mut _ as *mut _, 0);
        (wa, dpi_scale_for_monitor(ptr::null_mut()))
    }
}

pub fn is_window_cloaked(hwnd: HWND) -> bool {
    if hwnd.is_null() {
        return false;
    }
    let mut cloaked: u32 = 0;
    unsafe {
        let hr = DwmGetWindowAttribute(
            hwnd,
            DWMWA_CLOAKED as u32,
            &mut cloaked as *mut u32 as *mut _,
            std::mem::size_of::<u32>() as u32,
        );
        hr == 0 && cloaked != 0
    }
}

pub fn window_class_name(hwnd: HWND) -> String {
    if hwnd.is_null() {
        return String::new();
    }
    unsafe {
        let mut cls = [0u16; 64];
        let n = windows_sys::Win32::UI::WindowsAndMessaging::GetClassNameW(
            hwnd,
            cls.as_mut_ptr(),
            cls.len() as i32,
        );
        if n > 0 {
            from_wide(&cls[..n as usize])
        } else {
            String::new()
        }
    }
}

fn is_shell_or_internal_class(name: &str) -> bool {
    matches!(
        name,
        "Progman"
            | "WorkerW"
            | "Shell_TrayWnd"
            | "Shell_SecondaryTrayWnd"
            | "Windows.UI.Core.CoreWindow"
            | crate::flyout::FLYOUT_CLASS
            | crate::takeover::EDGE_CLASS
            | crate::HOST_CLASS
    )
}

pub fn is_valid_focusable_pc_window(hwnd: HWND, tv_ghost: Option<RECT>) -> bool {
    if hwnd.is_null() {
        return false;
    }
    unsafe {
        if IsWindowVisible(hwnd) == 0 || IsIconic(hwnd) != 0 {
            return false;
        }
        if is_window_cloaked(hwnd) {
            return false;
        }
        let ex = GetWindowLongW(hwnd, GWL_EXSTYLE) as u32;
        if (ex & (WS_EX_TOOLWINDOW | WS_EX_NOACTIVATE)) != 0 {
            return false;
        }
        let cls = window_class_name(hwnd);
        if is_shell_or_internal_class(&cls) {
            return false;
        }
        let mut r: RECT = std::mem::zeroed();
        if GetWindowRect(hwnd, &mut r) == 0 || (r.right - r.left) < 40 || (r.bottom - r.top) < 30 {
            return false;
        }
        if let Some(tv) = tv_ghost {
            let cx = r.left + (r.right - r.left) / 2;
            let cy = r.top + (r.bottom - r.top) / 2;
            if rect_contains(&tv, cx, cy) {
                return false;
            }
        }
        true
    }
}

/// Picks the topmost visible normal PC window that is NOT cloaked, shell/internal, or stranded on the invisible TV ghost monitor.
pub fn pick_visible_pc_window(tv_ghost: Option<RECT>) -> Option<HWND> {
    struct Search {
        tv_ghost: Option<RECT>,
        found: HWND,
    }
    unsafe extern "system" fn enum_cb(hwnd: HWND, lp: LPARAM) -> BOOL {
        let s = &mut *(lp as *mut Search);
        if !is_valid_focusable_pc_window(hwnd, s.tv_ghost) {
            return 1;
        }
        s.found = hwnd;
        0
    }
    let mut s = Search {
        tv_ghost,
        found: ptr::null_mut(),
    };
    unsafe {
        EnumWindows(Some(enum_cb), &mut s as *mut _ as LPARAM);
    }
    if s.found.is_null() {
        None
    } else {
        Some(s.found)
    }
}

const QUNS_RUNNING_D3D_FULL_SCREEN: i32 = 3;

#[link(name = "shell32")]
extern "system" {
    fn SHQueryUserNotificationState(pquns: *mut i32) -> i32;
}

fn is_d3d_fullscreen() -> bool {
    let mut state: i32 = 0;
    unsafe { SHQueryUserNotificationState(&mut state) == 0 && state == QUNS_RUNNING_D3D_FULL_SCREEN }
}

/// Pure fullscreen classifier distinguishing true fullscreen (F11 / borderless game / D3D exclusive)
/// from ordinary maximized desktop windows (including when Windows auto-hide taskbar makes a
/// maximized window's outer DWM rect cover `rcMonitor`).
fn is_window_true_fullscreen(wr: RECT, mr: RECT, style: u32, d3d_fullscreen: bool) -> bool {
    if d3d_fullscreen {
        return true;
    }
    let is_maximized = (style & WS_MAXIMIZE) != 0;
    // Note: WS_CAPTION == (WS_BORDER | WS_DLGFRAME); require both bits so WS_POPUP|WS_BORDER
    // borderless games are not mistaken for captioned desktop windows.
    let has_caption = (style & WS_CAPTION) == WS_CAPTION;
    let has_thickframe = (style & WS_THICKFRAME) != 0;
    if is_maximized && (has_caption || has_thickframe) {
        return false;
    }
    // Allow +/-1px tolerance for non-integer DPI scaling (e.g. 150% on 2560x1600) in Chromium/Electron F11.
    wr.left <= mr.left + 1
        && wr.top <= mr.top + 1
        && wr.right >= mr.right - 1
        && wr.bottom >= mr.bottom - 1
}

/// Returns a brief diagnostic string when the foreground window is classified as true fullscreen
/// on a visible PC monitor, or `None` otherwise (excludes cloaked, hidden, shell/desktop, and
/// ordinary maximized windows).
pub fn foreground_fullscreen_reason(tv_ghost: Option<RECT>) -> Option<String> {
    unsafe {
        let fg = windows_sys::Win32::UI::WindowsAndMessaging::GetForegroundWindow();
        if fg.is_null() || IsWindowVisible(fg) == 0 || IsIconic(fg) != 0 || is_window_cloaked(fg) {
            return None;
        }
        let cls = window_class_name(fg);
        if is_shell_or_internal_class(&cls) {
            return None;
        }
        let mut wr: RECT = std::mem::zeroed();
        if GetWindowRect(fg, &mut wr) == 0 {
            return None;
        }
        if let Some(tv) = tv_ghost {
            let cx = wr.left + (wr.right - wr.left) / 2;
            let cy = wr.top + (wr.bottom - wr.top) / 2;
            if rect_contains(&tv, cx, cy) {
                return None;
            }
        }
        let hmon = MonitorFromWindow(fg, MONITOR_DEFAULTTONEAREST);
        if hmon.is_null() {
            return None;
        }
        let mut mi: MONITORINFO = std::mem::zeroed();
        mi.cbSize = std::mem::size_of::<MONITORINFO>() as u32;
        if GetMonitorInfoW(hmon, &mut mi) == 0 {
            return None;
        }
        let mr = mi.rcMonitor;
        let style = GetWindowLongW(fg, GWL_STYLE) as u32;
        let d3d = is_d3d_fullscreen();
        if is_window_true_fullscreen(wr, mr, style, d3d) {
            Some(format!(
                "cls={} style=0x{:08x} d3d={} wr=({},{},{},{}) mr=({},{},{},{})",
                cls, style, d3d, wr.left, wr.top, wr.right, wr.bottom, mr.left, mr.top, mr.right, mr.bottom
            ))
        } else {
            None
        }
    }
}

pub fn register_lid_notification(hwnd: HWND) -> HPOWERNOTIFY {
    unsafe {
        RegisterPowerSettingNotification(
            hwnd as *mut _,
            &GUID_LIDSWITCH_STATE_CHANGE,
            DEVICE_NOTIFY_WINDOW_HANDLE,
        )
    }
}

pub fn unregister_lid_notification(handle: HPOWERNOTIFY) {
    if handle != 0 {
        unsafe {
            let _ = UnregisterPowerSettingNotification(handle);
        }
    }
}

const PBT_APMSUSPEND_ID: u32 = 0x0004;
const PBT_APMRESUMESUSPEND_ID: u32 = 0x0007;
const PBT_APMRESUMEAUTOMATIC_ID: u32 = 0x0012;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum PowerEvent {
    LidChanged(bool),
    Suspend,
    Resume,
}

/// Parses `WM_POWERBROADCAST` events.
///
/// # Safety
/// When `msg == WM_POWERBROADCAST` and `wp == PBT_POWERSETTINGCHANGE` with non-zero `lp`,
/// `lp` must point to a valid `POWERBROADCAST_SETTING` structure provided by Windows.
pub unsafe fn parse_power_broadcast(msg: u32, wp: WPARAM, lp: LPARAM) -> Option<PowerEvent> {
    if msg != WM_POWERBROADCAST {
        return None;
    }
    match wp as u32 {
        PBT_APMSUSPEND_ID => Some(PowerEvent::Suspend),
        PBT_APMRESUMEAUTOMATIC_ID | PBT_APMRESUMESUSPEND_ID => Some(PowerEvent::Resume),
        PBT_POWERSETTINGCHANGE if lp != 0 => unsafe {
            let pbs = &*(lp as *const POWERBROADCAST_SETTING);
            let g = pbs.PowerSetting;
            if g.data1 == GUID_LIDSWITCH_STATE_CHANGE.data1
                && g.data2 == GUID_LIDSWITCH_STATE_CHANGE.data2
                && g.data3 == GUID_LIDSWITCH_STATE_CHANGE.data3
                && g.data4 == GUID_LIDSWITCH_STATE_CHANGE.data4
                && pbs.DataLength >= 1
            {
                let val = pbs.Data[0];
                return Some(PowerEvent::LidChanged(val != 0));
            }
            None
        },
        _ => None,
    }
}

/// Opaque snapshot of an active display layout captured before switching Extend -> Internal.
pub(crate) enum DisplayConfigSnapshot {
    Win32 {
        paths: Vec<DISPLAYCONFIG_PATH_INFO>,
        modes: Vec<DISPLAYCONFIG_MODE_INFO>,
    },
    #[cfg(test)]
    Fake(u32),
}

/// Internal seam separating Win32 CCD (`QueryDisplayConfig` / `SetDisplayConfig`) from
/// multi-monitor topology queries and `AutoInternalOnTv` save/restore state transitions.
/// Two adapters exist: `Win32DisplayBackend` (production) and in-memory fakes (tests).
pub(crate) trait DisplayBackend: Send + Sync {
    fn query_topology(
        &self,
        tv_hint: &str,
        lid_open: bool,
        fallback_side: EdgeSide,
    ) -> DisplayTopology;
    fn switch_internal_only(&self) -> Option<DisplayConfigSnapshot>;
    fn restore_config(&self, snapshot: &DisplayConfigSnapshot) -> bool;
}

pub(crate) struct Win32DisplayBackend;

impl DisplayBackend for Win32DisplayBackend {
    fn query_topology(
        &self,
        tv_hint: &str,
        lid_open: bool,
        fallback_side: EdgeSide,
    ) -> DisplayTopology {
        query_display_topology(tv_hint, lid_open, fallback_side)
    }

    fn switch_internal_only(&self) -> Option<DisplayConfigSnapshot> {
        let (paths, modes) = query_active_display_config()?;
        let ok = unsafe {
            SetDisplayConfig(
                0,
                ptr::null(),
                0,
                ptr::null(),
                SDC_APPLY | SDC_TOPOLOGY_INTERNAL,
            ) == 0
        };
        if ok {
            Some(DisplayConfigSnapshot::Win32 { paths, modes })
        } else {
            None
        }
    }

    fn restore_config(&self, snapshot: &DisplayConfigSnapshot) -> bool {
        unsafe {
            let rc = match snapshot {
                DisplayConfigSnapshot::Win32 { paths, modes }
                    if !paths.is_empty() && !modes.is_empty() =>
                {
                    SetDisplayConfig(
                        paths.len() as u32,
                        paths.as_ptr(),
                        modes.len() as u32,
                        modes.as_ptr(),
                        SDC_APPLY
                            | SDC_USE_SUPPLIED_DISPLAY_CONFIG
                            | SDC_ALLOW_CHANGES
                            | SDC_SAVE_TO_DATABASE,
                    )
                }
                _ => -1,
            };
            if rc == 0 {
                return true;
            }
            SetDisplayConfig(
                0,
                ptr::null(),
                0,
                ptr::null(),
                SDC_APPLY | SDC_TOPOLOGY_EXTEND,
            ) == 0
        }
    }
}

/// Optional helper: temporarily switch Windows to "PC screen only" when entering TV mode,
/// and restore the exact prior Extend display config when returning to DP (deferring until
/// lid-open if the laptop lid is closed when returning to DP).
pub struct SavedDisplayConfig {
    backend: Arc<dyn DisplayBackend>,
    snapshot: Option<DisplayConfigSnapshot>,
    switched_to_internal: bool,
    pending_restore_on_lid_open: bool,
}

impl Default for SavedDisplayConfig {
    fn default() -> Self {
        Self::with_backend(Arc::new(Win32DisplayBackend))
    }
}

impl SavedDisplayConfig {
    pub(crate) fn with_backend(backend: Arc<dyn DisplayBackend>) -> Self {
        Self {
            backend,
            snapshot: None,
            switched_to_internal: false,
            pending_restore_on_lid_open: false,
        }
    }

    pub fn cancel_pending_restore(&mut self) {
        self.pending_restore_on_lid_open = false;
    }

    pub fn has_pending_restore(&self) -> bool {
        self.switched_to_internal && self.pending_restore_on_lid_open
    }

    pub fn switch_to_internal_if_extended(&mut self, tv_hint: &str, lid_open: bool) -> bool {
        // Re-entering a TV session cancels any deferred restore while keeping the saved snapshot intact.
        self.pending_restore_on_lid_open = false;
        if self.switched_to_internal || !lid_open {
            return false;
        }
        let topo = self.backend.query_topology(tv_hint, lid_open, EdgeSide::Left);
        let can_switch = topo.tv_ghost_monitor.is_some()
            && topo.visible_pc_monitors.iter().any(|m| m.is_internal);
        if !can_switch {
            return false;
        }
        let Some(snapshot) = self.backend.switch_internal_only() else {
            return false;
        };
        let path_count = match &snapshot {
            DisplayConfigSnapshot::Win32 { paths, .. } => paths.len(),
            #[cfg(test)]
            DisplayConfigSnapshot::Fake(_) => 2,
        };
        self.snapshot = Some(snapshot);
        self.switched_to_internal = true;
        self.pending_restore_on_lid_open = false;
        diag_log!(
            "DISP",
            "switched Extend -> Internal (saved {} paths)",
            path_count
        );
        true
    }

    /// Restores the saved Extend display topology immediately when `lid_open` is true.
    /// If the laptop lid is currently closed, preserves the snapshot and marks restoration as
    /// pending until the lid opens (returns `false` when deferred, `true` otherwise).
    pub fn restore_or_defer(&mut self, lid_open: bool) -> bool {
        if !self.switched_to_internal {
            self.pending_restore_on_lid_open = false;
            return true;
        }
        if !lid_open {
            self.pending_restore_on_lid_open = true;
            diag_log!(
                "DISP",
                "lid closed on DP return; deferring Extend restore until lid opens"
            );
            return false;
        }
        self.restore_if_needed();
        true
    }

    /// Attempts to restore the saved Extend topology once; keeps the snapshot intact on failure
    /// so a delayed retry can succeed if the internal panel is still waking up after lid-open.
    pub fn try_restore_now(&mut self) -> bool {
        if !self.switched_to_internal {
            self.pending_restore_on_lid_open = false;
            return true;
        }
        let ok = self.apply_saved_config();
        if ok {
            self.clear_saved_state();
            diag_log!("DISP", "restored saved Extend display config");
        } else {
            diag_log!("DISP", "Extend display restore attempt failed (will retry if allowed)");
        }
        ok
    }

    pub fn restore_if_needed(&mut self) {
        if !self.switched_to_internal {
            self.pending_restore_on_lid_open = false;
            return;
        }
        let ok = self.apply_saved_config();
        self.clear_saved_state();
        diag_log!("DISP", "restore_if_needed done ok={}", ok);
    }

    fn apply_saved_config(&self) -> bool {
        let Some(ref snapshot) = self.snapshot else {
            return false;
        };
        self.backend.restore_config(snapshot)
    }

    fn clear_saved_state(&mut self) {
        self.switched_to_internal = false;
        self.pending_restore_on_lid_open = false;
        self.snapshot = None;
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn ddc_excludes_only_known_27u_surfaces_without_retargeting_another_display() {
        let monitor = |name: &str, product, left| RawTarget {
            source_key: (0, 0, left as u32),
            friendly_name: name.into(),
            edid_mfg: EDID_MFG_XIAOMI,
            edid_product: product,
            is_internal: false,
            rect: RECT { left, top: 0, right: left + 1920, bottom: 1080 },
        };
        for product in [0x27B3, 0x3009] {
            let raw = [monitor("Mi Monitor", product, 0), monitor("Xiaomi Office", 42, 1920)];
            assert!(ddc_target_rect(&raw, "Mi Monitor").is_none());
            assert!(ddc_target_rect(&raw, "").is_none());
            assert_eq!(ddc_target_rect(&raw, "Office").unwrap().left, 1920);
            assert!(classify_tv_targets(&raw, "Mi Monitor")[0]);
        }
        let cloned = [monitor("Xiaomi Office", 42, 0), monitor("Redmi G Pro 27U", 0, 0)];
        assert!(ddc_target_rect(&cloned, "Office").is_none());
        assert!(ddc_target_rect(&[monitor("Mi Monitor", 0, 0)], "").is_some());
    }

    #[test]
    fn parse_suspend_and_resume_broadcasts() {
        unsafe {
            assert_eq!(
                parse_power_broadcast(WM_POWERBROADCAST, PBT_APMSUSPEND_ID as WPARAM, 0),
                Some(PowerEvent::Suspend)
            );
            assert_eq!(
                parse_power_broadcast(WM_POWERBROADCAST, PBT_APMRESUMEAUTOMATIC_ID as WPARAM, 0),
                Some(PowerEvent::Resume)
            );
            assert_eq!(
                parse_power_broadcast(WM_POWERBROADCAST, PBT_APMRESUMESUSPEND_ID as WPARAM, 0),
                Some(PowerEvent::Resume)
            );
            assert_eq!(parse_power_broadcast(0, PBT_APMSUSPEND_ID as WPARAM, 0), None);
            assert_eq!(
                parse_power_broadcast(WM_POWERBROADCAST, PBT_POWERSETTINGCHANGE as WPARAM, 0),
                None
            );
        }
    }

    #[test]
    fn edge_side_roundtrip() {
        for side in [EdgeSide::Left, EdgeSide::Right, EdgeSide::Top, EdgeSide::Bottom] {
            assert_eq!(EdgeSide::parse(side.as_str()), Some(side));
        }
        assert_eq!(EdgeSide::parse("invalid"), None);
    }

    fn mon(left: i32, top: i32, right: i32, bottom: i32, is_internal: bool) -> MonitorDesc {
        let rect = RECT { left, top, right, bottom };
        MonitorDesc {
            is_internal,
            rect,
            work_area: rect,
            dpi_scale: 1.0,
        }
    }

    #[test]
    fn overlap_seam_staggered_dual_monitors() {
        // Staggered vertical: TV [0..3840, 400..2560], Laptop [3840..6400, 0..1600]
        // Shared vertical overlap is ONLY y in [400, 1600]
        let topo = build_display_topology(
            vec![mon(3840, 0, 6400, 1600, true)],
            Some(mon(0, 400, 3840, 2560, false)),
            EdgeSide::Left,
        );
        assert_eq!(topo.edge_side, Some(EdgeSide::Left));
        assert_eq!(topo.seam_coord, 3840);
        assert_eq!(topo.seam_span, (400, 1600));
        // Midpoint of overlap seam is y = 1000 (not laptop midpoint 800!)
        assert_eq!(topo.point_on_pc_edge(5000).y, 1000);
        assert_eq!(topo.point_on_pc_edge(0).y, 408);
        assert_eq!(topo.point_on_pc_edge(10000).y, 1592);

        // Staggered top/bottom: TV [800..4640, -2160..0] above Laptop [0..2560, 0..1600]
        // Shared horizontal overlap is ONLY x in [800, 2560]
        let topo_top = build_display_topology(
            vec![mon(0, 0, 2560, 1600, true)],
            Some(mon(800, -2160, 4640, 0, false)),
            EdgeSide::Left,
        );
        assert_eq!(topo_top.edge_side, Some(EdgeSide::Top));
        assert_eq!(topo_top.seam_coord, 0);
        assert_eq!(topo_top.seam_span, (800, 2560));
        assert_eq!(topo_top.point_on_pc_edge(0).x, 808);
        assert_eq!(topo_top.point_on_pc_edge(5000).x, 1680);
        assert_eq!(topo_top.point_on_pc_edge(10000).x, 2552);
    }

    #[test]
    fn overlap_seam_three_screen_stacked_pc_monitors() {
        // TV on the left: [-3840..0, 0..2160]
        // Two stacked PC monitors both bordering TV at x = 0:
        // Upper [0..1920, 0..1080], Lower [0..2560, 1080..2160]
        let topo = build_display_topology(
            vec![
                mon(0, 0, 1920, 1080, false),
                mon(0, 1080, 2560, 2160, true),
            ],
            Some(mon(-3840, 0, 0, 2160, false)),
            EdgeSide::Left,
        );
        assert_eq!(topo.edge_side, Some(EdgeSide::Left));
        assert_eq!(topo.seam_span, (0, 2160));
        let top_pt = topo.point_on_pc_edge(1000); // y = 216 (upper monitor)
        let bot_pt = topo.point_on_pc_edge(9000); // y = 1944 (lower monitor)
        assert_eq!(top_pt.x, 14);
        assert_eq!(top_pt.y, 216);
        assert_eq!(bot_pt.x, 14);
        assert_eq!(bot_pt.y, 1944);
    }

    #[test]
    fn single_screen_uses_full_pc_edge_span() {
        let topo = build_display_topology(
            vec![mon(0, 0, 2560, 1600, true)],
            None,
            EdgeSide::Right,
        );
        assert!(!topo.edge_trigger_is_ghost);
        assert_eq!(topo.edge_side, Some(EdgeSide::Right));
        assert_eq!(topo.seam_span, (0, 1600));
        let pt = topo.point_on_pc_edge(5000);
        assert_eq!(pt.x, 2545);
        assert_eq!(pt.y, 800);
    }

    #[test]
    fn disjoint_vertical_and_horizontal_seams_never_land_in_gap() {
        // Vertical disjoint seam: PC1 [0, 1080) and PC2 [1500, 2580) both touching TV on their right
        let pc_top = mon(0, 0, 1920, 1080, false);
        let pc_bot = mon(0, 1500, 1920, 2580, false);
        let tv_right = mon(1920, 0, 4080, 2580, false);
        let topo_v = build_display_topology(
            vec![pc_top.clone(), pc_bot.clone()],
            Some(tv_right),
            EdgeSide::Right,
        );
        assert_eq!(topo_v.edge_side, Some(EdgeSide::Right));
        assert_eq!(
            topo_v.seam_segments,
            vec![
                SeamSegment { start: 0, end: 1080, seam: 1919 },
                SeamSegment { start: 1500, end: 2580, seam: 1919 },
            ]
        );
        for ratio in (0..=10000).step_by(250) {
            let pt = topo_v.point_on_pc_edge(ratio);
            assert!(
                rect_contains(&pc_top.rect, pt.x, pt.y) || rect_contains(&pc_bot.rect, pt.x, pt.y),
                "ratio {} landed outside all PC monitors: ({}, {})",
                ratio,
                pt.x,
                pt.y
            );
        }
        assert!(
            rect_contains(&pc_top.rect, topo_v.return_cursor_pt.x, topo_v.return_cursor_pt.y)
                || rect_contains(&pc_bot.rect, topo_v.return_cursor_pt.x, topo_v.return_cursor_pt.y)
        );

        // Horizontal disjoint seam: PC1 [0, 1280) and PC2 [1800, 3080) both touching TV on top
        let pc_left = mon(0, 2160, 1280, 3240, false);
        let pc_right = mon(1800, 2160, 3080, 3240, false);
        let tv_top = mon(0, 0, 3840, 2160, false);
        let topo_h = build_display_topology(
            vec![pc_left.clone(), pc_right.clone()],
            Some(tv_top),
            EdgeSide::Top,
        );
        assert_eq!(topo_h.edge_side, Some(EdgeSide::Top));
        assert_eq!(
            topo_h.seam_segments,
            vec![
                SeamSegment { start: 0, end: 1280, seam: 2160 },
                SeamSegment { start: 1800, end: 3080, seam: 2160 },
            ]
        );
        for ratio in (0..=10000).step_by(250) {
            let pt = topo_h.point_on_pc_edge(ratio);
            assert!(
                rect_contains(&pc_left.rect, pt.x, pt.y) || rect_contains(&pc_right.rect, pt.x, pt.y),
                "horizontal ratio {} landed outside all PC monitors: ({}, {})",
                ratio,
                pt.x,
                pt.y
            );
        }

        // Adjacent monitors offset by 4px within touch tolerance preserve distinct per-monitor seam coords
        let pc_a = mon(3840, 0, 5760, 1080, false);
        let pc_b = mon(3844, 1500, 5764, 2580, false);
        let tv_left = mon(0, 0, 3840, 2580, false);
        let topo_off = build_display_topology(
            vec![pc_a.clone(), pc_b.clone()],
            Some(tv_left),
            EdgeSide::Left,
        );
        assert_eq!(
            topo_off.seam_segments,
            vec![
                SeamSegment { start: 0, end: 1080, seam: 3840 },
                SeamSegment { start: 1500, end: 2580, seam: 3844 },
            ]
        );
        let (y_b, x_b) = snap_point_to_seam_segments(&topo_off.seam_segments, 1400);
        assert_eq!((x_b, y_b), (3844, 1500));
        assert!(rect_contains(&pc_b.rect, x_b, y_b));
        let (y_a, x_a) = snap_point_to_seam_segments(&topo_off.seam_segments, 1200);
        assert_eq!((x_a, y_a), (3840, 1079));
        assert!(rect_contains(&pc_a.rect, x_a, y_a));
    }

    struct StubDisplayBackend {
        extended: std::sync::atomic::AtomicBool,
        switch_calls: std::sync::atomic::AtomicU32,
        restore_calls: std::sync::atomic::AtomicU32,
        saved_token: std::sync::atomic::AtomicU32,
        restore_ok: std::sync::atomic::AtomicBool,
    }

    impl StubDisplayBackend {
        fn new_extended() -> Arc<Self> {
            Arc::new(Self {
                extended: std::sync::atomic::AtomicBool::new(true),
                switch_calls: std::sync::atomic::AtomicU32::new(0),
                restore_calls: std::sync::atomic::AtomicU32::new(0),
                saved_token: std::sync::atomic::AtomicU32::new(0),
                restore_ok: std::sync::atomic::AtomicBool::new(true),
            })
        }
    }

    impl DisplayBackend for StubDisplayBackend {
        fn query_topology(
            &self,
            tv_hint: &str,
            lid_open: bool,
            fallback_side: EdgeSide,
        ) -> DisplayTopology {
            let mut raw = vec![RawTarget {
                source_key: (1, 0, 0),
                friendly_name: "Built-in Display".to_string(),
                edid_mfg: 0x0610,
                edid_product: 0,
                is_internal: true,
                rect: RECT { left: 3840, top: 0, right: 6400, bottom: 1600 },
            }];
            if self.extended.load(std::sync::atomic::Ordering::Acquire) {
                raw.push(RawTarget {
                    source_key: (1, 0, 1),
                    friendly_name: "Redmi G Pro 27U".to_string(),
                    edid_mfg: EDID_MFG_XIAOMI,
                    edid_product: 0,
                    is_internal: false,
                    rect: RECT { left: 0, top: 0, right: 3840, bottom: 2160 },
                });
            }
            resolve_topology_from_targets(&raw, tv_hint, lid_open, fallback_side, |r| (r, 1.0))
        }

        fn switch_internal_only(&self) -> Option<DisplayConfigSnapshot> {
            let n = self.switch_calls.fetch_add(1, std::sync::atomic::Ordering::AcqRel) + 1;
            self.saved_token.store(n, std::sync::atomic::Ordering::Release);
            self.extended.store(false, std::sync::atomic::Ordering::Release);
            Some(DisplayConfigSnapshot::Fake(n))
        }

        fn restore_config(&self, snapshot: &DisplayConfigSnapshot) -> bool {
            self.restore_calls.fetch_add(1, std::sync::atomic::Ordering::AcqRel);
            let expected = self.saved_token.load(std::sync::atomic::Ordering::Acquire);
            if !matches!(snapshot, DisplayConfigSnapshot::Fake(t) if *t != 0 && *t == expected) {
                return false;
            }
            if self.restore_ok.load(std::sync::atomic::Ordering::Acquire) {
                self.saved_token.store(0, std::sync::atomic::Ordering::Release);
                self.extended.store(true, std::sync::atomic::Ordering::Release);
                true
            } else {
                false
            }
        }
    }

    #[test]
    fn saved_display_defers_restore_when_lid_closed_and_cancels_on_reentry() {
        let backend = StubDisplayBackend::new_extended();
        let mut saved = SavedDisplayConfig::with_backend(Arc::clone(&backend) as Arc<dyn DisplayBackend>);
        assert!(!saved.has_pending_restore());
        // Nothing saved yet -> restore_or_defer is a no-op even when lid is closed
        assert!(saved.restore_or_defer(false));
        assert!(!saved.has_pending_restore());

        // Exercise real internal switch seam while lid is open
        assert!(saved.switch_to_internal_if_extended("Mi Monitor", true));
        assert_eq!(backend.switch_calls.load(std::sync::atomic::Ordering::Acquire), 1);
        assert!(!backend.extended.load(std::sync::atomic::Ordering::Acquire));

        // Returning to DP while lid is closed must defer restore and preserve snapshot
        assert!(!saved.restore_or_defer(false));
        assert!(saved.has_pending_restore());
        assert_eq!(backend.restore_calls.load(std::sync::atomic::Ordering::Acquire), 0);

        // Re-entering TV while still closed cancels pending restore without losing snapshot
        assert!(!saved.switch_to_internal_if_extended("Mi Monitor", false));
        assert!(!saved.has_pending_restore());
        assert_eq!(backend.switch_calls.load(std::sync::atomic::Ordering::Acquire), 1);

        // Returning to DP while still closed defers again (proving snapshot was preserved)
        assert!(!saved.restore_or_defer(false));
        assert!(saved.has_pending_restore());

        // Failed try_restore_now keeps snapshot intact for a subsequent retry
        backend.restore_ok.store(false, std::sync::atomic::Ordering::Release);
        assert!(!saved.try_restore_now());
        assert!(saved.has_pending_restore());
        backend.restore_ok.store(true, std::sync::atomic::Ordering::Release);
        assert!(saved.try_restore_now());
        assert!(!saved.has_pending_restore());
        assert!(backend.extended.load(std::sync::atomic::Ordering::Acquire));
        assert_eq!(backend.restore_calls.load(std::sync::atomic::Ordering::Acquire), 2);
    }

    #[test]
    fn cross_gpu_duplicate_internal_xiaomi_and_dual_xiaomi_classification() {
        let raw_clone = vec![
            RawTarget {
                source_key: (1, 0, 0), // iGPU
                friendly_name: "Built-in Display".to_string(),
                edid_mfg: 0x0610,
                edid_product: 0,
                is_internal: true,
                rect: RECT { left: 0, top: 0, right: 2560, bottom: 1600 },
            },
            RawTarget {
                source_key: (2, 0, 0), // dGPU (different adapter LUID, identical desktop RECT)
                friendly_name: "Redmi G Pro 27U".to_string(),
                edid_mfg: EDID_MFG_XIAOMI,
                edid_product: 0,
                is_internal: false,
                rect: RECT { left: 0, top: 0, right: 2560, bottom: 1600 },
            },
        ];
        let topo_clone = resolve_topology_from_targets(
            &raw_clone,
            "Mi Monitor",
            true,
            EdgeSide::Left,
            |r| (r, 1.0),
        );
        assert_eq!(topo_clone.visible_pc_monitors.len(), 1);
        assert!(topo_clone.tv_ghost_monitor.is_none());
        assert!(!topo_clone.edge_trigger_is_ghost);

        // Xiaomi/Redmi laptop built-in panel + generic non-Xiaomi external monitor must NOT be
        // misclassified as a ghost TV screen without positive hint/EDID/brand evidence.
        let raw_xiaomi_laptop_generic_ext = vec![
            RawTarget {
                source_key: (1, 0, 0),
                friendly_name: "RedmiBook Pro".to_string(),
                edid_mfg: EDID_MFG_XIAOMI,
                edid_product: 0,
                is_internal: true,
                rect: RECT { left: 0, top: 0, right: 2560, bottom: 1600 },
            },
            RawTarget {
                source_key: (1, 0, 1),
                friendly_name: "Generic Monitor".to_string(),
                edid_mfg: 0x10AC,
                edid_product: 0,
                is_internal: false,
                rect: RECT { left: 2560, top: 0, right: 6400, bottom: 2160 },
            },
        ];
        let flags_generic = classify_tv_targets(&raw_xiaomi_laptop_generic_ext, "Mi Monitor");
        assert_eq!(flags_generic, vec![false, false]);
        let topo_generic = resolve_topology_from_targets(
            &raw_xiaomi_laptop_generic_ext,
            "Mi Monitor",
            true,
            EdgeSide::Right,
            |r| (r, 1.0),
        );
        assert_eq!(topo_generic.visible_pc_monitors.len(), 2);
        assert!(topo_generic.tv_ghost_monitor.is_none());
        assert!(!topo_generic.edge_trigger_is_ghost);
        // Outermost Right edge sits on the second PC monitor (x = 6398..6400), NOT the interior seam!
        assert_eq!(
            topo_generic.edge_trigger_rect.map(|r| (r.left, r.right)),
            Some((6398, 6400))
        );

        // Explicit TvMonitorHint still allows matching a non-Xiaomi wired smart monitor
        let flags_explicit = classify_tv_targets(&raw_xiaomi_laptop_generic_ext, "Generic Monitor");
        assert_eq!(flags_explicit, vec![false, true]);

        // Xiaomi/Redmi laptop built-in panel + external Xiaomi display selects ONLY the external TV
        let raw_xiaomi_laptop_ext_tv = vec![
            RawTarget {
                source_key: (1, 0, 0),
                friendly_name: "RedmiBook Pro".to_string(),
                edid_mfg: EDID_MFG_XIAOMI,
                edid_product: 0,
                is_internal: true,
                rect: RECT { left: 0, top: 0, right: 2560, bottom: 1600 },
            },
            RawTarget {
                source_key: (1, 0, 1),
                friendly_name: "Redmi G Pro 27U".to_string(),
                edid_mfg: EDID_MFG_XIAOMI,
                edid_product: 0,
                is_internal: false,
                rect: RECT { left: 2560, top: 0, right: 6400, bottom: 2160 },
            },
        ];
        let flags_laptop_tv = classify_tv_targets(&raw_xiaomi_laptop_ext_tv, "Mi Monitor");
        assert_eq!(flags_laptop_tv, vec![false, true]);

        // Two Xiaomi external monitors with an explicit TvMonitorHint select ONLY the hinted monitor
        let raw_dual_xiaomi = vec![
            RawTarget {
                source_key: (1, 0, 0),
                friendly_name: "Redmi Display 27".to_string(),
                edid_mfg: EDID_MFG_XIAOMI,
                edid_product: 0,
                is_internal: false,
                rect: RECT { left: 0, top: 0, right: 2560, bottom: 1440 },
            },
            RawTarget {
                source_key: (1, 0, 1),
                friendly_name: "Redmi G Pro 27U".to_string(),
                edid_mfg: EDID_MFG_XIAOMI,
                edid_product: 0,
                is_internal: false,
                rect: RECT { left: 2560, top: 0, right: 6400, bottom: 2160 },
            },
        ];
        let flags_dual = classify_tv_targets(&raw_dual_xiaomi, "G Pro 27U");
        assert_eq!(flags_dual, vec![false, true]);
    }

    #[test]
    fn true_fullscreen_distinguishes_maximized_from_real_fullscreen() {
        use windows_sys::Win32::UI::WindowsAndMessaging::{WS_BORDER, WS_POPUP};

        let mr = RECT { left: 0, top: 0, right: 2560, bottom: 1600 };
        let maxed_auto_hide_wr = RECT { left: -8, top: -8, right: 2568, bottom: 1608 };
        let maxed_normal_wr = RECT { left: -8, top: -8, right: 2568, bottom: 1528 };

        // Maximized Win32 / Chrome / Electron window under auto-hide taskbar must NOT count as fullscreen
        assert!(!is_window_true_fullscreen(
            maxed_auto_hide_wr,
            mr,
            WS_MAXIMIZE | WS_CAPTION | WS_THICKFRAME,
            false
        ));
        assert!(!is_window_true_fullscreen(
            maxed_auto_hide_wr,
            mr,
            WS_MAXIMIZE | WS_THICKFRAME,
            false
        ));
        assert!(!is_window_true_fullscreen(
            maxed_normal_wr,
            mr,
            WS_MAXIMIZE | WS_CAPTION | WS_THICKFRAME,
            false
        ));

        // True F11 fullscreen (no caption/thickframe, even with 1px DPI rounding at 150% scale)
        assert!(is_window_true_fullscreen(
            RECT { left: 0, top: 0, right: 2559, bottom: 1599 },
            mr,
            WS_POPUP,
            false
        ));
        // Borderless fullscreen game with WS_POPUP | WS_BORDER (and even WS_MAXIMIZE) still counts
        assert!(is_window_true_fullscreen(
            mr,
            mr,
            WS_POPUP | WS_BORDER | WS_MAXIMIZE,
            false
        ));
        // D3D exclusive fullscreen always counts
        assert!(is_window_true_fullscreen(
            RECT { left: 0, top: 0, right: 1920, bottom: 1080 },
            mr,
            WS_POPUP,
            true
        ));
        // Regular floating window never counts
        assert!(!is_window_true_fullscreen(
            RECT { left: 100, top: 100, right: 2000, bottom: 1200 },
            mr,
            WS_CAPTION | WS_THICKFRAME,
            false
        ));
    }
}
