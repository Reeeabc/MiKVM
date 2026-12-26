mod layout;
mod workers;

use self::layout::{
    checkbox_id_for_label, combo_cur_sel, format_scan_status, get_edit_text, is_checked,
    parse_save_inputs, populate_controls, set_status_text, toggle_checkbox, InitialFormValues,
    DIALOG_HEIGHT_DIP, DIALOG_WIDTH_DIP, ID_BTN_CANCEL, ID_BTN_KEYMAP, ID_BTN_OPEN_LOG,
    ID_BTN_SAVE, ID_BTN_SCAN, ID_BTN_TEST, ID_BTN_UPDATE, ID_CHK_AUTOSTART, ID_CHK_AUTO_INT,
    ID_CHK_CLIP, ID_CHK_DEBUG_LOG, ID_CHK_EDGE, ID_CHK_TAKEOVER, ID_CMB_PC_SOURCE, ID_EDIT_ADDR,
    ID_EDIT_RES_PC, ID_EDIT_RES_TV, ID_LBL_GUIDE, SETTINGS_FONT_DIP,
};
use self::workers::{
    attach_active_window, complete_apply_update, complete_scan, complete_update_check,
    detach_and_invalidate_window, is_current_test_gen, spawn_apply_update, spawn_scan, spawn_test,
    spawn_update_check, ApplyUpdatePayload, WM_APPLY_UPDATE_DONE, WM_SCAN_DONE, WM_TEST_DONE,
    WM_UPDATE_DONE,
};
use crate::adb::DeviceController;
use crate::config::{set_autostart, to_wide, AppConfig, PcSource};
use crate::display::visible_work_area_for_cursor;
use crate::gdi::{
    apply_dark_combobox_theme, apply_dark_control_theme, apply_dpi_relayout, apply_dwm_dark_titlebar,
    create_ui_font, DpiControl, ThemePalette, WM_DPICHANGED_MSG,
};
use crate::keymap_ui::show_keymap_window;
use crate::takeover::current_mode;
use crate::update::{can_self_update, spawn_updater_helper, UpdateCheckResult, CURRENT_VERSION};
use std::cell::RefCell;
use std::ptr;
use std::sync::{Arc, Mutex};
use windows_sys::Win32::Foundation::{HWND, LPARAM, LRESULT, RECT, WPARAM};
use windows_sys::Win32::Graphics::Gdi::{
    CreateSolidBrush, DeleteObject, FillRect, InvalidateRect, SetBkColor, SetTextColor, HBRUSH,
    HDC, HFONT,
};
use windows_sys::Win32::System::LibraryLoader::GetModuleHandleW;
use windows_sys::Win32::UI::HiDpi::AdjustWindowRectExForDpi;
use windows_sys::Win32::UI::Shell::ShellExecuteW;
use windows_sys::Win32::UI::WindowsAndMessaging::*;

const SETTINGS_CLASS: &str = "MiKVMSettingsWnd";

struct SettingsState {
    hwnd: HWND,
    font: HFONT,
    palette: ThemePalette,
    bg_brush: HBRUSH,
    edit_brush: HBRUSH,
    controls: Vec<DpiControl>,
    cfg: Arc<Mutex<AppConfig>>,
    dev: Arc<DeviceController>,
    on_saved: Option<Arc<dyn Fn()>>,
    on_exit_for_update: Option<Box<dyn Fn()>>,
}

thread_local! {
    static SETTINGS_STATE: RefCell<Option<SettingsState>> = const { RefCell::new(None) };
}

pub fn active_dialog_hwnd() -> HWND {
    SETTINGS_STATE.with(|c| {
        c.borrow()
            .as_ref()
            .map(|s| s.hwnd)
            .unwrap_or(ptr::null_mut())
    })
}

