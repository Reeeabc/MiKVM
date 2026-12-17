#![windows_subsystem = "windows"]

#[macro_use]
mod diag;
mod adb;
mod adb_proto;
mod clipboard;
mod config;
mod ddc;
mod display;
mod flyout;
mod gdi;
mod hotcorner_hint;
mod keymap;
mod keymap_ui;
mod lan_scan;
mod scrcpy_proto;
mod settings_ui;
mod takeover;
mod update;

use crate::adb::DeviceController;
use crate::config::{
    exe_dir, from_wide, is_system_dark_mode, resolve_asset_dir, resolve_data_dir,
    resolve_scrcpy_dir, to_wide, AppConfig, DeviceStatus, SignalSource,
};
use crate::display::{
    parse_power_broadcast, register_lid_notification, unregister_lid_notification, PowerEvent,
};
use crate::flyout::{
    create_flyout, hide_flyout, is_flyout_visible, refresh_flyout_theme,
    set_flyout_optimistic_source, set_flyout_refreshing, show_flyout_near_tray,
    update_flyout_status, was_just_hidden, FlyoutAction,
};
use crate::gdi::{create_tray_icon, GdipGuard};
use crate::lan_scan::{apply_rediscovered_address, rediscover_xiaomi_tv};
use crate::settings_ui::show_settings_window;
use crate::takeover::{
    current_mode, handle_raw_input, hot_corner_hover_info, log_diag_snapshot_ui, TakeoverMode,
    TakeoverSession,
    TIMER_DEFERRED_DISPLAY_RESTORE, WM_CONTROL_EXITED, WM_CONTROL_READY, WM_DIAG_SNAPSHOT,
    WM_DP_RETURNED, WM_EDGE_ENTER_TV, WM_RECOVERY_FAILED, WM_TRIGGER_HOT_CORNER,
    WM_TRIGGER_RETURN_DP, WM_TRIGGER_SWITCH_HDMI1, WM_TRIGGER_SWITCH_HDMI2,
    WM_TRIGGER_SWITCH_TV, WM_TRIGGER_TOGGLE_FOCUS, WM_TV_CLIPBOARD, WM_TV_EDGE_EXIT,
    WM_TV_IP_UPDATED,
};
use std::cell::RefCell;
use std::ptr;
use std::sync::atomic::{AtomicBool, AtomicU32, Ordering};
use std::sync::{Arc, Mutex};
use windows_sys::Win32::Foundation::{
    GetLastError, ERROR_ALREADY_EXISTS, HWND, LPARAM, LRESULT, POINT, WPARAM,
};
use windows_sys::Win32::System::Com::{CoInitializeEx, CoUninitialize, COINIT_APARTMENTTHREADED};
use windows_sys::Win32::System::LibraryLoader::GetModuleHandleW;
use windows_sys::Win32::System::Power::HPOWERNOTIFY;

#[link(name = "kernel32")]
extern "system" {
    fn CreateMutexW(
        lp_mutex_attributes: *const std::ffi::c_void,
        b_initial_owner: i32,
        lp_name: *const u16,
    ) -> *mut std::ffi::c_void;
}
use windows_sys::Win32::UI::HiDpi::{
    SetProcessDpiAwarenessContext, DPI_AWARENESS_CONTEXT_PER_MONITOR_AWARE_V2,
};
use windows_sys::Win32::UI::Shell::{
    Shell_NotifyIconW, NIF_ICON, NIF_INFO, NIF_MESSAGE, NIF_TIP, NIIF_WARNING, NIM_ADD,
    NIM_DELETE, NIM_MODIFY, NOTIFYICONDATAW,
};
use windows_sys::Win32::UI::WindowsAndMessaging::*;

const HOST_CLASS: &str = "MiKVMTrayHost";
const TRAY_UID: u32 = 1;
const WM_TRAY_ICON: u32 = WM_APP + 1;
const WM_STATUS_UPDATED: u32 = WM_APP + 2;
const WM_SOURCE_OPTIMISTIC: u32 = WM_APP + 3;
const WM_SHOW_BALLOON: u32 = WM_APP + 4;
const TIMER_TRAY_RETRY: usize = 2;
const TIMER_GLOBAL_POLL: usize = 3;
const TIMER_PREWARM_RETRY: usize = 4;
const GLOBAL_POLL_INTERVAL_MS: u32 = 40;
const MAX_TRAY_RETRIES: u32 = 10;

static TASKBAR_CREATED_MSG: AtomicU32 = AtomicU32::new(0);
static ACTIVATE_EXISTING_MSG: AtomicU32 = AtomicU32::new(0);
static TRAY_RETRY_COUNT: AtomicU32 = AtomicU32::new(0);
static PREWARM_BUSY: AtomicBool = AtomicBool::new(false);
static PREWARM_DONE: AtomicBool = AtomicBool::new(false);

const IDM_OPEN: usize = 1001;
const IDM_TV: usize = 1002;
const IDM_DP: usize = 1003;
const IDM_TOGGLE_FOCUS: usize = 1004;
const IDM_TOGGLE_CTRL: usize = 1005;
const IDM_SETTINGS: usize = 1006;
const IDM_EXIT: usize = 1007;
/// Tray menu: liquid hot-corner styles 1..=5 (radio group) and label toggle.
const IDM_HINT_STYLE_FIRST: usize = 1010;
const IDM_HINT_STYLE_LAST: usize = 1014;
const IDM_HINT_TEXT: usize = 1015;

static BUSY: AtomicBool = AtomicBool::new(false);
static STARTUP_AUTO_SCAN_DONE: AtomicBool = AtomicBool::new(false);
static REDISCOVER_IN_PROGRESS: AtomicBool = AtomicBool::new(false);

const DEFAULT_PLACEHOLDER_ADDR: &str = "192.168.1.200:5555";

fn format_rediscover_notice(old_addr: &str, new_addr: &str, label: &str) -> String {
    if old_addr.eq_ignore_ascii_case(DEFAULT_PLACEHOLDER_ADDR) {
        format!("已自动发现并连接电视 {}（{}）", new_addr, label)
    } else {
        format!("检测到电视 IP 变更为 {}（{}），已自动更新并连接", new_addr, label)
    }
}

