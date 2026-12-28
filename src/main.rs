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
mod keymap;
mod keymap_ui;
mod lan_scan;
mod scrcpy_proto;
mod settings_ui;
mod sys_dll;
mod takeover;
mod update;

use crate::adb::{DeviceController, Focus};
use crate::config::{
    exe_dir, from_wide, is_system_dark_mode, resolve_asset_dir, resolve_data_dir,
    resolve_scrcpy_dir, to_wide, AppConfig, DeviceStatus, SignalSource,
};
use crate::display::{
    parse_power_broadcast, register_lid_notification, unregister_lid_notification, PowerEvent,
};
use crate::flyout::{
    create_flyout, hide_flyout, is_flyout_visible, refresh_flyout_theme,
    set_flyout_source, set_flyout_refreshing, show_flyout_near_tray,
    update_flyout_status, was_just_hidden, FlyoutAction,
};
use crate::gdi::{create_tray_icon, GdipGuard};
use crate::keymap::{KeyAction, KeyChord};
use crate::keymap_ui::refresh_keymap_theme;
use crate::lan_scan::{apply_rediscovered_address, rediscover_xiaomi_tv};
use crate::settings_ui::{refresh_settings_theme, show_settings_window};
use crate::takeover::{
    current_mode, handle_raw_input, is_channel_running, is_lid_open, is_recovering,
    log_diag_snapshot_ui, ControlStarter, TakeoverMode, TakeoverSession,
    TIMER_DEFERRED_DISPLAY_RESTORE, TIMER_IDLE_DRAIN_CLEANUP, WM_CONTROL_EXITED, WM_CONTROL_READY,
    WM_DIAG_SNAPSHOT, WM_DP_RETURNED, WM_EDGE_ENTER_TV, WM_EDGE_SENSOR_EXITED, WM_IDLE_DRAIN_DONE,
    WM_RECOVERY_FAILED, WM_TRIGGER_RETURN_DP, WM_TRIGGER_TOGGLE_FOCUS, WM_TV_CLIPBOARD,
    WM_TV_EDGE_EXIT, WM_TV_IP_UPDATED,
};
use std::cell::RefCell;
use std::ptr;
use std::sync::atomic::{AtomicBool, AtomicU32, AtomicU64, Ordering};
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
    fn GetTickCount64() -> u64;
}
use windows_sys::Win32::UI::HiDpi::{
    SetProcessDpiAwarenessContext, DPI_AWARENESS_CONTEXT_PER_MONITOR_AWARE_V2,
};
use windows_sys::Win32::UI::Input::KeyboardAndMouse::{RegisterHotKey, UnregisterHotKey};
use windows_sys::Win32::UI::Shell::{
    Shell_NotifyIconW, NIF_ICON, NIF_INFO, NIF_MESSAGE, NIF_TIP, NIIF_WARNING, NIM_ADD,
    NIM_DELETE, NIM_MODIFY, NOTIFYICONDATAW,
};
use windows_sys::Win32::UI::WindowsAndMessaging::*;

pub(crate) const HOST_CLASS: &str = "MiKVMTrayHost";
const DEFAULT_INSTANCE_MUTEX: &str = "Local\\MiKVM_SingleInstance";
const TEST_MUTEX_PREFIX: &str = "Local\\MiKVM_Test_";
const INSTANCE_MUTEX_ENV: &str = "MIKVM_MUTEX_NAME";
const TEST_EXIT_AFTER_READY_MS_ENV: &str = "MIKVM_EXIT_AFTER_READY_MS";
const TRAY_UID: u32 = 1;
const WM_TRAY_ICON: u32 = WM_APP + 1;
const WM_STATUS_UPDATED: u32 = WM_APP + 2;
const WM_SOURCE_CONFIRMED: u32 = WM_APP + 3;
const WM_SHOW_BALLOON: u32 = WM_APP + 4;
const TIMER_TRAY_RETRY: usize = 2;
const TIMER_TEST_AUTO_EXIT: usize = 3;
const MAX_TRAY_RETRIES: u32 = 10;
const HOTKEY_ID_SWITCH_SOURCE: i32 = 1;
const HOTKEY_ID_PROBE: i32 = 2;
const RETURN_HOTKEY_COOLDOWN_MS: u64 = 700;

fn resolve_instance_mutex_name(env_val: Option<&str>) -> (String, bool) {
    if let Some(raw) = env_val {
        let trimmed = raw.trim();
        if trimmed.starts_with(TEST_MUTEX_PREFIX)
            && trimmed.len() > TEST_MUTEX_PREFIX.len()
            && trimmed.len() <= 128
            && trimmed
                .bytes()
                .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'\\' | b'_' | b'-' | b'.'))
        {
            return (trimmed.to_string(), true);
        }
    }
    (DEFAULT_INSTANCE_MUTEX.to_string(), false)
}

fn parse_test_exit_delay_ms(is_test_instance: bool, env_val: Option<&str>) -> Option<u32> {
    if !is_test_instance {
        return None;
    }
    let ms = env_val?.trim().parse::<u32>().ok()?;
    Some(ms.min(10_000))
}

static TASKBAR_CREATED_MSG: AtomicU32 = AtomicU32::new(0);
static EXITING: AtomicBool = AtomicBool::new(false);
static IS_TEST_INSTANCE: AtomicBool = AtomicBool::new(false);

pub(crate) fn post_boxed_msg<T>(hwnd: HWND, msg: u32, wp: WPARAM, val: T) {
    let raw = Box::into_raw(Box::new(val));
    unsafe {
        if PostMessageW(hwnd, msg, wp, raw as LPARAM) == 0 {
            let _ = Box::from_raw(raw);
        }
    }
}

pub(crate) fn next_nonzero_u32(counter: &AtomicU32) -> u32 {
    loop {
        let next = counter.fetch_add(1, Ordering::AcqRel).wrapping_add(1);
        if next != 0 {
            return next;
        }
    }
}

pub(crate) fn next_nonzero_u64(counter: &AtomicU64, reserved: u64) -> u64 {
    loop {
        let next = counter.fetch_add(1, Ordering::AcqRel).wrapping_add(1);
        if next != 0 && next != reserved {
            return next;
        }
    }
}
static ACTIVATE_EXISTING_MSG: AtomicU32 = AtomicU32::new(0);
static TRAY_RETRY_COUNT: AtomicU32 = AtomicU32::new(0);