pub fn refresh_settings_theme() {
    let pal = ThemePalette::current();
    let (new_bg, new_edit) = unsafe {
        (
            CreateSolidBrush(pal.win32_bg_bgr),
            CreateSolidBrush(pal.win32_edit_bg_bgr),
        )
    };
    let swapped = SETTINGS_STATE.with(|c| {
        let mut b = c.borrow_mut();
        let st = b.as_mut()?;
        st.palette = pal;
        let old_bg = std::mem::replace(&mut st.bg_brush, new_bg);
        let old_edit = std::mem::replace(&mut st.edit_brush, new_edit);
        Some((st.hwnd, old_bg, old_edit, st.controls.clone()))
    });
    unsafe {
        if let Some((hwnd, old_bg, old_edit, controls)) = swapped {
            if !old_bg.is_null() {
                DeleteObject(old_bg as _);
            }
            if !old_edit.is_null() {
                DeleteObject(old_edit as _);
            }
            if !hwnd.is_null() && IsWindow(hwnd) != 0 {
                apply_dwm_dark_titlebar(hwnd, pal.dark);
                let cmb = GetDlgItem(hwnd, ID_CMB_PC_SOURCE);
                for ctrl in &controls {
                    if ctrl.hwnd == cmb {
                        apply_dark_combobox_theme(ctrl.hwnd, pal.dark);
                    } else {
                        apply_dark_control_theme(ctrl.hwnd, pal.dark);
                    }
                    InvalidateRect(ctrl.hwnd, ptr::null(), 1);
                }
                InvalidateRect(hwnd, ptr::null(), 1);
            }
        } else {
            if !new_bg.is_null() {
                DeleteObject(new_bg as _);
            }
            if !new_edit.is_null() {
                DeleteObject(new_edit as _);
            }
        }
    }
}

pub fn show_settings_window<F, E>(
    cfg: Arc<Mutex<AppConfig>>,
    dev: Arc<DeviceController>,
    on_saved: F,
    on_exit_for_update: E,
)
where
    F: Fn() + 'static,
    E: Fn() + 'static,
{
    let existing = SETTINGS_STATE.with(|c| c.borrow().as_ref().map(|s| s.hwnd));
    if let Some(h) = existing {
        unsafe {
            if IsWindow(h) != 0 {
                ShowWindow(h, SW_RESTORE);
                SetForegroundWindow(h);
                return;
            }
        }
    }

    unsafe {
        let pal = ThemePalette::current();
        let hinst = GetModuleHandleW(ptr::null());
        let cls_w = to_wide(SETTINGS_CLASS);
        let bg_brush = CreateSolidBrush(pal.win32_bg_bgr);
        let edit_brush = CreateSolidBrush(pal.win32_edit_bg_bgr);
        static CLASS_REG: std::sync::Once = std::sync::Once::new();
        CLASS_REG.call_once(|| {
            let class_brush = CreateSolidBrush(pal.win32_bg_bgr);
            let wc = WNDCLASSW {
                lpfnWndProc: Some(settings_wnd_proc),
                hInstance: hinst,
                hCursor: LoadCursorW(ptr::null_mut(), IDC_ARROW),
                hbrBackground: class_brush,
                lpszClassName: cls_w.as_ptr(),
                ..std::mem::zeroed()
            };
            RegisterClassW(&wc);
        });

        let tv_hint = cfg
            .lock()
            .map(|c| c.tv_monitor_hint.clone())
            .unwrap_or_else(|_| "Mi Monitor".to_string());
        let (wa, scale) = visible_work_area_for_cursor(
            current_mode().is_session_active(),
            &tv_hint,
            crate::takeover::is_lid_open(),
        );

        let cw = (DIALOG_WIDTH_DIP * scale).round() as i32;
        let ch = (DIALOG_HEIGHT_DIP * scale).round() as i32;
        let style = WS_OVERLAPPED | WS_CAPTION | WS_SYSMENU;
        let dpi = (scale * 96.0).round().max(96.0) as u32;
        let mut wr = RECT { left: 0, top: 0, right: cw, bottom: ch };
        if AdjustWindowRectExForDpi(&mut wr, style, 0, 0, dpi) == 0 {
            AdjustWindowRectEx(&mut wr, style, 0, 0);
        }
        let ww = wr.right - wr.left;
        let wh = wr.bottom - wr.top;
        let wx = wa.left + ((wa.right - wa.left) - ww) / 2;
        let wy = wa.top + ((wa.bottom - wa.top) - wh) / 2;

        let title = format!("ADB 与多屏键鼠设置 — MiKVM v{}", CURRENT_VERSION);
        let hwnd = CreateWindowExW(
            WS_EX_TOPMOST,
            cls_w.as_ptr(),
            to_wide(&title).as_ptr(),
            style,
            wx,
            wy,
            ww,
            wh,
            ptr::null_mut(),
            ptr::null_mut(),
            hinst,
            ptr::null(),
        );
        if hwnd.is_null() {
            DeleteObject(bg_brush as _);
            DeleteObject(edit_brush as _);
            return;
        }
        apply_dwm_dark_titlebar(hwnd, pal.dark);

        let font = create_ui_font(SETTINGS_FONT_DIP, scale);
        let init = InitialFormValues::from_config(&cfg);
        let controls = populate_controls(hwnd, hinst, font, pal.dark, scale, &init);

        // Must run AFTER all controls exist so Dekker busy-sync can disable buttons and set banner.
        attach_active_window(hwnd);

        SETTINGS_STATE.with(|c| {
            *c.borrow_mut() = Some(SettingsState {
                hwnd,
                font,
                palette: pal,
                bg_brush,
                edit_brush,
                controls,
                cfg,
                dev,
                on_saved: Some(Arc::new(on_saved)),
                on_exit_for_update: Some(Box::new(on_exit_for_update)),
            });
        });
        ShowWindow(hwnd, SW_SHOW);
        SetForegroundWindow(hwnd);
    }
}