struct AppHost {
    hwnd: HWND,
    cfg: Arc<Mutex<AppConfig>>,
    dev: Arc<DeviceController>,
    takeover: Arc<Mutex<TakeoverSession>>,
    idle_icon: HICON,
    active_icon: HICON,
    lid_notify: HPOWERNOTIFY,
}

thread_local! {
    static APP_HOST: RefCell<Option<AppHost>> = const { RefCell::new(None) };
}

fn with_host<F, R>(f: F) -> Option<R>
where
    F: FnOnce(&mut AppHost) -> R,
{
    APP_HOST.with(|c| c.borrow_mut().as_mut().map(f))
}

fn copy_wide_fixed(src: &str, dst: &mut [u16]) {
    dst.fill(0);
    for (i, ch) in src.encode_utf16().take(dst.len().saturating_sub(1)).enumerate() {
        dst[i] = ch;
    }
}

unsafe fn set_tray_icon_state(hwnd: HWND, icon: HICON, tip: &str, add: bool) -> bool {
    let mut nid: NOTIFYICONDATAW = std::mem::zeroed();
    nid.cbSize = std::mem::size_of::<NOTIFYICONDATAW>() as u32;
    nid.hWnd = hwnd;
    nid.uID = TRAY_UID;
    nid.uFlags = NIF_ICON | NIF_TIP | NIF_MESSAGE;
    nid.uCallbackMessage = WM_TRAY_ICON;
    nid.hIcon = icon;
    copy_wide_fixed(tip, &mut nid.szTip);
    if add {
        if Shell_NotifyIconW(NIM_ADD, &nid) != 0 {
            return true;
        }
        return Shell_NotifyIconW(NIM_MODIFY, &nid) != 0;
    }
    if Shell_NotifyIconW(NIM_MODIFY, &nid) != 0 {
        return true;
    }
    let ok = Shell_NotifyIconW(NIM_ADD, &nid) != 0;
    diag_log!("TRAY", "NIM_MODIFY failed; fallback NIM_ADD ok={}", ok);
    ok
}

unsafe fn show_tray_balloon(hwnd: HWND, title: &str, msg: &str) {
    let mut nid: NOTIFYICONDATAW = std::mem::zeroed();
    nid.cbSize = std::mem::size_of::<NOTIFYICONDATAW>() as u32;
    nid.hWnd = hwnd;
    nid.uID = TRAY_UID;
    nid.uFlags = NIF_INFO;
    nid.dwInfoFlags = NIIF_WARNING;
    copy_wide_fixed(title, &mut nid.szInfoTitle);
    copy_wide_fixed(msg, &mut nid.szInfo);
    Shell_NotifyIconW(NIM_MODIFY, &nid);
}

unsafe fn remove_tray_icon(hwnd: HWND) {
    let mut nid: NOTIFYICONDATAW = std::mem::zeroed();
    nid.cbSize = std::mem::size_of::<NOTIFYICONDATAW>() as u32;
    nid.hWnd = hwnd;
    nid.uID = TRAY_UID;
    Shell_NotifyIconW(NIM_DELETE, &nid);
}

fn ensure_connected_or_rediscover(
    hwnd: usize,
    cfg: &Arc<Mutex<AppConfig>>,
    dev: &Arc<DeviceController>,
    old_addr: &str,
) -> bool {
    if dev.ensure_connected() {
        STARTUP_AUTO_SCAN_DONE.store(true, Ordering::Release);
        return true;
    }
    if REDISCOVER_IN_PROGRESS.swap(true, Ordering::AcqRel) {
        return false;
    }
    let found = rediscover_xiaomi_tv(dev, old_addr, || false);
    REDISCOVER_IN_PROGRESS.store(false, Ordering::Release);
    if let Some(found) = found {
        STARTUP_AUTO_SCAN_DONE.store(true, Ordering::Release);
        apply_rediscovered_address(cfg, dev, &found);
        let notice = Box::into_raw(Box::new(format_rediscover_notice(
            old_addr,
            &found.addr,
            &found.label,
        ))) as LPARAM;
        unsafe {
            PostMessageW(hwnd as HWND, WM_TV_IP_UPDATED, 0, notice);
        }
        return true;
    }
    false
}

fn trigger_refresh(silent_if_connected: bool) {
    let Some((hwnd, cfg, dev, addr)) = with_host(|h| {
        let addr = h.cfg.lock().map(|c| c.tv_address.clone()).unwrap_or_default();
        (h.hwnd as usize, Arc::clone(&h.cfg), Arc::clone(&h.dev), addr)
    }) else {
        return;
    };
    set_flyout_refreshing(&addr, silent_if_connected);
    std::thread::spawn(move || {
        let mut st = dev.query_status();
        if st.connected {
            STARTUP_AUTO_SCAN_DONE.store(true, Ordering::Release);
        } else {
            // Auto-scan LAN 5555 once on the very first failed refresh after startup (zero-config
            // onboarding / DHCP IP change), and on every explicit user reconnect click (red dot).
            let allow_startup_scan = !STARTUP_AUTO_SCAN_DONE.swap(true, Ordering::AcqRel);
            let should_scan = !silent_if_connected || allow_startup_scan;
            if should_scan && !REDISCOVER_IN_PROGRESS.swap(true, Ordering::AcqRel) {
                let found = rediscover_xiaomi_tv(&dev, &addr, || false);
                REDISCOVER_IN_PROGRESS.store(false, Ordering::Release);
                if let Some(found) = found {
                    apply_rediscovered_address(&cfg, &dev, &found);
                    let notice = Box::into_raw(Box::new(format_rediscover_notice(
                        &addr,
                        &found.addr,
                        &found.label,
                    ))) as LPARAM;
                    unsafe {
                        PostMessageW(hwnd as HWND, WM_TV_IP_UPDATED, 0, notice);
                    }
                    st = dev.query_status();
                }
            }
        }
        let boxed = Box::into_raw(Box::new(st)) as LPARAM;
        unsafe {
            PostMessageW(hwnd as HWND, WM_STATUS_UPDATED, 0, boxed);
        }
    });
}