const IDM_OPEN: usize = 1001;
const IDM_TV: usize = 1002;
const IDM_DP: usize = 1003;
const IDM_TOGGLE_FOCUS: usize = 1004;
const IDM_TOGGLE_CTRL: usize = 1005;
const IDM_SETTINGS: usize = 1006;
const IDM_EXIT: usize = 1007;

static STATUS_REVISION: AtomicU32 = AtomicU32::new(0);
static BUSY: AtomicBool = AtomicBool::new(false);
static STARTUP_AUTO_SCAN_DONE: AtomicBool = AtomicBool::new(false);
static LAST_RETURN_TO_PC_MS: AtomicU64 = AtomicU64::new(0);

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum IdleTogglePlan {
    /// TV is already on TV system and auto-takeover is enabled: attach control without sending HOME.
    AttachControlOnly,
    /// TV is on an external PC input (or unknown): switch to TV system (with optional takeover).
    SwitchToTv { auto_takeover: bool },
    /// TV is already on TV system and auto-takeover is disabled: switch back to configured PC source.
    ReturnToPc,
}

fn decide_idle_toggle_plan(focus: Option<Focus>, auto_takeover: bool) -> IdleTogglePlan {
    match focus {
        Some(Focus::TV) if auto_takeover => IdleTogglePlan::AttachControlOnly,
        Some(Focus::TV) => IdleTogglePlan::ReturnToPc,
        Some(Focus::External) | None => IdleTogglePlan::SwitchToTv { auto_takeover },
    }
}

fn is_within_return_cooldown(last_ms: u64, now_ms: u64) -> bool {
    last_ms != 0 && now_ms.saturating_sub(last_ms) < RETURN_HOTKEY_COOLDOWN_MS
}

fn record_return_to_pc_tick() {
    let now = unsafe { GetTickCount64() }.max(1);
    LAST_RETURN_TO_PC_MS.store(now, Ordering::Release);
}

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
    starter: ControlStarter,
    idle_icon: HICON,
    active_icon: HICON,
    lid_notify: HPOWERNOTIFY,
    global_hotkey: Option<KeyChord>,
}

enum DeferredTakeoverEvent {
    DisplayChanged,
    Power(PowerEvent),
    DeferredDisplayRestore,
    ControlReady { prefer_standby: bool, generation: u32 },
    ControlExited { from_hook: bool },
    RecoveryFailed { notify: bool, generation: u32 },
    DpReturned { generation: u32, from_recovery: bool },
    ToggleFocus,
    EdgeEnterTv(usize),
    TvEdgeExit(usize),
    EdgeSensorExited { generation: u32 },
    TvClipboard(String),
    SyncConfig,
    Stop,
    StartDpWatcher,
    RestoreDisplayIfIdle,
    IdleDrainDone,
    IdleDrainTimer,
}

thread_local! {
    static APP_HOST: RefCell<Option<AppHost>> = const { RefCell::new(None) };
    // UI-thread-only TakeoverSession + re-entrant event queue: prevents same-thread SRWLOCK
    // deadlock AND RefCell double-borrow aborts when SetDisplayConfig / SetForegroundWindow /
    // ShowWindow / Shell_NotifyIconW synchronously deliver inter-thread SendMessages.
    static TAKEOVER_UI: RefCell<Option<TakeoverSession>> = const { RefCell::new(None) };
    static DEFERRED_TAKEOVER_EVENTS: RefCell<std::collections::VecDeque<DeferredTakeoverEvent>> =
        const { RefCell::new(std::collections::VecDeque::new()) };
    static DISPATCHING_TAKEOVER: std::cell::Cell<bool> = const { std::cell::Cell::new(false) };
    static PENDING_EXIT: std::cell::Cell<bool> = const { std::cell::Cell::new(false) };
}