unsafe fn open_release_url(hwnd: HWND, url: &str) {
    let owner = if !hwnd.is_null() && IsWindow(hwnd) != 0 {
        hwnd
    } else {
        ptr::null_mut()
    };
    let op_w = to_wide("open");
    let url_w = to_wide(url);
    ShellExecuteW(
        owner,
        op_w.as_ptr(),
        url_w.as_ptr(),
        ptr::null(),
        ptr::null(),
        SW_SHOWNORMAL,
    );
}

unsafe fn handle_dpi_changed(hwnd: HWND, wp: WPARAM, lp: LPARAM) -> LRESULT {
    let new_dpi = (wp & 0xFFFF) as u32;
    let new_scale = (new_dpi as f32 / 96.0).max(1.0);
    let new_font = create_ui_font(SETTINGS_FONT_DIP, new_scale);
    let info = SETTINGS_STATE.with(|c| {
        let mut b = c.borrow_mut();
        let st = b.as_mut()?;
        let old_font = std::mem::replace(&mut st.font, new_font);
        Some((old_font, st.controls.clone()))
    });
    if let Some((old_font, controls)) = info {
        apply_dpi_relayout(hwnd, lp as *const RECT, new_scale, new_font, old_font, &controls);
    } else if !new_font.is_null() {
        DeleteObject(new_font as _);
    }
    0
}

unsafe fn handle_erase_bkgnd(hwnd: HWND, msg: u32, wp: WPARAM, lp: LPARAM) -> LRESULT {
    let hdc = wp as HDC;
    let br = SETTINGS_STATE
        .with(|c| c.borrow().as_ref().map(|s| s.bg_brush).unwrap_or(ptr::null_mut()));
    if !br.is_null() {
        let mut rc: RECT = std::mem::zeroed();
        GetClientRect(hwnd, &mut rc);
        FillRect(hdc, &rc, br);
        return 1;
    }
    DefWindowProcW(hwnd, msg, wp, lp)
}

unsafe fn handle_ctlcolor(hwnd: HWND, msg: u32, wp: WPARAM, lp: LPARAM, is_edit: bool) -> LRESULT {
    let hdc = wp as HDC;
    let info = SETTINGS_STATE.with(|c| {
        c.borrow().as_ref().map(|s| {
            if is_edit {
                (s.palette.win32_edit_bg_bgr, s.palette.win32_text_bgr, s.edit_brush)
            } else {
                (s.palette.win32_bg_bgr, s.palette.win32_text_bgr, s.bg_brush)
            }
        })
    });
    if let Some((bg, fg, br)) = info {
        SetBkColor(hdc, bg);
        SetTextColor(hdc, fg);
        return br as LRESULT;
    }
    DefWindowProcW(hwnd, msg, wp, lp)
}

unsafe fn handle_command(hwnd: HWND, msg: u32, wp: WPARAM, lp: LPARAM) -> LRESULT {
    let id = (wp & 0xFFFF) as i32;
    let code = ((wp >> 16) & 0xFFFF) as u32;
    // Only handle click notifications (BN_CLICKED == STN_CLICKED == 0)
    if code != 0 {
        return DefWindowProcW(hwnd, msg, wp, lp);
    }
    if let Some(chk_id) = checkbox_id_for_label(id) {
        toggle_checkbox(hwnd, chk_id);
        return 0;
    }
    match id {
        ID_BTN_SCAN => handle_cmd_scan(hwnd),
        ID_BTN_TEST => handle_cmd_test(hwnd),
        ID_BTN_KEYMAP => handle_cmd_keymap(hwnd),
        ID_BTN_OPEN_LOG => handle_cmd_open_log(hwnd),
        ID_BTN_UPDATE => {
            spawn_update_check(hwnd);
            0
        }
        ID_BTN_SAVE | IDOK => handle_cmd_save(hwnd),
        ID_BTN_CANCEL | IDCANCEL => {
            DestroyWindow(hwnd);
            0
        }
        _ => DefWindowProcW(hwnd, msg, wp, lp),
    }
}