fn handle_source_click(src: SignalSource) {
    handle_source_switch_inner(Some(src));
}

fn handle_return_pc_click() {
    handle_source_switch_inner(None);
}

fn handle_source_switch_inner(explicit_src: Option<SignalSource>) {
    if BUSY.swap(true, Ordering::AcqRel) {
        diag_log!(
            "SRC",
            "ignored {:?}: previous switch still running",
            explicit_src
        );
        return;
    }
    if explicit_src == Some(SignalSource::TvSystem) {
        hide_flyout();
    }

    let Some((hwnd, cfg, dev, takeover)) = with_host(|h| {
        (
            h.hwnd as usize,
            Arc::clone(&h.cfg),
            Arc::clone(&h.dev),
            Arc::clone(&h.takeover),
        )
    }) else {
        BUSY.store(false, Ordering::Release);
        return;
    };

    if explicit_src != Some(SignalSource::TvSystem) {
        if let Ok(mut to) = takeover.lock() {
            to.release_to_pc_keep_control();
        }
        update_tray_visual();
    }

    std::thread::spawn(move || {
        let (addr, auto_to, dp, h1, h2) = cfg
            .lock()
            .map(|c| {
                (
                    c.tv_address.clone(),
                    c.auto_takeover_on_tv,
                    c.dp_input,
                    c.hdmi1_input,
                    c.hdmi2_input,
                )
            })
            .unwrap_or_else(|_| (String::new(), true, 29, 23, 24));

        if !ensure_connected_or_rediscover(hwnd, &cfg, &dev, &addr) {
            diag_log!(
                "ERR",
                "switch {:?} aborted: cannot connect to {}",
                explicit_src,
                addr
            );
            let msg = Box::into_raw(Box::new(format!("无法连接到 {}", addr))) as LPARAM;
            unsafe {
                PostMessageW(hwnd as HWND, WM_SHOW_BALLOON, 0, msg);
            }
            BUSY.store(false, Ordering::Release);
            return;
        }

        let src = explicit_src.unwrap_or_else(|| dev.resolve_pc_source_or_query());

        if src == SignalSource::TvSystem {
            // HOME must be sent first: it must still work when scrcpy-server is missing,
            // AutoTakeoverOnTv is enabled, or the control channel fails.
            let _ = dev.switch_to_tv_desktop();
            unsafe {
                PostMessageW(hwnd as HWND, WM_SOURCE_OPTIMISTIC, src as WPARAM, 0);
            }
            if auto_to {
                let params = takeover.lock().ok().map(|to| to.start_control_params());
                if let Some(p) = params {
                    if let Err(err_msg) = TakeoverSession::run_start_control_blocking(p) {
                        diag_log!("ERR", "start control failed after HOME: {}", err_msg);
                        let msg = Box::into_raw(Box::new(err_msg)) as LPARAM;
                        unsafe {
                            PostMessageW(hwnd as HWND, WM_SHOW_BALLOON, 0, msg);
                        }
                    } else {
                        PREWARM_DONE.store(true, Ordering::Release);
                        unsafe {
                            PostMessageW(hwnd as HWND, WM_SOURCE_OPTIMISTIC, src as WPARAM, 1);
                        }
                        if let Ok(to) = takeover.lock() {
                            to.start_dp_return_watcher();
                        }
                    }
                }
            }
        } else {
            let input_id = match src {
                SignalSource::Hdmi1 => h1,
                SignalSource::Hdmi2 => h2,
                _ => dp,
            };
            let _ = dev.switch_to_external(input_id);
            unsafe {
                PostMessageW(hwnd as HWND, WM_SOURCE_OPTIMISTIC, src as WPARAM, 0);
            }
        }
        BUSY.store(false, Ordering::Release);
    });
}

fn start_control_only() {
    if BUSY.swap(true, Ordering::AcqRel) {
        return;
    }
    let Some((hwnd, cfg, dev, takeover, addr)) = with_host(|h| {
        let addr = h.cfg.lock().map(|c| c.tv_address.clone()).unwrap_or_default();
        (
            h.hwnd as usize,
            Arc::clone(&h.cfg),
            Arc::clone(&h.dev),
            Arc::clone(&h.takeover),
            addr,
        )
    }) else {
        BUSY.store(false, Ordering::Release);
        return;
    };

    std::thread::spawn(move || {
        if ensure_connected_or_rediscover(hwnd, &cfg, &dev, &addr) {
            let params = takeover.lock().ok().map(|to| to.start_control_params());
            if let Some(p) = params {
                if let Err(e) = TakeoverSession::run_start_control_blocking(p) {
                    diag_log!("ERR", "control-only start failed: {}", e);
                    let msg = Box::into_raw(Box::new(e)) as LPARAM;
                    unsafe {
                        PostMessageW(hwnd as HWND, WM_SHOW_BALLOON, 0, msg);
                    }
                } else {
                    PREWARM_DONE.store(true, Ordering::Release);
                }
            }
        } else {
            diag_log!("ERR", "control-only aborted: cannot connect to {}", addr);
        }
        BUSY.store(false, Ordering::Release);
    });
}

/// Warm the scrcpy/UHID channel at startup so switching to the TV system shows the cursor
/// immediately. Runs off the UI thread and never changes Windows display or takeover mode.
fn prewarm_control() {
    if PREWARM_DONE.load(Ordering::Acquire) || PREWARM_BUSY.swap(true, Ordering::AcqRel) {
        return;
    }
    let Some((hwnd, cfg, dev, takeover, addr)) = with_host(|h| {
        let addr = h.cfg.lock().map(|c| c.tv_address.clone()).unwrap_or_default();
        (
            h.hwnd as usize,
            Arc::clone(&h.cfg),
            Arc::clone(&h.dev),
            Arc::clone(&h.takeover),
            addr,
        )
    }) else {
        PREWARM_BUSY.store(false, Ordering::Release);
        return;
    };

    std::thread::spawn(move || {
        if ensure_connected_or_rediscover(hwnd, &cfg, &dev, &addr) {
            if let Some(p) = takeover.lock().ok().map(|to| to.start_control_params()) {
                match TakeoverSession::run_prewarm_control_blocking(p) {
                    Ok(()) => {
                        PREWARM_DONE.store(true, Ordering::Release);
                        diag_log!(
                            "SCRCPY",
                            "prewarm ready: UHID mouse registered while PC stays idle"
                        );
                    }
                    Err(e) => diag_log!("SCRCPY", "prewarm failed: {}", e),
                }
            }
        }
        PREWARM_BUSY.store(false, Ordering::Release);
    });
}