fn dispatch_takeover_event(initial: DeferredTakeoverEvent) {
    if EXITING.load(Ordering::Acquire) {
        return;
    }
    let reentrant = DISPATCHING_TAKEOVER.with(|flag| {
        if flag.get() {
            true
        } else {
            flag.set(true);
            false
        }
    });
    if reentrant {
        // Re-entrant Win32 callback while an outer TakeoverSession call or tray update is in
        // progress: queue behind pending deferred events to preserve strict FIFO order.
        DEFERRED_TAKEOVER_EVENTS.with(|q| q.borrow_mut().push_back(initial));
        return;
    }
    struct DispatchGuard;
    impl Drop for DispatchGuard {
        fn drop(&mut self) {
            DISPATCHING_TAKEOVER.with(|f| f.set(false));
        }
    }
    let _guard = DispatchGuard;

    let mut queued = Some(initial);
    loop {
        let Some(ev) = queued.take().or_else(|| {
            DEFERRED_TAKEOVER_EVENTS.with(|q| q.borrow_mut().pop_front())
        }) else {
            break;
        };

        let mut post_update_tray = false;
        let mut post_refresh_silent_if_visible = false;
        let mut post_refresh_silent_always = false;
        let mut post_refresh_force = false;
        let mut post_recovery_balloon = false;

        let deferred = TAKEOVER_UI.with(|cell| {
            let Ok(mut slot) = cell.try_borrow_mut() else {
                return Some(ev);
            };
            if let Some(ref mut to) = *slot {
                match ev {
                    DeferredTakeoverEvent::DisplayChanged => {
                        to.on_display_changed();
                        post_update_tray = true;
                    }
                    DeferredTakeoverEvent::Power(pev) => {
                        match pev {
                            PowerEvent::LidChanged(lid) => to.on_lid_state_changed(lid),
                            PowerEvent::Suspend => to.on_power_suspend_ui(),
                            PowerEvent::Resume => {
                                post_refresh_silent_if_visible = to.on_power_resume_ui();
                            }
                        }
                        post_update_tray = true;
                    }
                    DeferredTakeoverEvent::DeferredDisplayRestore => {
                        to.on_deferred_display_restore_ui();
                        post_update_tray = true;
                    }
                    DeferredTakeoverEvent::ControlReady { prefer_standby, generation } => {
                        to.on_control_ready_ui(prefer_standby, generation);
                        post_update_tray = true;
                    }
                    DeferredTakeoverEvent::ControlExited { from_hook } => {
                        to.on_control_exited_ui(from_hook);
                        post_update_tray = true;
                    }
                    DeferredTakeoverEvent::RecoveryFailed { notify, generation } => {
                        if to.on_recovery_failed_ui(generation) {
                            post_update_tray = true;
                            post_recovery_balloon = notify;
                            post_refresh_force = true;
                        }
                    }
                    DeferredTakeoverEvent::DpReturned { generation, from_recovery } => {
                        if to.on_dp_returned_ui(generation, from_recovery) {
                            post_update_tray = true;
                            // A physical remote may have switched to a different HDMI input while
                            // the flyout is hidden; refresh unconditionally so PcSource::Auto updates.
                            post_refresh_silent_always = true;
                        }
                    }
                    DeferredTakeoverEvent::ToggleFocus => {
                        to.toggle_focus_ui();
                        post_update_tray = true;
                    }
                    DeferredTakeoverEvent::EdgeEnterTv(ratio) => {
                        to.on_edge_enter_tv_ui(ratio);
                        post_update_tray = true;
                    }
                    DeferredTakeoverEvent::TvEdgeExit(ratio) => {
                        to.on_tv_edge_exit_ui(ratio);
                        post_update_tray = true;
                    }
                    DeferredTakeoverEvent::EdgeSensorExited { generation } => {
                        to.on_edge_sensor_exited_ui(generation);
                    }
                    DeferredTakeoverEvent::TvClipboard(text) => {
                        to.on_tv_clipboard_ui(text);
                    }
                    DeferredTakeoverEvent::SyncConfig => {
                        to.sync_config();
                        post_update_tray = true;
                    }
                    DeferredTakeoverEvent::Stop => {
                        to.stop();
                        post_update_tray = true;
                    }
                    DeferredTakeoverEvent::StartDpWatcher => {
                        to.start_dp_return_watcher();
                    }
                    DeferredTakeoverEvent::RestoreDisplayIfIdle => {
                        to.restore_display_if_idle();
                    }
                    DeferredTakeoverEvent::IdleDrainDone => {
                        to.on_idle_drain_done_ui();
                    }
                    DeferredTakeoverEvent::IdleDrainTimer => {
                        to.on_idle_drain_timer_ui();
                    }
                }
            }
            None
        });

        if let Some(ev) = deferred {
            DEFERRED_TAKEOVER_EVENTS.with(|q| q.borrow_mut().push_back(ev));
            return;
        }

        if PENDING_EXIT.with(|f| f.replace(false)) {
            DEFERRED_TAKEOVER_EVENTS.with(|q| q.borrow_mut().clear());
            drop(_guard);
            exit_app();
            return;
        }

        if post_update_tray {
            sync_tray_visual(false);
        }
        if post_recovery_balloon {
            if let Some(hwnd) = with_host(|h| h.hwnd) {
                unsafe {
                    show_tray_balloon(
                        hwnd,
                        "MiKVM",
                        "电视连接已断开，后台自动重连失败，可点击托盘重连",
                    );
                }
            }
        }
        if post_refresh_force && is_flyout_visible() {
            trigger_refresh(false);
        } else if post_refresh_silent_always
            || (post_refresh_silent_if_visible && is_flyout_visible())
        {
            trigger_refresh(true);
        }
    }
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
) -> Option<(String, u64)> {
    let initial_epoch = dev.device_epoch();
    if dev.tv_address().trim().eq_ignore_ascii_case(old_addr.trim()) && dev.test_connect(old_addr)
    {
        STARTUP_AUTO_SCAN_DONE.store(true, Ordering::Release);
        if dev.device_epoch() == initial_epoch
            && dev.tv_address().trim().eq_ignore_ascii_case(old_addr.trim())
        {
            return Some((old_addr.to_string(), initial_epoch));
        }
        return None;
    }
    if let Some(found) = rediscover_xiaomi_tv(dev, old_addr, || false) {
        STARTUP_AUTO_SCAN_DONE.store(true, Ordering::Release);
        if apply_rediscovered_address(cfg, dev, old_addr, &found) {
            post_boxed_msg(
                hwnd as HWND,
                WM_TV_IP_UPDATED,
                0,
                format_rediscover_notice(old_addr, &found.addr, &found.label),
            );
            return Some((found.addr, dev.device_epoch()));
        }
        // CAS failed (e.g. user manually changed TvAddress in Settings during scan): do not
        // silently run the old action against a different TV.
        return None;
    }
    None
}

fn trigger_refresh(silent_if_connected: bool) {
    let Some((hwnd, cfg, dev, addr)) = with_host(|h| {
        let addr = h.cfg.lock().map(|c| c.tv_address.clone()).unwrap_or_default();
        (h.hwnd as usize, Arc::clone(&h.cfg), Arc::clone(&h.dev), addr)
    }) else {
        return;
    };
    let revision = next_nonzero_u32(&STATUS_REVISION);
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
            if should_scan {
                if let Some(found) = rediscover_xiaomi_tv(&dev, &addr, || false) {
                    if apply_rediscovered_address(&cfg, &dev, &addr, &found) {
                        post_boxed_msg(
                            hwnd as HWND,
                            WM_TV_IP_UPDATED,
                            0,
                            format_rediscover_notice(&addr, &found.addr, &found.label),
                        );
                    }
                    st = dev.query_status();
                }
            }
        }
        post_boxed_msg(hwnd as HWND, WM_STATUS_UPDATED, revision as WPARAM, st);
    });
}