unsafe fn handle_cmd_scan(hwnd: HWND) -> LRESULT {
    let dev = SETTINGS_STATE.with(|c| c.borrow().as_ref().map(|s| Arc::clone(&s.dev)));
    if let Some(dev) = dev {
        spawn_scan(hwnd, dev);
    }
    0
}

unsafe fn handle_cmd_test(hwnd: HWND) -> LRESULT {
    let raw = get_edit_text(hwnd, ID_EDIT_ADDR);
    let addr = AppConfig::normalize_address(&raw);
    if addr.is_empty() {
        set_status_text(hwnd, "请先输入电视无线 ADB 地址");
        return 0;
    }
    set_status_text(hwnd, &format!("正在测试连接 {}...", addr));
    let dev = SETTINGS_STATE.with(|c| c.borrow().as_ref().map(|s| Arc::clone(&s.dev)));
    if let Some(dev) = dev {
        spawn_test(dev, addr);
    }
    0
}

unsafe fn handle_cmd_keymap(hwnd: HWND) -> LRESULT {
    let state_opt = SETTINGS_STATE.with(|c| {
        c.borrow()
            .as_ref()
            .map(|s| (Arc::clone(&s.cfg), s.on_saved.as_ref().map(Arc::clone)))
    });
    if let Some((cfg_arc, on_saved_cb)) = state_opt {
        let hwnd_raw = hwnd as usize;
        let cfg_for_cb = Arc::clone(&cfg_arc);
        show_keymap_window(cfg_arc, move || {
            let summary = cfg_for_cb.lock().ok().map(|c| c.keymap.summary_text());
            if let Some(summary) = summary {
                let h = hwnd_raw as HWND;
                unsafe {
                    if IsWindow(h) != 0 {
                        let lbl = GetDlgItem(h, ID_LBL_GUIDE);
                        if !lbl.is_null() {
                            SetWindowTextW(lbl, to_wide(&summary).as_ptr());
                        }
                    }
                }
            }
            if let Some(ref f) = on_saved_cb {
                f();
            }
        });
    }
    0
}

unsafe fn handle_cmd_open_log(hwnd: HWND) -> LRESULT {
    let target = crate::diag::log_path().and_then(|p| {
        if p.exists() {
            Some(p)
        } else {
            p.parent().map(|d| d.to_path_buf())
        }
    });
    if let Some(path) = target {
        let op_w = to_wide("open");
        let file_w = to_wide(&path.to_string_lossy());
        ShellExecuteW(
            hwnd,
            op_w.as_ptr(),
            file_w.as_ptr(),
            ptr::null(),
            ptr::null(),
            SW_SHOWNORMAL,
        );
    }
    0
}