fn update_tray_visual() {
    sync_tray_visual(false);
}

fn ensure_tray_icon_added() -> bool {
    sync_tray_visual(true)
}

fn sync_tray_visual(force_add: bool) -> bool {
    let mode = current_mode();
    let info = with_host(|h| {
        let (dp_key, focus_key) = h
            .cfg
            .lock()
            .map(|c| (c.keymap.return_dp_label(), c.keymap.toggle_focus_label()))
            .unwrap_or_else(|_| ("Ctrl+Alt+D".to_string(), "Ctrl+Alt+S".to_string()));
        let recovering = h
            .takeover
            .lock()
            .map(|t| t.is_recovering())
            .unwrap_or(false);
        let pc_lbl = h.dev.resolve_pc_source().short_label();
        let icon = if mode.is_tv_capturing() {
            h.active_icon
        } else {
            h.idle_icon
        };
        (h.hwnd, icon, dp_key, focus_key, pc_lbl, recovering)
    });
    if let Some((hwnd, icon, dp_key, focus_key, pc_lbl, recovering)) = info {
        let tip = if recovering {
            "MiKVM 网络波动，正在后台静默重连电视...".to_string()
        } else {
            match mode {
                TakeoverMode::TvFocused => {
                    format!("MiKVM 控制电视中 ({} 切电脑 / {} 回{})", focus_key, dp_key, pc_lbl)
                }
                TakeoverMode::TvLocked => {
                    format!("MiKVM 单屏独占电视 ({} 切回电脑 {})", dp_key, pc_lbl)
                }
                TakeoverMode::TvStandby => {
                    format!("MiKVM 电视待命 · 焦点在电脑 (滑边或 {} 切入)", focus_key)
                }
                TakeoverMode::Idle => "MiKVM — 信号源 / 背光 / 多屏键鼠控制".to_string(),
            }
        };
        unsafe {
            return set_tray_icon_state(hwnd, icon, &tip, force_add);
        }
    }
    false
}

fn toggle_flyout_panel() {
    if is_flyout_visible() {
        hide_flyout();
        return;
    }
    if was_just_hidden() {
        return;
    }
    let (tv_hint, lid_open) = with_host(|h| {
        let hint = h
            .cfg
            .lock()
            .map(|c| c.tv_monitor_hint.clone())
            .unwrap_or_else(|_| "Mi Monitor".to_string());
        let lid = h.takeover.lock().map(|t| t.is_lid_open()).unwrap_or(true);
        (hint, lid)
    })
    .unwrap_or_else(|| ("Mi Monitor".to_string(), true));

    show_flyout_near_tray(current_mode().is_session_active(), &tv_hint, lid_open);
    trigger_refresh(true);
}

fn open_settings() {
    let Some((cfg, dev, takeover)) = with_host(|h| {
        (Arc::clone(&h.cfg), Arc::clone(&h.dev), Arc::clone(&h.takeover))
    }) else {
        return;
    };
    show_settings_window(
        cfg,
        dev,
        move || {
            if let Ok(mut to) = takeover.lock() {
                to.sync_config();
            }
            update_tray_visual();
        },
        exit_app,
    );
}

fn exit_app() {
    let info = with_host(|h| {
        (
            h.hwnd,
            h.idle_icon,
            h.active_icon,
            h.lid_notify,
            Arc::clone(&h.takeover),
            Arc::clone(&h.dev),
        )
    });
    if let Some((hwnd, idle_icon, active_icon, lid_notify, takeover, dev)) = info {
        if let Ok(mut to) = takeover.lock() {
            to.stop_for_exit();
        }
        dev.stop_daemon_now();
        hotcorner_hint::destroy();
        unregister_lid_notification(lid_notify);
        unsafe {
            remove_tray_icon(hwnd);
            DestroyIcon(idle_icon);
            DestroyIcon(active_icon);
            PostQuitMessage(0);
        }
    }
}