fn handle_source_switch(explicit_src: Option<SignalSource>) {
    if BUSY.swap(true, Ordering::AcqRel) {
        return;
    }
    if explicit_src == Some(SignalSource::TvSystem) {
        hide_flyout();
    }

    let Some((hwnd, cfg, dev, starter)) = with_host(|h| {
        (
            h.hwnd as usize,
            Arc::clone(&h.cfg),
            Arc::clone(&h.dev),
            h.starter.clone(),
        )
    }) else {
        BUSY.store(false, Ordering::Release);
        return;
    };

    if explicit_src != Some(SignalSource::TvSystem) {
        dispatch_takeover_event(DeferredTakeoverEvent::Stop);
    }

    std::thread::spawn(move || {
        let (addr, auto_to) = cfg.lock()
            .map(|c| (c.tv_address.clone(), c.auto_takeover_on_tv))
            .unwrap_or_default();
        let mut confirmed = None;
        let result = (|| {
            let Some((target_addr, epoch)) =
                ensure_connected_or_rediscover(hwnd, &cfg, &dev, &addr)
            else {
                return Err(format!("无法连接到 {}", addr));
            };
            let src = match explicit_src {
                Some(s) => s,
                None => dev.resolve_pc_source_or_query_at(&target_addr, epoch)?,
            };
            let mut switch = |device: &str| {
                if dev.device_epoch() != epoch
                    || !device.trim().eq_ignore_ascii_case(target_addr.trim())
                {
                    return Err("电视地址已变更，请重新切换".into());
                }
                dev.switch_source(device, src)?;
                confirmed = Some(src);
                Ok(())
            };
            if src == SignalSource::TvSystem && auto_to {
                let params = starter.start_control_params();
                TakeoverSession::run_start_control_blocking(params, Some(&mut switch))
            } else {
                switch(&target_addr)
            }
        })();

        if let Some(src) = confirmed {
            let watch = src == SignalSource::TvSystem && auto_to && result.is_ok();
            unsafe {
                PostMessageW(hwnd as HWND, WM_SOURCE_CONFIRMED, src as WPARAM, watch as LPARAM);
            }
        }
        if let Err(reason) = result {
            diag_log!("ERR", "switch {:?}: {}", explicit_src, reason);
            let text = if confirmed.is_some() {
                format!("已切到电视，键鼠接管失败。可从托盘重试。{}", reason)
            } else {
                reason
            };
            post_boxed_msg(hwnd as HWND, WM_SHOW_BALLOON, confirmed.is_none() as WPARAM, text);
        }
        BUSY.store(false, Ordering::Release);
    });
}

fn sync_global_switch_hotkey(show_conflict_balloon: bool) {
    if IS_TEST_INSTANCE.load(Ordering::Acquire) {
        return;
    }
    let Some((hwnd, current, desired)) = with_host(|h| {
        let desired = h
            .cfg
            .lock()
            .ok()
            .and_then(|c| c.keymap.get(KeyAction::ReturnDp));
        (h.hwnd, h.global_hotkey, desired)
    }) else {
        return;
    };
    if current == desired {
        return;
    }
    if current.is_some() {
        unsafe {
            UnregisterHotKey(hwnd, HOTKEY_ID_SWITCH_SOURCE);
        }
        with_host(|h| h.global_hotkey = None);
    }
    let Some(chord) = desired else {
        return;
    };
    let ok = unsafe {
        RegisterHotKey(
            hwnd,
            HOTKEY_ID_SWITCH_SOURCE,
            chord.win32_hotkey_modifiers(),
            chord.vk as u32,
        ) != 0
    };
    if ok {
        with_host(|h| h.global_hotkey = Some(chord));
        diag_log!("HOTKEY", "registered global switch hotkey {}", chord.format());
    } else {
        let err = unsafe { GetLastError() };
        diag_log!(
            "HOTKEY",
            "RegisterHotKey({}) failed err={}",
            chord.format(),
            err
        );
        if show_conflict_balloon {
            let msg = format!(
                "全局快捷键 {} 已被系统或其他程序占用（电脑画面下将无法直接触发，控制电视时仍可回切），请在「设置 → 自定义快捷键」中修改",
                chord.format()
            );
            unsafe {
                show_tray_balloon(hwnd, "MiKVM", &msg);
            }
        }
    }
}

/// Checks whether `chord` can be registered via Win32 `RegisterHotKey` on the UI thread
/// without stealing MiKVM's own active registration.
pub(crate) fn is_global_hotkey_available(chord: KeyChord) -> bool {
    if IS_TEST_INSTANCE.load(Ordering::Acquire) {
        return true;
    }
    let Some((hwnd, current)) = with_host(|h| (h.hwnd, h.global_hotkey)) else {
        return true;
    };
    if current == Some(chord) {
        return true;
    }
    unsafe {
        let ok = RegisterHotKey(
            hwnd,
            HOTKEY_ID_PROBE,
            chord.win32_hotkey_modifiers(),
            chord.vk as u32,
        ) != 0;
        if ok {
            UnregisterHotKey(hwnd, HOTKEY_ID_PROBE);
        }
        ok
    }
}

fn handle_global_switch_hotkey() {
    if crate::keymap_ui::is_recording() {
        return;
    }
    if current_mode().is_session_active() {
        return;
    }
    let now = unsafe { GetTickCount64() };
    if is_within_return_cooldown(LAST_RETURN_TO_PC_MS.load(Ordering::Acquire), now) {
        return;
    }
    if is_recovering() {
        record_return_to_pc_tick();
        handle_source_switch(None);
        return;
    }
    handle_idle_bidirectional_switch();
}