unsafe fn handle_cmd_save(hwnd: HWND) -> LRESULT {
    let raw_addr = get_edit_text(hwnd, ID_EDIT_ADDR);
    let raw_res_pc = get_edit_text(hwnd, ID_EDIT_RES_PC);
    let raw_res_tv = get_edit_text(hwnd, ID_EDIT_RES_TV);
    let (addr, res_pc, res_tv) = match parse_save_inputs(&raw_addr, &raw_res_pc, &raw_res_tv) {
        Ok(parsed) => parsed,
        Err(msg) => {
            set_status_text(hwnd, msg);
            return 0;
        }
    };

    let auto_to = is_checked(hwnd, ID_CHK_TAKEOVER);
    let edge_sw = is_checked(hwnd, ID_CHK_EDGE);
    let pc_src = PcSource::from_combo_index(combo_cur_sel(hwnd, ID_CMB_PC_SOURCE));
    let clip_sync = is_checked(hwnd, ID_CHK_CLIP);
    let auto_int = is_checked(hwnd, ID_CHK_AUTO_INT);
    let auto_start = is_checked(hwnd, ID_CHK_AUTOSTART);
    let debug_log = is_checked(hwnd, ID_CHK_DEBUG_LOG);

    let save_res: Result<Option<Arc<dyn Fn()>>, String> = SETTINGS_STATE.with(|c| {
        let mut b = c.borrow_mut();
        if let Some(st) = b.as_mut() {
            if let Ok(mut cfg) = st.cfg.lock() {
                let prev = cfg.clone();
                let addr_changed = !addr.eq_ignore_ascii_case(&cfg.tv_address);
                cfg.tv_address = addr;
                cfg.auto_takeover_on_tv = auto_to;
                cfg.edge_switch = edge_sw;
                cfg.edge_resistance_pc = res_pc;
                cfg.edge_resistance_tv = res_tv;
                cfg.pc_source = pc_src;
                cfg.clipboard_sync = clip_sync;
                cfg.auto_internal_on_tv = auto_int;
                cfg.debug_log = debug_log;
                if let Err(e) = cfg.save_explicit() {
                    *cfg = prev;
                    return Err(e);
                }
                if addr_changed {
                    // Clear per-device caches synchronously (pure leaf locks), then drop stale
                    // ADB pipes off the UI thread so deployment/daemon locks never stall UI.
                    st.dev.on_address_changed();
                    let dev = Arc::clone(&st.dev);
                    std::thread::spawn(move || dev.reset_stale_connections());
                }
            }
            set_autostart(auto_start);
            return Ok(st.on_saved.take());
        }
        Ok(None)
    });
    match save_res {
        Ok(cb) => {
            crate::diag::set_enabled(debug_log);
            DestroyWindow(hwnd);
            if let Some(f) = cb {
                f();
            }
        }
        Err(err) => {
            diag_log!("CFG", "settings save failed: {}", err);
            set_status_text(hwnd, &format!("保存失败：{}", err));
        }
    }
    0
}

unsafe fn handle_test_done(hwnd: HWND, wp: WPARAM, lp: LPARAM) -> LRESULT {
    if !is_current_test_gen(lp) {
        return 0;
    }
    let txt = if wp != 0 {
        "连接成功！设备已就绪"
    } else {
        "连接失败，请检查电视 IP、同一局域网及 ADB 开关"
    };
    set_status_text(hwnd, txt);
    0
}

unsafe fn handle_scan_done(hwnd: HWND, wp: WPARAM) -> LRESULT {
    let Some(found) = complete_scan(hwnd, wp) else {
        return 0;
    };
    if let Some(best) = found.first() {
        let edit = GetDlgItem(hwnd, ID_EDIT_ADDR);
        if !edit.is_null() {
            SetWindowTextW(edit, to_wide(&best.addr).as_ptr());
        }
    }
    let status_msg = format_scan_status(
        found.first().map(|d| (d.addr.as_str(), d.label.as_str())),
        found.len(),
    );
    set_status_text(hwnd, &status_msg);
    0
}

unsafe fn handle_update_done(hwnd: HWND, wp: WPARAM) -> LRESULT {
    let Some(res) = complete_update_check(hwnd, wp) else {
        return 0;
    };
    match res {
        UpdateCheckResult::UpToDate { latest } => {
            set_status_text(
                hwnd,
                &format!("已是最新版本（当前 v{}，远端 {}）", CURRENT_VERSION, latest),
            );
        }
        UpdateCheckResult::UpdateAvailable { latest, url, notes } => {
            set_status_text(
                hwnd,
                &format!("发现新版本 {}（当前 v{}）", latest, CURRENT_VERSION),
            );
            let notes_block = match notes {
                Some(summary) => format!("\r\n\r\n更新说明：\r\n{}\r\n\r\n", summary),
                None => "\r\n\r\n".to_string(),
            };
            if can_self_update() {
                let prompt = format!(
                    "发现新版本 {}（当前 v{}）{}点击「是」立即自动下载并重启更新（自动校验 SHA256 并保留 config.ini）；\r\n点击「否」打开 GitHub 发布页手动下载。",
                    latest, CURRENT_VERSION, notes_block
                );
                let ans = MessageBoxW(
                    hwnd,
                    to_wide(&prompt).as_ptr(),
                    to_wide("MiKVM 检查更新").as_ptr(),
                    MB_YESNOCANCEL | MB_ICONINFORMATION,
                );
                if ans == IDYES {
                    if IsWindow(hwnd) != 0 {
                        spawn_apply_update(hwnd, latest, url);
                    }
                } else if ans == IDNO && IsWindow(hwnd) != 0 {
                    open_release_url(hwnd, &url);
                }
            } else {
                let prompt = format!(
                    "发现新版本 {}（当前 v{}）{}当前安装目录为只读，无法自动覆盖更新。\r\n是否打开 GitHub 发布页手动下载？",
                    latest, CURRENT_VERSION, notes_block
                );
                let ans = MessageBoxW(
                    hwnd,
                    to_wide(&prompt).as_ptr(),
                    to_wide("MiKVM 检查更新").as_ptr(),
                    MB_YESNO | MB_ICONINFORMATION,
                );
                if ans == IDYES && IsWindow(hwnd) != 0 {
                    open_release_url(hwnd, &url);
                }
            }
        }
        UpdateCheckResult::Error(err) => {
            set_status_text(hwnd, &format!("检查更新失败：{}", err));
        }
    }
    0
}