unsafe fn show_right_click_menu(hwnd: HWND) {
    let mode = current_mode();
    let (running, pc_lbl) = with_host(|h| {
        let run = h
            .takeover
            .lock()
            .map(|t| t.is_running() || t.is_recovering())
            .unwrap_or(false);
        (run, h.dev.resolve_pc_source().short_label())
    })
    .unwrap_or((false, "DP"));
    let menu = CreatePopupMenu();
    AppendMenuW(menu, MF_STRING, IDM_OPEN, to_wide("打开控制面板").as_ptr());
    AppendMenuW(menu, MF_SEPARATOR, 0, ptr::null());
    AppendMenuW(menu, MF_STRING, IDM_TV, to_wide("切换到电视系统").as_ptr());
    let ret_lbl = format!("切回电脑 ({})", pc_lbl);
    AppendMenuW(menu, MF_STRING, IDM_DP, to_wide(&ret_lbl).as_ptr());
    if mode == TakeoverMode::TvFocused || mode == TakeoverMode::TvStandby {
        let focus_lbl = if mode == TakeoverMode::TvFocused {
            "切回电脑焦点 (保持电视画面)"
        } else {
            "切入电视控制"
        };
        AppendMenuW(menu, MF_STRING, IDM_TOGGLE_FOCUS, to_wide(focus_lbl).as_ptr());
    }
    AppendMenuW(
        menu,
        MF_STRING,
        IDM_TOGGLE_CTRL,
        to_wide(if running { "停止键鼠通道" } else { "仅开启直连键鼠控制" }).as_ptr(),
    );
    AppendMenuW(menu, MF_SEPARATOR, 0, ptr::null());

    // Liquid hot-corner: pick any of the 5 pour-in styles + show/hide label.
    let (cur_style, show_text) = with_host(|h| {
        h.cfg
            .lock()
            .ok()
            .map(|c| (c.hot_corner_hint_style.clamp(1, 5), c.hot_corner_hint_text))
    })
    .flatten()
    .unwrap_or((5, true));
    let style_menu = CreatePopupMenu();
    let style_names = [
        "1 融团流",
        "2 水舌拖尾",
        "3 波纹水洼",
        "4 角落渗流",
        "5 垂流水痕",
    ];
    for (i, name) in style_names.iter().enumerate() {
        AppendMenuW(
            style_menu,
            MF_STRING,
            IDM_HINT_STYLE_FIRST + i,
            to_wide(name).as_ptr(),
        );
    }
    CheckMenuRadioItem(
        style_menu,
        IDM_HINT_STYLE_FIRST as u32,
        IDM_HINT_STYLE_LAST as u32,
        (IDM_HINT_STYLE_FIRST + (cur_style - 1) as usize) as u32,
        MF_BYCOMMAND,
    );
    AppendMenuW(
        menu,
        MF_POPUP,
        style_menu as usize,
        to_wide("左上角液态热角形态").as_ptr(),
    );
    AppendMenuW(
        menu,
        MF_STRING | if show_text { MF_CHECKED } else { MF_UNCHECKED },
        IDM_HINT_TEXT,
        to_wide("热角显示提示文字").as_ptr(),
    );
    AppendMenuW(menu, MF_SEPARATOR, 0, ptr::null());
    AppendMenuW(menu, MF_STRING, IDM_SETTINGS, to_wide("ADB 与多屏设置...").as_ptr());
    AppendMenuW(menu, MF_STRING, IDM_EXIT, to_wide("退出").as_ptr());

    let mut pt: POINT = std::mem::zeroed();
    GetCursorPos(&mut pt);
    SetForegroundWindow(hwnd);
    TrackPopupMenu(menu, TPM_RIGHTBUTTON | TPM_BOTTOMALIGN, pt.x, pt.y, 0, hwnd, ptr::null());
    DestroyMenu(menu);
}

fn source_from_wparam(wp: WPARAM) -> SignalSource {
    match wp {
        x if x == SignalSource::TvSystem as WPARAM => SignalSource::TvSystem,
        x if x == SignalSource::Dp as WPARAM => SignalSource::Dp,
        x if x == SignalSource::Hdmi1 as WPARAM => SignalSource::Hdmi1,
        x if x == SignalSource::Hdmi2 as WPARAM => SignalSource::Hdmi2,
        _ => SignalSource::Unknown,
    }
}