fn handle_idle_bidirectional_switch() {
    if BUSY.swap(true, Ordering::AcqRel) {
        return;
    }
    hide_flyout();

    let Some((hwnd, cfg, dev, starter)) = with_host(|h| {
        (
            h.hwnd as usize,
            Arc::clone(&h.cfg),
            Arc::clone(&h.dev),
            h.starter.clone(),
        )
    }) else {
        BUSY.store(false, Ordering::Release);
        return;
    };

    std::thread::spawn(move || {
        let (addr, auto_to) = cfg
            .lock()
            .map(|c| (c.tv_address.clone(), c.auto_takeover_on_tv))
            .unwrap_or_default();
        let mut confirmed = None;
        let mut watch = false;
        let result = (|| {
            let Some((target_addr, epoch)) =
                ensure_connected_or_rediscover(hwnd, &cfg, &dev, &addr)
            else {
                return Err(format!("无法连接到 {}", addr));
            };
            let focus = dev.probe_focus_and_remember_at(&target_addr, epoch)?;
            match decide_idle_toggle_plan(focus, auto_to) {
                IdleTogglePlan::AttachControlOnly => {
                    diag_log!(
                        "SWITCH",
                        "global hotkey: TV already active; attaching control without HOME"
                    );
                    let params = starter.start_control_params();
                    TakeoverSession::run_start_control_blocking(params, None)?;
                    confirmed = Some(SignalSource::TvSystem);
                    watch = true;
                    Ok(())
                }
                IdleTogglePlan::SwitchToTv { auto_takeover } => {
                    let mut switch = |device: &str| {
                        if dev.device_epoch() != epoch
                            || !device.trim().eq_ignore_ascii_case(target_addr.trim())
                        {
                            return Err("电视地址已变更，请重新切换".into());
                        }
                        dev.switch_source(device, SignalSource::TvSystem)?;
                        confirmed = Some(SignalSource::TvSystem);
                        Ok(())
                    };
                    if auto_takeover {
                        let params = starter.start_control_params();
                        TakeoverSession::run_start_control_blocking(params, Some(&mut switch))?;
                        watch = true;
                        Ok(())
                    } else {
                        switch(&target_addr)
                    }
                }
                IdleTogglePlan::ReturnToPc => {
                    let src = dev.resolve_pc_source_or_query_at(&target_addr, epoch)?;
                    if dev.device_epoch() != epoch
                        || !dev.tv_address().trim().eq_ignore_ascii_case(target_addr.trim())
                    {
                        return Err("电视地址已变更，请重新切换".into());
                    }
                    dev.switch_source(&target_addr, src)?;
                    confirmed = Some(src);
                    Ok(())
                }
            }
        })();

        if let Some(src) = confirmed {
            let start_watch = watch && result.is_ok();
            unsafe {
                PostMessageW(
                    hwnd as HWND,
                    WM_SOURCE_CONFIRMED,
                    src as WPARAM,
                    start_watch as LPARAM,
                );
            }
        }
        if let Err(reason) = result {
            diag_log!("ERR", "global switch hotkey: {}", reason);
            let text = if confirmed == Some(SignalSource::TvSystem) {
                format!("已切到电视，键鼠接管失败。可从托盘重试。{}", reason)
            } else {
                reason
            };
            post_boxed_msg(hwnd as HWND, WM_SHOW_BALLOON, confirmed.is_none() as WPARAM, text);
        }
        BUSY.store(false, Ordering::Release);
    });
}

fn start_control_only() {
    if BUSY.swap(true, Ordering::AcqRel) {
        return;
    }
    let Some((hwnd, cfg, dev, starter, addr)) = with_host(|h| {
        let addr = h.cfg.lock().map(|c| c.tv_address.clone()).unwrap_or_default();
        (
            h.hwnd as usize,
            Arc::clone(&h.cfg),
            Arc::clone(&h.dev),
            h.starter.clone(),
            addr,
        )
    }) else {
        BUSY.store(false, Ordering::Release);
        return;
    };

    std::thread::spawn(move || {
        if ensure_connected_or_rediscover(hwnd, &cfg, &dev, &addr).is_some() {
            let params = starter.start_control_params();
            match TakeoverSession::run_start_control_blocking(params, None) {
                Ok(()) => unsafe {
                    PostMessageW(
                        hwnd as HWND,
                        WM_SOURCE_CONFIRMED,
                        SignalSource::TvSystem as WPARAM,
                        1,
                    );
                },
                Err(e) => {
                    diag_log!("ERR", "control-only start failed: {}", e);
                    post_boxed_msg(hwnd as HWND, WM_SHOW_BALLOON, 0, e);
                }
            }
        } else {
            diag_log!("ERR", "control-only aborted: cannot connect to {}", addr);
            post_boxed_msg(
                hwnd as HWND,
                WM_SHOW_BALLOON,
                0,
                format!("无法连接电视 {}，请检查局域网和无线 ADB", addr),
            );
        }
        BUSY.store(false, Ordering::Release);
    });
}