unsafe fn report_apply_update_error(
    hwnd: HWND,
    status_prefix: &str,
    err: &str,
    fallback_url: &str,
) {
    set_status_text(hwnd, &format!("{}{}", status_prefix, err));
    let prompt = format!(
        "自动更新失败：{}\r\n\r\n是否打开 GitHub 发布页手动下载？",
        err
    );
    let ans = MessageBoxW(
        hwnd,
        to_wide(&prompt).as_ptr(),
        to_wide("MiKVM 自动更新").as_ptr(),
        MB_YESNO | MB_ICONWARNING,
    );
    if ans == IDYES && IsWindow(hwnd) != 0 {
        open_release_url(hwnd, fallback_url);
    }
}

unsafe fn handle_apply_update_done(hwnd: HWND, wp: WPARAM) -> LRESULT {
    let Some(ApplyUpdatePayload {
        result,
        fallback_url,
    }) = complete_apply_update(hwnd, wp)
    else {
        return 0;
    };
    match result {
        Ok(prep) => {
            set_status_text(hwnd, "校验通过，正在重启并应用更新...");
            match spawn_updater_helper(&prep) {
                Ok(()) => {
                    let exit_cb = SETTINGS_STATE.with(|c| {
                        c.borrow_mut()
                            .as_mut()
                            .and_then(|s| s.on_exit_for_update.take())
                    });
                    DestroyWindow(hwnd);
                    if let Some(f) = exit_cb {
                        f();
                    }
                }
                Err(err) => {
                    prep.cleanup();
                    report_apply_update_error(hwnd, "启动更新失败：", &err, &fallback_url);
                }
            }
        }
        Err(err) => {
            report_apply_update_error(hwnd, "自动更新失败：", &err, &fallback_url);
        }
    }
    0
}

unsafe fn handle_destroy(hwnd: HWND) -> LRESULT {
    detach_and_invalidate_window(hwnd);
    let taken = SETTINGS_STATE.with(|c| c.borrow_mut().take());
    if let Some(st) = taken {
        if !st.font.is_null() {
            DeleteObject(st.font as _);
        }
        if !st.bg_brush.is_null() {
            DeleteObject(st.bg_brush as _);
        }
        if !st.edit_brush.is_null() {
            DeleteObject(st.edit_brush as _);
        }
    }
    0
}

unsafe extern "system" fn settings_wnd_proc(hwnd: HWND, msg: u32, wp: WPARAM, lp: LPARAM) -> LRESULT {
    match msg {
        WM_DPICHANGED_MSG => handle_dpi_changed(hwnd, wp, lp),
        WM_ERASEBKGND => handle_erase_bkgnd(hwnd, msg, wp, lp),
        WM_CTLCOLORSTATIC | WM_CTLCOLORBTN => handle_ctlcolor(hwnd, msg, wp, lp, false),
        WM_CTLCOLOREDIT | WM_CTLCOLORLISTBOX => handle_ctlcolor(hwnd, msg, wp, lp, true),
        WM_COMMAND => handle_command(hwnd, msg, wp, lp),
        WM_TEST_DONE => handle_test_done(hwnd, wp, lp),
        WM_SCAN_DONE => handle_scan_done(hwnd, wp),
        WM_UPDATE_DONE => handle_update_done(hwnd, wp),
        WM_APPLY_UPDATE_DONE => handle_apply_update_done(hwnd, wp),
        WM_CLOSE => {
            DestroyWindow(hwnd);
            0
        }
        WM_DESTROY => handle_destroy(hwnd),
        _ => DefWindowProcW(hwnd, msg, wp, lp),
    }
}