unsafe extern "system" fn host_wnd_proc(hwnd: HWND, msg: u32, wp: WPARAM, lp: LPARAM) -> LRESULT {
    let tb_msg = TASKBAR_CREATED_MSG.load(Ordering::Relaxed);
    if tb_msg != 0 && msg == tb_msg {
        let ok = ensure_tray_icon_added();
        diag_log!("TRAY", "TaskbarCreated received; re-added tray icon ok={}", ok);
        if !ok {
            TRAY_RETRY_COUNT.store(0, Ordering::Relaxed);
            SetTimer(hwnd, TIMER_TRAY_RETRY, 1500, None);
        }
        return 0;
    }
    let act_msg = ACTIVATE_EXISTING_MSG.load(Ordering::Relaxed);
    if act_msg != 0 && msg == act_msg {
        diag_log!("APP", "second instance activation received; ensuring tray & showing flyout");
        let _ = ensure_tray_icon_added();
        if !is_flyout_visible() {
            toggle_flyout_panel();
        }
        return 0;
    }
    match msg {
        WM_INPUT => {
            handle_raw_input(lp);
            0
        }
        WM_DISPLAYCHANGE => {
            let to_opt = with_host(|h| Arc::clone(&h.takeover));
            if let Some(to) = to_opt {
                if let Ok(mut g) = to.lock() {
                    g.on_display_changed();
                }
            }
            update_tray_visual();
            0
        }
        WM_TIMER => {
            if wp == TIMER_GLOBAL_POLL {
                // Hot corner / every remote hotkey watchdog (hook-independent).
                crate::takeover::poll_global_triggers();

                // Transparent hover bubble: PC-visible modes only, never over a fullscreen game.
                let mode = current_mode();
                let (label, hint_style, show_text) = with_host(|h| {
                    h.cfg.lock().ok().map(|c| {
                        let l = match c.hot_corner_mode {
                            crate::config::HotCornerMode::Home => "回电视\n点击切换",
                            crate::config::HotCornerMode::Hdmi1 => "HDMI1\n点击切换",
                        };
                        (l, c.hot_corner_hint_style, c.hot_corner_hint_text)
                    })
                })
                .flatten()
                .unwrap_or(("回电视\n点击切换", 5, true));
                let shown_label = if show_text { label } else { "" };
                if matches!(mode, TakeoverMode::Idle | TakeoverMode::TvStandby) {
                    if let Some((left, top, size, pt, blocked)) = hot_corner_hover_info() {
                        hotcorner_hint::update(
                            pt.x,
                            pt.y,
                            left,
                            top,
                            size,
                            shown_label,
                            hint_style,
                            !blocked,
                        );
                    } else {
                        hotcorner_hint::update(0, 0, 0, 0, 0, "", hint_style, false);
                    }
                } else {
                    hotcorner_hint::update(0, 0, 0, 0, 0, "", hint_style, false);
                }
                return 0;
            }
            if wp == TIMER_PREWARM_RETRY {
                if PREWARM_DONE.load(Ordering::Acquire) {
                    KillTimer(hwnd, TIMER_PREWARM_RETRY);
                } else if current_mode() == TakeoverMode::Idle {
                    prewarm_control();
                }
                return 0;
            }
            if wp == TIMER_DEFERRED_DISPLAY_RESTORE {
                let to_opt = with_host(|h| Arc::clone(&h.takeover));
                if let Some(to) = to_opt {
                    if let Ok(mut g) = to.lock() {
                        g.on_deferred_display_restore_ui();
                    }
                }
                update_tray_visual();
                return 0;
            }
            if wp == TIMER_TRAY_RETRY {
                let ok = ensure_tray_icon_added();
                let tries = TRAY_RETRY_COUNT.fetch_add(1, Ordering::Relaxed) + 1;
                if ok || tries >= MAX_TRAY_RETRIES {
                    KillTimer(hwnd, TIMER_TRAY_RETRY);
                    diag_log!("TRAY", "tray retry finished ok={} tries={}", ok, tries);
                }
                return 0;
            }
            DefWindowProcW(hwnd, msg, wp, lp)
        }
        WM_POWERBROADCAST => {
            if let Some(ev) = parse_power_broadcast(msg, wp, lp) {
                let to_opt = with_host(|h| Arc::clone(&h.takeover));
                let mut should_refresh = false;
                if let Some(to) = to_opt {
                    if let Ok(mut g) = to.lock() {
                        match ev {
                            PowerEvent::LidChanged(lid_open) => g.on_lid_state_changed(lid_open),
                            PowerEvent::Suspend => g.on_power_suspend_ui(),
                            PowerEvent::Resume => {
                                should_refresh = g.on_power_resume_ui();
                            }
                        }
                    }
                }
                update_tray_visual();
                if should_refresh && is_flyout_visible() {
                    trigger_refresh(true);
                }
            }
            1
        }
        WM_SETTINGCHANGE => {
            let is_theme_change = if lp == 0 {
                true
            } else {
                let p = lp as *const u16;
                let mut len = 0usize;
                while len < 64 && *p.add(len) != 0 {
                    len += 1;
                }
                let slice = std::slice::from_raw_parts(p, len);
                from_wide(slice).eq_ignore_ascii_case("ImmersiveColorSet")
            };
            if is_theme_change {
                let dark_tb = is_system_dark_mode();
                let new_idle = create_tray_icon(false, dark_tb);
                let new_active = create_tray_icon(true, dark_tb);
                let swapped = with_host(|h| {
                    let old_idle = std::mem::replace(&mut h.idle_icon, new_idle);
                    let old_active = std::mem::replace(&mut h.active_icon, new_active);
                    (old_idle, old_active)
                });
                if let Some((old_idle, old_active)) = swapped {
                    update_tray_visual();
                    DestroyIcon(old_idle);
                    DestroyIcon(old_active);
                } else {
                    DestroyIcon(new_idle);
                    DestroyIcon(new_active);
                }
                refresh_flyout_theme();
            }
            0
        }
        WM_TRAY_ICON => {
            let ev = (lp & 0xFFFF) as u32;
            if ev == WM_LBUTTONUP {
                toggle_flyout_panel();
            } else if ev == WM_RBUTTONUP {
                hide_flyout();
                show_right_click_menu(hwnd);
            }
            0
        }
        WM_COMMAND => {
            let id = (wp & 0xFFFF) as usize;
            match id {
                IDM_OPEN => toggle_flyout_panel(),
                IDM_TV => handle_source_click(SignalSource::TvSystem),
                IDM_DP => handle_return_pc_click(),
                IDM_TOGGLE_FOCUS => {
                    let to_opt = with_host(|h| Arc::clone(&h.takeover));
                    if let Some(to) = to_opt {
                        if let Ok(mut g) = to.lock() {
                            g.toggle_focus_ui();
                        }
                    }
                    update_tray_visual();
                }
                IDM_TOGGLE_CTRL => {
                    let to_opt = with_host(|h| Arc::clone(&h.takeover));
                    let running = to_opt
                        .as_ref()
                        .and_then(|t| {
                            t.lock()
                                .ok()
                                .map(|g| g.is_running() || g.is_recovering())
                        })
                        .unwrap_or(false);
                    if running {
                        if let Some(to) = to_opt {
                            if let Ok(mut g) = to.lock() {
                                g.stop();
                            }
                        }
                        update_tray_visual();
                    } else {
                        start_control_only();
                    }
                }
                IDM_SETTINGS => open_settings(),
                IDM_EXIT => exit_app(),
                id if (IDM_HINT_STYLE_FIRST..=IDM_HINT_STYLE_LAST).contains(&id) => {
                    let style = (id - IDM_HINT_STYLE_FIRST + 1) as i32;
                    if let Some(cfg) = with_host(|h| Arc::clone(&h.cfg)) {
                        if let Ok(mut c) = cfg.lock() {
                            c.hot_corner_hint_style = style;
                            c.save();
                            diag_log!("HINT", "hot corner liquid style -> {}", style);
                        }
                    }
                    update_tray_visual();
                }
                IDM_HINT_TEXT => {
                    if let Some(cfg) = with_host(|h| Arc::clone(&h.cfg)) {
                        if let Ok(mut c) = cfg.lock() {
                            c.hot_corner_hint_text = !c.hot_corner_hint_text;
                            c.save();
                            diag_log!(
                                "HINT",
                                "hot corner hint text -> {}",
                                c.hot_corner_hint_text
                            );
                        }
                    }
                    update_tray_visual();
                }
                _ => {}
            }
            0
        }
        WM_TRIGGER_RETURN_DP => {
            handle_return_pc_click();
            0
        }
        WM_TRIGGER_TOGGLE_FOCUS => {
            let to_opt = with_host(|h| Arc::clone(&h.takeover));
            if let Some(to) = to_opt {
                if let Ok(mut g) = to.lock() {
                    g.toggle_focus_ui();
                }
            }
            update_tray_visual();
            0
        }
        WM_TRIGGER_SWITCH_HDMI1 => {
            handle_source_click(SignalSource::Hdmi1);
            0
        }
        WM_TRIGGER_SWITCH_HDMI2 => {
            handle_source_click(SignalSource::Hdmi2);
            0
        }
        WM_TRIGGER_SWITCH_TV => {
            diag_log!("KEY", "global hotkey SwitchToTv received");
            handle_source_click(SignalSource::TvSystem);
            0
        }
        WM_TRIGGER_HOT_CORNER => {
            diag_log!("HOT", "top-left hot corner click received");
            let mode = with_host(|h| {
                h.cfg
                    .lock()
                    .map(|c| c.hot_corner_mode)
                    .unwrap_or(crate::config::HotCornerMode::Home)
            })
            .unwrap_or(crate::config::HotCornerMode::Home);
            match mode {
                crate::config::HotCornerMode::Home => {
                    handle_source_click(SignalSource::TvSystem)
                }
                crate::config::HotCornerMode::Hdmi1 => {
                    handle_source_click(SignalSource::Hdmi1)
                }
            }
            0
        }
        WM_EDGE_ENTER_TV => {
            let to_opt = with_host(|h| Arc::clone(&h.takeover));
            if let Some(to) = to_opt {
                if let Ok(mut g) = to.lock() {
                    g.on_edge_enter_tv_ui(wp);
                }
            }
            update_tray_visual();
            0
        }
        WM_TV_EDGE_EXIT => {
            let to_opt = with_host(|h| Arc::clone(&h.takeover));
            if let Some(to) = to_opt {
                if let Ok(mut g) = to.lock() {
                    g.on_tv_edge_exit_ui(wp);
                }
            }
            update_tray_visual();
            0
        }
        WM_TV_CLIPBOARD => {
            if lp != 0 {
                let text = Box::from_raw(lp as *mut String);
                let to_opt = with_host(|h| Arc::clone(&h.takeover));
                if let Some(to) = to_opt {
                    if let Ok(mut g) = to.lock() {
                        g.on_tv_clipboard_ui(*text);
                    }
                }
            }
            0
        }
        WM_CONTROL_READY => {
            let prefer_standby = wp != 0;
            let to_opt = with_host(|h| Arc::clone(&h.takeover));
            if let Some(to) = to_opt {
                if let Ok(mut g) = to.lock() {
                    g.on_control_ready_ui(prefer_standby);
                }
            }
            update_tray_visual();
            0
        }
        WM_CONTROL_EXITED => {
            let to_opt = with_host(|h| Arc::clone(&h.takeover));
            if let Some(to) = to_opt {
                if let Ok(mut g) = to.lock() {
                    g.on_control_exited_ui();
                }
            }
            PREWARM_DONE.store(false, Ordering::Release);
            prewarm_control();
            update_tray_visual();
            0
        }
        WM_RECOVERY_FAILED => {
            let notify = wp != 0;
            let to_opt = with_host(|h| Arc::clone(&h.takeover));
            if let Some(to) = to_opt {
                if let Ok(mut g) = to.lock() {
                    g.stop();
                }
            }
            update_tray_visual();
            if notify {
                show_tray_balloon(
                    hwnd,
                    "MiKVM",
                    "电视连接已断开，后台自动重连失败，可点击托盘重连",
                );
            }
            if is_flyout_visible() {
                trigger_refresh(false);
            }
            0
        }
        WM_DP_RETURNED => {
            let info = with_host(|h| {
                let addr = h.cfg.lock().map(|c| c.tv_address.clone()).unwrap_or_default();
                let pc_src = h.dev.resolve_pc_source();
                (Arc::clone(&h.takeover), addr, pc_src)
            });
            if let Some((to, addr, pc_src)) = info {
                if let Ok(mut g) = to.lock() {
                    g.stop();
                }
                update_tray_visual();
                set_flyout_optimistic_source(pc_src, &addr, TakeoverMode::Idle);
                trigger_refresh(true);
            }
            0
        }
        WM_STATUS_UPDATED => {
            if lp != 0 {
                let ds = Box::from_raw(lp as *mut DeviceStatus);
                let info = with_host(|h| {
                    let addr = h.cfg.lock().map(|c| c.tv_address.clone()).unwrap_or_default();
                    (addr, Arc::clone(&h.dev))
                });
                if let Some((addr, dev)) = info {
                    update_flyout_status(&ds, &addr, current_mode());
                    if ds.connected && is_flyout_visible() {
                        dev.set_keep_warm(true);
                    }
                }
            }
            0
        }
        WM_SOURCE_OPTIMISTIC => {
            let src = source_from_wparam(wp);
            let active = lp != 0;
            let addr = with_host(|h| h.cfg.lock().map(|c| c.tv_address.clone()).unwrap_or_default())
                .unwrap_or_default();
            let mode = if active {
                let cur = current_mode();
                if cur.is_session_active() { cur } else { TakeoverMode::TvFocused }
            } else {
                TakeoverMode::Idle
            };
            set_flyout_optimistic_source(src, &addr, mode);
            0
        }
        WM_TV_IP_UPDATED => {
            if lp != 0 {
                let text = Box::from_raw(lp as *mut String);
                show_tray_balloon(hwnd, "MiKVM", &text);
            }
            0
        }
        WM_DIAG_SNAPSHOT => {
            log_diag_snapshot_ui(wp);
            0
        }
        WM_SHOW_BALLOON => {
            if lp != 0 {
                let text = Box::from_raw(lp as *mut String);
                show_tray_balloon(hwnd, "MiKVM", &text);
            }
            0
        }
        _ => DefWindowProcW(hwnd, msg, wp, lp),
    }
}