fn sync_tray_visual(force_add: bool) -> bool {
    let mode = current_mode();
    let recovering = is_recovering();
    let info = with_host(|h| {
        let (dp_key, focus_key) = h
            .cfg
            .lock()
            .map(|c| (c.keymap.return_dp_label(), c.keymap.toggle_focus_label()))
            .unwrap_or_else(|_| ("Ctrl+Alt+D".to_string(), Some("Ctrl+Alt+S".to_string())));
        let pc_lbl = h.dev.resolve_pc_source().short_label();
        let icon = if mode.is_tv_capturing() {
            h.active_icon
        } else {
            h.idle_icon
        };
        (h.hwnd, icon, dp_key, focus_key, pc_lbl)
    });
    if let Some((hwnd, icon, dp_key, focus_key, pc_lbl)) = info {
        let tip = if recovering {
            "MiKVM 网络波动，正在后台静默重连电视...".to_string()
        } else {
            match mode {
                TakeoverMode::TvFocused => match focus_key.as_deref() {
                    Some(fk) => {
                        format!("MiKVM 控制电视中 ({} 切电脑 / {} 回{})", fk, dp_key, pc_lbl)
                    }
                    None => format!("MiKVM 控制电视中 ({} 回{})", dp_key, pc_lbl),
                },
                TakeoverMode::TvLocked => {
                    format!("MiKVM 单屏独占电视 ({} 切回电脑 {})", dp_key, pc_lbl)
                }
                TakeoverMode::TvStandby => match focus_key.as_deref() {
                    Some(fk) => format!("MiKVM 电视待命 · 焦点在电脑 (滑边或 {} 切入)", fk),
                    None => "MiKVM 电视待命 · 焦点在电脑 (滑边切入)".to_string(),
                },
                TakeoverMode::Idle => {
                    format!("MiKVM — 信号源 / 背光 / 多屏键鼠 ({} 切电视)", dp_key)
                }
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
    let tv_hint = with_host(|h| {
        h.cfg
            .lock()
            .map(|c| c.tv_monitor_hint.clone())
            .unwrap_or_else(|_| "Mi Monitor".to_string())
    })
    .unwrap_or_else(|| "Mi Monitor".to_string());

    show_flyout_near_tray(current_mode().is_session_active(), &tv_hint, is_lid_open());
    trigger_refresh(true);
}

fn open_settings() {
    let Some((cfg, dev)) = with_host(|h| (Arc::clone(&h.cfg), Arc::clone(&h.dev))) else {
        return;
    };
    show_settings_window(
        cfg,
        dev,
        move || {
            let _ = next_nonzero_u32(&STATUS_REVISION);
            sync_global_switch_hotkey(true);
            dispatch_takeover_event(DeferredTakeoverEvent::SyncConfig);
            if is_flyout_visible() {
                trigger_refresh(false);
            }
        },
        exit_app,
    );
}

fn exit_app() {
    if DISPATCHING_TAKEOVER.with(|f| f.get()) {
        // Re-entered synchronously while `TAKEOVER_UI` is borrowed (e.g. external WM_CLOSE or
        // WM_ENDSESSION during SetDisplayConfig/SetForegroundWindow): defer until borrow ends.
        PENDING_EXIT.with(|f| f.set(true));
        return;
    }
    if EXITING.swap(true, Ordering::AcqRel) {
        return;
    }
    DEFERRED_TAKEOVER_EVENTS.with(|q| q.borrow_mut().clear());
    if let Some(mut to) = TAKEOVER_UI.with(|cell| cell.borrow_mut().take()) {
        to.stop_for_exit();
    }
    let host = APP_HOST.with(|cell| cell.borrow_mut().take());
    if let Some(h) = host {
        if h.global_hotkey.is_some() {
            unsafe {
                UnregisterHotKey(h.hwnd, HOTKEY_ID_SWITCH_SOURCE);
            }
        }
        h.dev.stop_daemon_now();
        unregister_lid_notification(h.lid_notify);
        unsafe {
            remove_tray_icon(h.hwnd);
            DestroyIcon(h.idle_icon);
            DestroyIcon(h.active_icon);
            if !h.hwnd.is_null() && IsWindow(h.hwnd) != 0 {
                DestroyWindow(h.hwnd);
            }
            PostQuitMessage(0);
        }
    } else {
        unsafe {
            PostQuitMessage(0);
        }
    }
}

unsafe fn show_right_click_menu(hwnd: HWND) {
    let mode = current_mode();
    let running = is_channel_running() || is_recovering();
    let pc_lbl = with_host(|h| h.dev.resolve_pc_source().short_label()).unwrap_or("DP");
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
    AppendMenuW(menu, MF_STRING, IDM_SETTINGS, to_wide("ADB 与多屏设置...").as_ptr());
    AppendMenuW(menu, MF_STRING, IDM_EXIT, to_wide("退出").as_ptr());

    let mut pt: POINT = std::mem::zeroed();
    GetCursorPos(&mut pt);
    SetForegroundWindow(hwnd);
    TrackPopupMenu(menu, TPM_RIGHTBUTTON | TPM_BOTTOMALIGN, pt.x, pt.y, 0, hwnd, ptr::null());
    PostMessageW(hwnd, WM_NULL, 0, 0);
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
        let ok = sync_tray_visual(true);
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
        let _ = sync_tray_visual(true);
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
            dispatch_takeover_event(DeferredTakeoverEvent::DisplayChanged);
            0
        }
        WM_TIMER => {
            if wp == TIMER_DEFERRED_DISPLAY_RESTORE {
                dispatch_takeover_event(DeferredTakeoverEvent::DeferredDisplayRestore);
                return 0;
            }
            if wp == TIMER_IDLE_DRAIN_CLEANUP {
                dispatch_takeover_event(DeferredTakeoverEvent::IdleDrainTimer);
                return 0;
            }
            if wp == TIMER_TRAY_RETRY {
                let ok = sync_tray_visual(true);
                let tries = TRAY_RETRY_COUNT.fetch_add(1, Ordering::Relaxed) + 1;
                if ok || tries >= MAX_TRAY_RETRIES {
                    KillTimer(hwnd, TIMER_TRAY_RETRY);
                    diag_log!("TRAY", "tray retry finished ok={} tries={}", ok, tries);
                }
                return 0;
            }
            if wp == TIMER_TEST_AUTO_EXIT && IS_TEST_INSTANCE.load(Ordering::Acquire) {
                KillTimer(hwnd, TIMER_TEST_AUTO_EXIT);
                diag_log!("APP", "test auto-exit timer fired; shutting down cleanly");
                exit_app();
                return 0;
            }
            DefWindowProcW(hwnd, msg, wp, lp)
        }
        WM_POWERBROADCAST => {
            if let Some(ev) = parse_power_broadcast(msg, wp, lp) {
                dispatch_takeover_event(DeferredTakeoverEvent::Power(ev));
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
                    sync_tray_visual(false);
                    DestroyIcon(old_idle);
                    DestroyIcon(old_active);
                } else {
                    DestroyIcon(new_idle);
                    DestroyIcon(new_active);
                }
                refresh_flyout_theme();
                refresh_settings_theme();
                refresh_keymap_theme();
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
                IDM_TV => handle_source_switch(Some(SignalSource::TvSystem)),
                IDM_DP => handle_source_switch(None),
                IDM_TOGGLE_FOCUS => {
                    dispatch_takeover_event(DeferredTakeoverEvent::ToggleFocus);
                }
                IDM_TOGGLE_CTRL => {
                    if is_channel_running() || is_recovering() {
                        dispatch_takeover_event(DeferredTakeoverEvent::Stop);
                    } else {
                        start_control_only();
                    }
                }
                IDM_SETTINGS => open_settings(),
                IDM_EXIT => exit_app(),
                _ => {}
            }
            0
        }
        WM_HOTKEY => {
            if wp as i32 == HOTKEY_ID_SWITCH_SOURCE {
                handle_global_switch_hotkey();
            }
            0
        }
        WM_TRIGGER_RETURN_DP => {
            record_return_to_pc_tick();
            handle_source_switch(None);
            0
        }
        WM_TRIGGER_TOGGLE_FOCUS => {
            dispatch_takeover_event(DeferredTakeoverEvent::ToggleFocus);
            0
        }
        WM_EDGE_ENTER_TV => {
            dispatch_takeover_event(DeferredTakeoverEvent::EdgeEnterTv(wp));
            0
        }
        WM_TV_EDGE_EXIT => {
            dispatch_takeover_event(DeferredTakeoverEvent::TvEdgeExit(wp));
            0
        }
        WM_EDGE_SENSOR_EXITED => {
            dispatch_takeover_event(DeferredTakeoverEvent::EdgeSensorExited {
                generation: wp as u32,
            });
            0
        }
        WM_IDLE_DRAIN_DONE => {
            dispatch_takeover_event(DeferredTakeoverEvent::IdleDrainDone);
            0
        }
        WM_TV_CLIPBOARD => {
            if lp != 0 {
                let text = Box::from_raw(lp as *mut String);
                dispatch_takeover_event(DeferredTakeoverEvent::TvClipboard(*text));
            }
            0
        }
        WM_CONTROL_READY => {
            dispatch_takeover_event(DeferredTakeoverEvent::ControlReady {
                prefer_standby: wp != 0,
                generation: lp as u32,
            });
            0
        }
        WM_CONTROL_EXITED => {
            dispatch_takeover_event(DeferredTakeoverEvent::ControlExited {
                from_hook: wp != 0,
            });
            0
        }
        WM_RECOVERY_FAILED => {
            dispatch_takeover_event(DeferredTakeoverEvent::RecoveryFailed {
                notify: wp != 0,
                generation: lp as u32,
            });
            0
        }
        WM_DP_RETURNED => {
            dispatch_takeover_event(DeferredTakeoverEvent::DpReturned {
                generation: wp as u32,
                from_recovery: lp != 0,
            });
            0
        }
        WM_STATUS_UPDATED => {
            if lp != 0 {
                let ds = Box::from_raw(lp as *mut DeviceStatus);
                if wp as u32 != STATUS_REVISION.load(Ordering::Acquire) {
                    return 0;
                }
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
        WM_SOURCE_CONFIRMED => {
            // Ignore status queries started before confirmation. The ready
            // message, if any, was posted first by the same worker.
            STATUS_REVISION.fetch_add(1, Ordering::AcqRel);
            let src = source_from_wparam(wp);
            if let Some(dev) = with_host(|h| Arc::clone(&h.dev)) {
                let mode = current_mode();
                if lp != 0 && mode.is_session_active() {
                    dispatch_takeover_event(DeferredTakeoverEvent::StartDpWatcher);
                }
                set_flyout_source(src, &dev.tv_address(), mode);
            }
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
            dispatch_takeover_event(DeferredTakeoverEvent::RestoreDisplayIfIdle);
            if wp != 0 && is_flyout_visible() {
                trigger_refresh(true);
            }
            if lp != 0 {
                let text = Box::from_raw(lp as *mut String);
                show_tray_balloon(hwnd, "MiKVM", &text);
            }
            0
        }
        WM_QUERYENDSESSION => 1,
        WM_ENDSESSION => {
            if wp != 0 {
                diag_log!("APP", "WM_ENDSESSION received; performing graceful cleanup");
                exit_app();
            }
            0
        }
        WM_CLOSE => {
            diag_log!("APP", "WM_CLOSE received; performing graceful shutdown");
            exit_app();
            0
        }
        WM_DESTROY => {
            exit_app();
            PostQuitMessage(0);
            0
        }
        _ => DefWindowProcW(hwnd, msg, wp, lp),
    }
}

fn main() {
    let mutex_env = std::env::var(INSTANCE_MUTEX_ENV).ok();
    let (mutex_name, is_test_instance) = resolve_instance_mutex_name(mutex_env.as_deref());
    IS_TEST_INSTANCE.store(is_test_instance, Ordering::Release);

    unsafe {
        let act_msg = if is_test_instance {
            0
        } else {
            RegisterWindowMessageW(to_wide("MiKVM_ActivateExisting").as_ptr())
        };
        ACTIVATE_EXISTING_MSG.store(act_msg, Ordering::Relaxed);
        let tb_msg = RegisterWindowMessageW(to_wide("TaskbarCreated").as_ptr());
        TASKBAR_CREATED_MSG.store(tb_msg, Ordering::Relaxed);

        let mutex = CreateMutexW(ptr::null(), 1, to_wide(&mutex_name).as_ptr());
        if mutex.is_null() || GetLastError() == ERROR_ALREADY_EXISTS {
            if !is_test_instance {
                let existing = FindWindowW(to_wide(HOST_CLASS).as_ptr(), ptr::null());
                if !existing.is_null() && act_msg != 0 {
                    PostMessageW(existing, act_msg, 0, 0);
                }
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
    let cfg_load_err = loaded_cfg.load_error.clone();
    let cli_debug = std::env::args().any(|a| a.eq_ignore_ascii_case("--debug-log"));
    diag::init(data_dir.join("mikvm.log"), loaded_cfg.debug_log || cli_debug);
    diag::install_panic_hook();
    if let Some(ref err) = cfg_load_err {
        diag_log!(
            "CFG",
            "failed to load existing config.ini ({}); using defaults in read-only mode to avoid clobbering",
            err
        );
    }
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
        if RegisterClassW(&wc) == 0 && GetLastError() != 1410 {
            diag_log!("ERR", "RegisterClassW(MiKVMTrayHost) failed err={}", GetLastError());
            CoUninitialize();
            return;
        }
        let hwnd = CreateWindowExW(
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
        );
        if hwnd.is_null() {
            diag_log!("ERR", "CreateWindowExW(MiKVMTrayHost) failed err={}", GetLastError());
            CoUninitialize();
            return;
        }
        hwnd
    };

    let dark_tb = is_system_dark_mode();
    let idle_icon = create_tray_icon(false, dark_tb);
    let active_icon = create_tray_icon(true, dark_tb);
    let takeover = TakeoverSession::new(
        scrcpy_dir,
        Arc::clone(&cfg),
        Arc::clone(&dev),
        host_hwnd,
    );
    let starter = takeover.starter();
    TAKEOVER_UI.with(|c| {
        *c.borrow_mut() = Some(takeover);
    });

    APP_HOST.with(|c| {
        *c.borrow_mut() = Some(AppHost {
            hwnd: host_hwnd,
            cfg: Arc::clone(&cfg),
            dev: Arc::clone(&dev),
            starter,
            idle_icon,
            active_icon,
            lid_notify: 0,
            global_hotkey: None,
        });
    });

    // Register after APP_HOST is populated so the initial synchronous/queued lid state
    // notification is never dropped even if MiKVM starts while the laptop lid is closed.
    let lid_notify = register_lid_notification(host_hwnd);
    with_host(|h| h.lid_notify = lid_notify);

    let cfg_for_flyout = Arc::clone(&cfg);
    let dev_for_flyout = Arc::clone(&dev);
    create_flyout(initial_block_edge_fs, move |act| match act {
        FlyoutAction::SwitchSource(src) => handle_source_switch(Some(src)),
        FlyoutAction::SetBacklight(v, commit) => dev_for_flyout.queue_backlight(v, commit),
        FlyoutAction::SetVolume(v) => dev_for_flyout.queue_volume(v),
        FlyoutAction::ToggleBlockEdgeFullscreen(enabled) => {
            if let Ok(mut c) = cfg_for_flyout.lock() {
                c.block_edge_on_fullscreen = enabled;
                if let Err(e) = c.save() {
                    diag_log!("CFG", "save block_edge_on_fullscreen skipped/failed: {}", e);
                }
            }
            crate::takeover::set_block_edge_on_fullscreen(enabled);
            diag_log!("EDGE", "block_edge_on_fullscreen toggled -> {}", enabled);
        }
        FlyoutAction::VisibilityChanged(vis) => {
            if vis {
                dev_for_flyout.set_keep_warm(true);
            } else if !is_channel_running() {
                dev_for_flyout.set_keep_warm(false);
            }
        }
        FlyoutAction::OpenSettings => open_settings(),
        FlyoutAction::Refresh => trigger_refresh(false),
        FlyoutAction::Exit => exit_app(),
    });

    unsafe {
        if !sync_tray_visual(true) {
            diag_log!("TRAY", "initial NIM_ADD failed; scheduling retry timer");
            TRAY_RETRY_COUNT.store(0, Ordering::Relaxed);
            SetTimer(host_hwnd, TIMER_TRAY_RETRY, 1500, None);
        } else if cfg_load_err.is_some() {
            show_tray_balloon(
                host_hwnd,
                "MiKVM 配置读取失败",
                "无法读取现有 config.ini，已按默认配置运行并禁止自动覆写。请在设置页手动保存或检查文件编码。",
            );
        }

        sync_global_switch_hotkey(cfg_load_err.is_none());

        update::signal_update_ready();

        let exit_env = std::env::var(TEST_EXIT_AFTER_READY_MS_ENV).ok();
        if let Some(delay_ms) = parse_test_exit_delay_ms(is_test_instance, exit_env.as_deref()) {
            if delay_ms == 0 {
                PostMessageW(host_hwnd, WM_CLOSE, 0, 0);
            } else {
                SetTimer(host_hwnd, TIMER_TEST_AUTO_EXIT, delay_ms, None);
            }
        }

        let mut msg: MSG = std::mem::zeroed();
        while GetMessageW(&mut msg, ptr::null_mut(), 0, 0) > 0 {
            let km_dlg = crate::keymap_ui::active_dialog_hwnd_when_not_recording();
            if !km_dlg.is_null() && IsDialogMessageW(km_dlg, &msg) != 0 {
                continue;
            }
            let st_dlg = crate::settings_ui::active_dialog_hwnd();
            if !st_dlg.is_null() && IsDialogMessageW(st_dlg, &msg) != 0 {
                continue;
            }
            TranslateMessage(&msg);
            DispatchMessageW(&msg);
        }

        // Ensure hooks, display config, daemon, and tray icon are cleaned up even if GetMessageW fails (-1).
        if !EXITING.load(Ordering::Acquire) {
            exit_app();
        }
        CoUninitialize();
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn idle_toggle_plan_covers_pc_remote_tv_and_manual_takeover_modes() {
        // AutoTakeoverOnTv=true: PC or unknown switches to TV+takeover; already on TV attaches without HOME
        assert_eq!(
            decide_idle_toggle_plan(Some(Focus::External), true),
            IdleTogglePlan::SwitchToTv { auto_takeover: true }
        );
        assert_eq!(
            decide_idle_toggle_plan(None, true),
            IdleTogglePlan::SwitchToTv { auto_takeover: true }
        );
        assert_eq!(
            decide_idle_toggle_plan(Some(Focus::TV), true),
            IdleTogglePlan::AttachControlOnly
        );

        // AutoTakeoverOnTv=false: pure bidirectional PC <-> TV source toggle
        assert_eq!(
            decide_idle_toggle_plan(Some(Focus::External), false),
            IdleTogglePlan::SwitchToTv { auto_takeover: false }
        );
        assert_eq!(
            decide_idle_toggle_plan(None, false),
            IdleTogglePlan::SwitchToTv { auto_takeover: false }
        );
        assert_eq!(
            decide_idle_toggle_plan(Some(Focus::TV), false),
            IdleTogglePlan::ReturnToPc
        );

        // Post-return cooldown prevents held ReturnDp auto-repeat from bouncing straight back to TV
        assert!(!is_within_return_cooldown(0, 100));
        assert!(is_within_return_cooldown(1000, 1000));
        assert!(is_within_return_cooldown(1000, 1699));
        assert!(!is_within_return_cooldown(1000, 1700));
        assert!(!is_within_return_cooldown(1000, 5000));
    }

    #[test]
    fn test_isolation_mutex_and_auto_exit_guards_never_affect_production() {
        assert_eq!(
            resolve_instance_mutex_name(None),
            (DEFAULT_INSTANCE_MUTEX.to_string(), false)
        );
        assert_eq!(
            resolve_instance_mutex_name(Some("")),
            (DEFAULT_INSTANCE_MUTEX.to_string(), false)
        );
        // Arbitrary or production mutex overrides are rejected
        assert_eq!(
            resolve_instance_mutex_name(Some("Local\\MiKVM_SingleInstance")),
            (DEFAULT_INSTANCE_MUTEX.to_string(), false)
        );
        assert_eq!(
            resolve_instance_mutex_name(Some("Global\\MiKVM_Test_1")),
            (DEFAULT_INSTANCE_MUTEX.to_string(), false)
        );
        assert_eq!(
            resolve_instance_mutex_name(Some("Local\\MiKVM_Test_")),
            (DEFAULT_INSTANCE_MUTEX.to_string(), false)
        );
        // Valid isolated test mutex accepted
        assert_eq!(
            resolve_instance_mutex_name(Some("Local\\MiKVM_Test_E2E_123")),
            ("Local\\MiKVM_Test_E2E_123".to_string(), true)
        );

        // Auto-exit hook is strictly ignored unless isolated test mutex is active
        assert_eq!(parse_test_exit_delay_ms(false, Some("500")), None);
        assert_eq!(parse_test_exit_delay_ms(true, None), None);
        assert_eq!(parse_test_exit_delay_ms(true, Some("not-a-num")), None);
        assert_eq!(parse_test_exit_delay_ms(true, Some("0")), Some(0));
        assert_eq!(parse_test_exit_delay_ms(true, Some("600")), Some(600));
        assert_eq!(parse_test_exit_delay_ms(true, Some("99999")), Some(10_000));
    }
}