fn main() {
    if let Ok(dir) = std::env::var("MIKVM_HINT_EXPORT") {
        hotcorner_hint::export_previews(&dir);
        return;
    }
    unsafe {
        let act_msg = RegisterWindowMessageW(to_wide("MiKVM_ActivateExisting").as_ptr());
        ACTIVATE_EXISTING_MSG.store(act_msg, Ordering::Relaxed);
        let tb_msg = RegisterWindowMessageW(to_wide("TaskbarCreated").as_ptr());
        TASKBAR_CREATED_MSG.store(tb_msg, Ordering::Relaxed);

        let mutex = CreateMutexW(
            ptr::null(),
            1,
            to_wide("Local\\MiKVM_SingleInstance").as_ptr(),
        );
        if mutex.is_null() || GetLastError() == ERROR_ALREADY_EXISTS {
            let existing = FindWindowW(to_wide(HOST_CLASS).as_ptr(), ptr::null());
            if !existing.is_null() && act_msg != 0 {
                PostMessageW(existing, act_msg, 0, 0);
            }
            return;
        }

        let _ = SetProcessDpiAwarenessContext(DPI_AWARENESS_CONTEXT_PER_MONITOR_AWARE_V2);
        let _ = CoInitializeEx(ptr::null(), COINIT_APARTMENTTHREADED as u32);
    }

    let _gdip = GdipGuard::start();

    let base = exe_dir();
    let data_dir = resolve_data_dir(&base);
    let cfg_path = data_dir.join("config.ini");
    let loaded_cfg = AppConfig::load(cfg_path);
    let cli_debug = std::env::args().any(|a| a.eq_ignore_ascii_case("--debug-log"));
    diag::init(data_dir.join("mikvm.log"), loaded_cfg.debug_log || cli_debug);
    diag::install_panic_hook();
    diag_log!(
        "APP",
        "start ver={} data_dir={} addr={} pc_src={} edge={} block_fs={} res_pc={} res_tv={} auto_int={} debug={}",
        env!("CARGO_PKG_VERSION"),
        data_dir.display(),
        loaded_cfg.tv_address,
        loaded_cfg.pc_source.as_str(),
        loaded_cfg.edge_switch,
        loaded_cfg.block_edge_on_fullscreen,
        loaded_cfg.edge_resistance_pc,
        loaded_cfg.edge_resistance_tv,
        loaded_cfg.auto_internal_on_tv,
        loaded_cfg.debug_log || cli_debug
    );

    let initial_block_edge_fs = loaded_cfg.block_edge_on_fullscreen;
    let cfg = Arc::new(Mutex::new(loaded_cfg));
    let scrcpy_dir = resolve_scrcpy_dir(&base);
    let assets_dir = resolve_asset_dir(&base);
    let adb_path = scrcpy_dir.join("adb.exe");
    let dev = Arc::new(DeviceController::new(adb_path, assets_dir, Arc::clone(&cfg)));

    let host_hwnd = unsafe {
        let hinst = GetModuleHandleW(ptr::null());
        let cls_w = to_wide(HOST_CLASS);
        let wc = WNDCLASSW {
            lpfnWndProc: Some(host_wnd_proc),
            hInstance: hinst,
            lpszClassName: cls_w.as_ptr(),
            ..std::mem::zeroed()
        };
        RegisterClassW(&wc);
        CreateWindowExW(
            0,
            cls_w.as_ptr(),
            to_wide("MiKVM Host").as_ptr(),
            0,
            0,
            0,
            0,
            0,
            ptr::null_mut(),
            ptr::null_mut(),
            hinst,
            ptr::null(),
        )
    };

    let dark_tb = is_system_dark_mode();
    let idle_icon = create_tray_icon(false, dark_tb);
    let active_icon = create_tray_icon(true, dark_tb);
    let takeover = Arc::new(Mutex::new(TakeoverSession::new(
        scrcpy_dir,
        Arc::clone(&cfg),
        Arc::clone(&dev),
        host_hwnd,
    )));

    APP_HOST.with(|c| {
        *c.borrow_mut() = Some(AppHost {
            hwnd: host_hwnd,
            cfg: Arc::clone(&cfg),
            dev: Arc::clone(&dev),
            takeover: Arc::clone(&takeover),
            idle_icon,
            active_icon,
            lid_notify: 0,
        });
    });

    // Register after APP_HOST is populated so the initial synchronous/queued lid state
    // notification is never dropped even if MiKVM starts while the laptop lid is closed.
    let lid_notify = register_lid_notification(host_hwnd);
    with_host(|h| h.lid_notify = lid_notify);

    let _hint_hwnd = hotcorner_hint::create();

    let cfg_for_flyout = Arc::clone(&cfg);
    let dev_for_flyout = Arc::clone(&dev);
    let takeover_for_flyout = Arc::clone(&takeover);
    let _flyout_hwnd = create_flyout(initial_block_edge_fs, move |act| match act {
        FlyoutAction::SwitchSource(src) => handle_source_click(src),
        FlyoutAction::SetBacklight(v, commit) => dev_for_flyout.queue_backlight(v, commit),
        FlyoutAction::SetVolume(v) => dev_for_flyout.queue_volume(v),
        FlyoutAction::ToggleBlockEdgeFullscreen(enabled) => {
            if let Ok(mut c) = cfg_for_flyout.lock() {
                c.block_edge_on_fullscreen = enabled;
                c.save();
            }
            crate::takeover::set_block_edge_on_fullscreen(enabled);
            diag_log!("EDGE", "block_edge_on_fullscreen toggled -> {}", enabled);
        }
        FlyoutAction::VisibilityChanged(vis) => {
            if vis {
                dev_for_flyout.set_keep_warm(true);
            } else {
                let running = takeover_for_flyout
                    .lock()
                    .map(|t| t.is_running())
                    .unwrap_or(false);
                if !running {
                    dev_for_flyout.set_keep_warm(false);
                }
            }
        }
        FlyoutAction::OpenSettings => open_settings(),
        FlyoutAction::Refresh => trigger_refresh(false),
        FlyoutAction::Exit => exit_app(),
    });

    unsafe {
        if !set_tray_icon_state(
            host_hwnd,
            idle_icon,
            "MiKVM — 信号源 / 背光 / 多屏键鼠控制",
            true,
        ) {
            diag_log!("TRAY", "initial NIM_ADD failed; scheduling retry timer");
            TRAY_RETRY_COUNT.store(0, Ordering::Relaxed);
            SetTimer(host_hwnd, TIMER_TRAY_RETRY, 1500, None);
        }

        // 40 ms watchdog: keeps the top-left hot corner and the global source hotkeys
        // alive even when Windows silently drops the WH_KEYBOARD_LL / WH_MOUSE_LL hooks.
        SetTimer(host_hwnd, TIMER_GLOBAL_POLL, GLOBAL_POLL_INTERVAL_MS, None);
        diag_log!("KEY", "global poll timer started ({} ms)", GLOBAL_POLL_INTERVAL_MS);

        // Register the TV-side UHID mouse at startup, while the TV is still on HDMI.
        // A later switch to the TV system then only sends HOME and the cursor is already there.
        prewarm_control();
        SetTimer(host_hwnd, TIMER_PREWARM_RETRY, 3000, None);

        let mut msg: MSG = std::mem::zeroed();
        while GetMessageW(&mut msg, ptr::null_mut(), 0, 0) > 0 {
            TranslateMessage(&msg);
            DispatchMessageW(&msg);
        }

        CoUninitialize();
    }
}
