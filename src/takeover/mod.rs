mod dp_watcher;
mod edge;
mod hooks;
mod state;

pub use hooks::handle_raw_input;
pub use state::{
    current_mode, is_channel_running, is_lid_open, is_recovering, set_block_edge_on_fullscreen,
    TakeoverMode, WM_CONTROL_EXITED, WM_CONTROL_READY, WM_DIAG_SNAPSHOT, WM_DP_RETURNED,
    WM_EDGE_ENTER_TV, WM_EDGE_SENSOR_EXITED, WM_RECOVERY_FAILED, WM_TRIGGER_RETURN_DP,
    WM_TRIGGER_TOGGLE_FOCUS, WM_TV_CLIPBOARD, WM_TV_EDGE_EXIT, WM_TV_IP_UPDATED,
};

use crate::adb::{DeviceController, Focus};
use crate::clipboard::{
    clipboard_sequence, read_pc_clipboard_text, write_pc_clipboard_text, ClipboardSyncGuard,
};
use crate::config::AppConfig;
use crate::display::{
    is_valid_focusable_pc_window, is_window_cloaked, pick_visible_pc_window,
    query_display_topology, rect_contains, window_class_name, DisplayBackend, DisplayTopology,
    EdgeSide, SavedDisplayConfig, Win32DisplayBackend,
};
use crate::keymap::KeyMap;
use crate::scrcpy_proto::ScrcpyControlClient;
use dp_watcher::{spawn_dp_return_watcher, DpWatchHandle};
use edge::{
    create_edge_trigger_window, hide_edge_trigger_window, show_edge_trigger_window,
    spawn_tv_cursor_edge_align, TvEdgeSensor,
};
use hooks::{
    install_keyboard_hook, install_mouse_hook, release_pc_modifiers_and_swallow,
    reset_dead_client_guard, set_raw_input_device, swallow_currently_held_modifiers,
    uninstall_keyboard_hook, uninstall_mouse_hook, StickyKeysGuard,
};
use state::*;
use std::path::PathBuf;
use std::ptr;
use std::sync::atomic::{AtomicU32, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;
use windows_sys::Win32::Foundation::{HWND, LPARAM, POINT, WPARAM};
use windows_sys::Win32::UI::WindowsAndMessaging::*;

pub const TIMER_DEFERRED_DISPLAY_RESTORE: usize = 1;
const LID_OPEN_RESTORE_INITIAL_MS: u32 = 650;
const LID_OPEN_RESTORE_DEBOUNCE_MS: u32 = 250;
const LID_OPEN_RESTORE_RETRY_MS: u32 = 1000;
const MAX_EDGE_SENSOR_RESTARTS: u8 = 3;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum DisplayTimerAction {
    None,
    Schedule(u32),
    Cancel,
}

/// Coordinates multi-monitor topology queries, `TvEdgeSide` auto-persistence,
/// `AutoInternalOnTv` Extend<->Internal switching, and lid-open debounced restoration
/// through the `DisplayBackend` seam so the entire state machine is testable in memory.
struct DisplayLifecycle {
    backend: Arc<dyn DisplayBackend>,
    cfg: Arc<Mutex<AppConfig>>,
    topo: DisplayTopology,
    saved_display: SavedDisplayConfig,
    display_restore_attempt: u8,
    lid_open: bool,
}

impl DisplayLifecycle {
    fn new(backend: Arc<dyn DisplayBackend>, cfg: Arc<Mutex<AppConfig>>, lid_open: bool) -> Self {
        let (tv_hint, fallback_side) = cfg
            .lock()
            .map(|c| (c.tv_monitor_hint.clone(), c.tv_edge_side))
            .unwrap_or_else(|_| ("Mi Monitor".to_string(), EdgeSide::Left));
        let topo = backend.query_topology(&tv_hint, lid_open, fallback_side);
        persist_detected_edge_side(&cfg, &topo);
        let saved_display = SavedDisplayConfig::with_backend(Arc::clone(&backend));
        Self {
            backend,
            cfg,
            topo,
            saved_display,
            display_restore_attempt: 0,
            lid_open,
        }
    }

    fn refresh_topology(&mut self) {
        let (hint, fallback) = self
            .cfg
            .lock()
            .map(|c| (c.tv_monitor_hint.clone(), c.tv_edge_side))
            .unwrap_or_else(|_| ("Mi Monitor".to_string(), EdgeSide::Left));
        self.topo = self.backend.query_topology(&hint, self.lid_open, fallback);
        // Remember & persist auto-detected physical side whenever Extend mode gives us a real seam
        persist_detected_edge_side(&self.cfg, &self.topo);
    }

    fn has_pending_restore(&self) -> bool {
        self.saved_display.has_pending_restore()
    }

    fn on_session_ready(&mut self, prefer_standby: bool) -> (TakeoverMode, DisplayTimerAction) {
        self.display_restore_attempt = 0;
        self.saved_display.cancel_pending_restore();
        // Capture & persist the real Extend seam side BEFORE AutoInternalOnTv collapses to single-screen!
        self.refresh_topology();
        let (auto_internal, tv_hint) = self
            .cfg
            .lock()
            .map(|c| (c.auto_internal_on_tv, c.tv_monitor_hint.clone()))
            .unwrap_or((false, "Mi Monitor".to_string()));
        if auto_internal
            && self
                .saved_display
                .switch_to_internal_if_extended(&tv_hint, self.lid_open)
        {
            self.refresh_topology();
        }
        let next_mode = if self.topo.has_visible_pc() {
            if prefer_standby {
                TakeoverMode::TvStandby
            } else {
                TakeoverMode::TvFocused
            }
        } else {
            TakeoverMode::TvLocked
        };
        (next_mode, DisplayTimerAction::Cancel)
    }

    fn reconcile_active_mode(&mut self, cur: TakeoverMode) -> TakeoverMode {
        self.refresh_topology();
        match cur {
            TakeoverMode::TvLocked if self.topo.has_visible_pc() => TakeoverMode::TvFocused,
            TakeoverMode::TvFocused | TakeoverMode::TvStandby if !self.topo.has_visible_pc() => {
                TakeoverMode::TvLocked
            }
            _ => cur,
        }
    }

    fn on_lid_changed(
        &mut self,
        is_open: bool,
        cur_mode: TakeoverMode,
    ) -> (Option<TakeoverMode>, DisplayTimerAction) {
        if self.lid_open == is_open {
            return (None, DisplayTimerAction::None);
        }
        self.lid_open = is_open;
        if cur_mode.is_session_active() {
            (Some(self.reconcile_active_mode(cur_mode)), DisplayTimerAction::None)
        } else if is_open && self.saved_display.has_pending_restore() {
            // Wait briefly for Windows CCD to finish waking the internal panel and applying
            // its saved lid-open topology before restoring the user's prior Extend layout.
            self.display_restore_attempt = 0;
            (None, DisplayTimerAction::Schedule(LID_OPEN_RESTORE_INITIAL_MS))
        } else if !is_open {
            // Keep pending_restore_on_lid_open intact for the next lid-open, just stop timer.
            self.display_restore_attempt = 0;
            (None, DisplayTimerAction::Cancel)
        } else {
            (None, DisplayTimerAction::None)
        }
    }

    fn on_display_changed(
        &mut self,
        cur_mode: TakeoverMode,
    ) -> (Option<TakeoverMode>, DisplayTimerAction) {
        if cur_mode.is_session_active() {
            (Some(self.reconcile_active_mode(cur_mode)), DisplayTimerAction::None)
        } else {
            self.refresh_topology();
            if self.lid_open
                && self.saved_display.has_pending_restore()
                && self.display_restore_attempt == 0
            {
                // Windows CCD just finished switching topology after lid-open; debounce briefly
                // then restore Extend right behind it.
                (None, DisplayTimerAction::Schedule(LID_OPEN_RESTORE_DEBOUNCE_MS))
            } else {
                (None, DisplayTimerAction::None)
            }
        }
    }

    fn on_deferred_restore_timer(&mut self, cur_mode: TakeoverMode) -> DisplayTimerAction {
        if !self.lid_open
            || cur_mode.is_session_active()
            || !self.saved_display.has_pending_restore()
        {
            return DisplayTimerAction::None;
        }
        if self.saved_display.try_restore_now() {
            self.display_restore_attempt = 0;
            self.refresh_topology();
            DisplayTimerAction::None
        } else if self.display_restore_attempt == 0 {
            self.display_restore_attempt = 1;
            DisplayTimerAction::Schedule(LID_OPEN_RESTORE_RETRY_MS)
        } else {
            self.display_restore_attempt = 0;
            self.saved_display.restore_if_needed();
            self.refresh_topology();
            DisplayTimerAction::None
        }
    }

    fn on_session_stop(&mut self, sync_for_exit: bool) -> DisplayTimerAction {
        self.display_restore_attempt = 0;
        if sync_for_exit {
            self.saved_display.restore_if_needed();
        } else {
            self.saved_display.restore_or_defer(self.lid_open);
        }
        DisplayTimerAction::Cancel
    }

    fn restore_if_idle(&mut self, cur_mode: TakeoverMode, recovering: bool) {
        if !cur_mode.is_session_active() && !recovering {
            self.saved_display.restore_or_defer(self.lid_open);
        }
    }
}

pub struct TakeoverSession {
    scrcpy_dir: PathBuf,
    adb_path: PathBuf,
    cfg: Arc<Mutex<AppConfig>>,
    dev: Arc<DeviceController>,
    host_hwnd: usize,
    edge_hwnd: usize,
    client: Arc<Mutex<Option<Arc<ScrcpyControlClient>>>>,
    edge_sensor: Arc<Mutex<Option<TvEdgeSensor>>>,
    edge_sensor_gen: Arc<AtomicU32>,
    edge_sensor_restarts: u8,
    watch_handle: Mutex<Option<DpWatchHandle>>,
    watch_gen: Arc<AtomicU32>,
    recovery_gen: Arc<AtomicU32>,
    suspended_was_active: bool,
    last_resume_tick: u32,
    display: DisplayLifecycle,
    sticky_keys: StickyKeysGuard,
    saved_pc_cursor: Option<POINT>,
    last_pc_hwnd: usize,
    raw_input_active: bool,
    fence_active: bool,
    clip_guard: ClipboardSyncGuard,
}

/// Lock-free cloneable handle allowing background workers to prepare a control connection
/// without ever locking the UI-thread-owned `TakeoverSession`.
#[derive(Clone)]
pub struct ControlStarter {
    scrcpy_dir: PathBuf,
    adb_path: PathBuf,
    cfg: Arc<Mutex<AppConfig>>,
    dev: Arc<DeviceController>,
    host_hwnd: usize,
    client: Arc<Mutex<Option<Arc<ScrcpyControlClient>>>>,
    recovery_gen: Arc<AtomicU32>,
}

fn next_nonzero_gen(counter: &AtomicU32) -> u32 {
    loop {
        let next = counter.fetch_add(1, Ordering::AcqRel).wrapping_add(1);
        if next != 0 {
            return next;
        }
    }
}

impl ControlStarter {
    pub fn start_control_params(&self) -> StartControlParams {
        let generation = next_nonzero_gen(&self.recovery_gen);
        clear_recovering_all();
        StartControlParams {
            scrcpy_dir: self.scrcpy_dir.clone(),
            adb_path: self.adb_path.clone(),
            cfg: Arc::clone(&self.cfg),
            dev: Arc::clone(&self.dev),
            host_hwnd: self.host_hwnd,
            client: Arc::clone(&self.client),
            recovery_gen: Arc::clone(&self.recovery_gen),
            generation,
            lid_open: is_lid_open(),
        }
    }
}

/// Lightweight cloneable snapshot used to establish the control channel on a background thread
/// WITHOUT holding any UI-thread session lock across network/ADB I/O.
pub struct StartControlParams {
    scrcpy_dir: PathBuf,
    adb_path: PathBuf,
    cfg: Arc<Mutex<AppConfig>>,
    dev: Arc<DeviceController>,
    host_hwnd: usize,
    client: Arc<Mutex<Option<Arc<ScrcpyControlClient>>>>,
    recovery_gen: Arc<AtomicU32>,
    generation: u32,
    lid_open: bool,
}

impl TakeoverSession {
    pub fn new(
        scrcpy_dir: PathBuf,
        cfg: Arc<Mutex<AppConfig>>,
        dev: Arc<DeviceController>,
        host_hwnd: HWND,
    ) -> Self {
        let adb_path = scrcpy_dir.join("adb.exe");
        HOST_HWND_GLOBAL.store(host_hwnd as usize, Ordering::Release);
        if let Ok(mut g) = GLOBAL_DEV.lock() {
            *g = Some(Arc::clone(&dev));
        }
        let (edge_on, block_fs, res_pc, res_tv, keymap) = cfg
            .lock()
            .map(|c| {
                (
                    c.edge_switch,
                    c.block_edge_on_fullscreen,
                    c.edge_resistance_pc,
                    c.edge_resistance_tv,
                    c.keymap.clone(),
                )
            })
            .unwrap_or_else(|_| (true, false, 120, 180, KeyMap::default()));
        if let Ok(mut km) = ACTIVE_KEYMAP.lock() {
            *km = Some(keymap);
        }
        EDGE_SWITCH_ATOMIC.store(edge_on, Ordering::Relaxed);
        BLOCK_EDGE_ON_FULLSCREEN.store(block_fs, Ordering::Relaxed);
        EDGE_RES_PC.store(res_pc.clamp(0, 300), Ordering::Relaxed);
        EDGE_RES_TV.store(res_tv.clamp(0, 300), Ordering::Relaxed);

        let edge_hwnd = create_edge_trigger_window();
        LID_OPEN_ATOMIC.store(true, Ordering::Release);
        clear_recovering_all();
        let display = DisplayLifecycle::new(Arc::new(Win32DisplayBackend), Arc::clone(&cfg), true);

        Self {
            scrcpy_dir,
            adb_path,
            cfg,
            dev,
            host_hwnd: host_hwnd as usize,
            edge_hwnd: edge_hwnd as usize,
            client: Arc::new(Mutex::new(None)),
            edge_sensor: Arc::new(Mutex::new(None)),
            edge_sensor_gen: Arc::new(AtomicU32::new(0)),
            edge_sensor_restarts: 0,
            watch_handle: Mutex::new(None),
            watch_gen: Arc::new(AtomicU32::new(0)),
            recovery_gen: Arc::new(AtomicU32::new(0)),
            suspended_was_active: false,
            last_resume_tick: 0,
            display,
            sticky_keys: StickyKeysGuard::default(),
            saved_pc_cursor: None,
            last_pc_hwnd: 0,
            raw_input_active: false,
            fence_active: false,
            clip_guard: ClipboardSyncGuard::new(clipboard_sequence()),
        }
    }

    pub fn starter(&self) -> ControlStarter {
        ControlStarter {
            scrcpy_dir: self.scrcpy_dir.clone(),
            adb_path: self.adb_path.clone(),
            cfg: Arc::clone(&self.cfg),
            dev: Arc::clone(&self.dev),
            host_hwnd: self.host_hwnd,
            client: Arc::clone(&self.client),
            recovery_gen: Arc::clone(&self.recovery_gen),
        }
    }

    fn mode(&self) -> TakeoverMode {
        current_mode()
    }

    pub fn is_running(&self) -> bool {
        if let Ok(g) = self.client.lock() {
            if let Some(ref c) = *g {
                return c.is_alive();
            }
        }
        false
    }

    pub fn sync_config(&mut self) {
        let (edge_on, block_fs, res_pc, res_tv, keymap) = self
            .cfg
            .lock()
            .map(|c| {
                (
                    c.edge_switch,
                    c.block_edge_on_fullscreen,
                    c.edge_resistance_pc,
                    c.edge_resistance_tv,
                    c.keymap.clone(),
                )
            })
            .unwrap_or_else(|_| (true, false, 120, 180, KeyMap::default()));
        if let Ok(mut km) = ACTIVE_KEYMAP.lock() {
            *km = Some(keymap);
        }
        EDGE_SWITCH_ATOMIC.store(edge_on, Ordering::Relaxed);
        BLOCK_EDGE_ON_FULLSCREEN.store(block_fs, Ordering::Relaxed);
        EDGE_RES_PC.store(res_pc.clamp(0, 300), Ordering::Relaxed);
        EDGE_RES_TV.store(res_tv.clamp(0, 300), Ordering::Relaxed);
        if self.mode().is_session_active() {
            self.refresh_topology_and_reconcile();
        }
    }

    fn refresh_topology(&mut self) {
        self.display.refresh_topology();
    }

    /// Worker only. A prepared socket cannot capture input or change the PC
    /// display layout until the TV actually reports the requested source.
    pub fn run_start_control_blocking(
        params: StartControlParams,
        switch: Option<&mut dyn FnMut(&str) -> Result<(), String>>,
    ) -> Result<(), String> {
        let (addr, hint, side) = params.cfg.lock()
            .map(|c| (c.tv_address.clone(), c.tv_monitor_hint.clone(), c.tv_edge_side))
            .map_err(|_| "无法读取电视配置")?;
        let current = || params.recovery_gen.load(Ordering::Acquire) == params.generation
            && params.cfg.lock().is_ok_and(|c| c.tv_address == addr);
        let prepare = || {
            if !current() {
                return Err("接管已取消".into());
            }
            // On a second screen HOME and its read-back can take several seconds.
            // Only decide whether to reuse the socket when preparation actually runs.
            if params.client.lock().is_ok_and(|g|
                g.as_ref().is_some_and(|c| c.is_alive() && c.controls(&addr))
            ) {
                return Ok(None);
            }
            open_client(
                &params.dev, &params.adb_path, params.scrcpy_dir.join("scrcpy-server"),
                addr.clone(), params.host_hwnd,
            ).map(Some)
        };
        let prepared = if let Some(switch) = switch {
            let visible = query_display_topology(&hint, params.lid_open, side).has_visible_pc();
            prepare_for_tv(visible, prepare, || {
                if !current() {
                    return Err("接管已取消".into());
                }
                switch(&addr)
            }, |client| {
                if let Some(c) = client { c.close(); }
            })?
        } else {
            prepare()?
        };
        if !current() {
            if let Some(c) = prepared { c.close(); }
            return Err("接管已取消".into());
        }
        publish_client(
            prepared, &params.client, params.host_hwnd, false,
            &params.recovery_gen, params.generation,
        )
    }

    pub fn on_control_ready_ui(&mut self, prefer_standby: bool, generation: u32) {
        if self.recovery_gen.load(Ordering::Acquire) != generation {
            return;
        }
        let was_recovering = is_recovering();
        if !self.is_running() {
            if was_recovering {
                let next_gen = next_nonzero_gen(&self.recovery_gen);
                diag_log!("RESIL", "recovered channel dropped before ready; restarting recovery");
                self.teardown_transport_keep_display(false);
                self.spawn_recovery_worker(next_gen, &[1000, 2000, 4000], true);
            } else {
                self.stop();
            }
            return;
        }
        clear_recovering_all();
        self.suspended_was_active = false;
        reset_dead_client_guard();
        self.sync_config();
        let (target_mode, timer_act) = self.display.on_session_ready(prefer_standby);
        self.apply_display_timer(timer_act);
        self.capture_last_pc_window();
        self.capture_pc_cursor_if_visible();

        self.dev.start_persistent_shell_async();
        self.dev.set_keep_warm(true);

        self.enter_mode(target_mode);
        self.edge_sensor_restarts = 0;
        self.start_edge_sensor_async(0);
        if prefer_standby {
            self.start_dp_return_watcher();
        }
    }

    pub fn on_edge_sensor_exited_ui(&mut self, generation: u32) {
        if self.edge_sensor_gen.load(Ordering::Acquire) != generation
            || !self.mode().is_session_active()
            || !self.is_running()
        {
            return;
        }
        if self.edge_sensor_restarts >= MAX_EDGE_SENSOR_RESTARTS {
            diag_log!(
                "EDGE",
                "MiTVEdge exited unexpectedly; restart cap ({}) reached for this session",
                MAX_EDGE_SENSOR_RESTARTS
            );
            return;
        }
        self.edge_sensor_restarts += 1;
        diag_log!(
            "EDGE",
            "MiTVEdge exited unexpectedly; scheduling auto-restart {}/{}",
            self.edge_sensor_restarts,
            MAX_EDGE_SENSOR_RESTARTS
        );
        self.start_edge_sensor_async(1500);
    }

    /// Unexpected control channel disconnect (e.g. Wi-Fi drop):
    /// immediately releases PC hooks so Windows never freezes, then runs bounded silent recovery.
    pub fn on_control_exited_ui(&mut self, from_hook: bool) {
        if from_hook {
            diag_log!("HOOK", "dead TV channel detected in hook; passing input to PC & triggering exit");
        }
        if !self.mode().is_session_active() || is_recovering() {
            return;
        }
        let Some(gen) = claim_disconnect(&self.client, &self.recovery_gen, |c| c.is_alive()) else {
            return;
        };
        diag_log!("RESIL", "control channel exited unexpectedly; starting backoff recovery");
        self.teardown_transport_keep_display(false);
        self.spawn_recovery_worker(gen, &[1000, 2000, 4000], true);
    }

    /// PC entering sleep/hibernation: cleanly release hooks and close live sockets so wake never hangs.
    pub fn on_power_suspend_ui(&mut self) {
        let was_active = self.mode().is_session_active() || is_recovering();
        diag_log!("POWER", "suspend was_active={}", was_active);
        self.suspended_was_active |= was_active;
        self.last_resume_tick = 0;
        let _ = next_nonzero_gen(&self.recovery_gen);
        clear_recovering_all();
        if was_active {
            self.teardown_transport_keep_display(false);
        }
        let dev = Arc::clone(&self.dev);
        std::thread::spawn(move || dev.reset_stale_connections());
    }

    pub fn on_recovery_failed_ui(&mut self, gen: u32) -> bool {
        if self.recovery_gen.load(Ordering::Acquire) != gen {
            return false;
        }
        self.stop();
        true
    }

    pub fn on_dp_returned_ui(&mut self, gen: u32, from_recovery: bool) -> bool {
        if !dp_return_gen_matches(
            gen,
            from_recovery,
            self.watch_gen.load(Ordering::Acquire),
            self.recovery_gen.load(Ordering::Acquire),
        ) {
            return false;
        }
        self.stop();
        true
    }

    /// Restores any saved Extend display layout if the session is currently `Idle` and not
    /// recovering (prevents stranding `AutoInternalOnTv` if a manual switch preempted recovery and failed).
    pub fn restore_display_if_idle(&mut self) {
        self.display.restore_if_idle(self.mode(), is_recovering());
    }

    /// PC resumed from sleep: debounce duplicate resume events, reset stale ADB pipes,
    /// and silently recover active TV sessions once Wi-Fi re-associates.
    /// Returns `true` if a non-session silent status refresh should be triggered.
    pub fn on_power_resume_ui(&mut self) -> bool {
        let now = get_tick_count();
        if self.last_resume_tick != 0 && now.wrapping_sub(self.last_resume_tick) < 3000 {
            return false;
        }
        self.last_resume_tick = now;
        self.refresh_topology();
        diag_log!("POWER", "resume suspended_was_active={}", self.suspended_was_active);

        if self.suspended_was_active {
            self.suspended_was_active = false;
            let gen = next_nonzero_gen(&self.recovery_gen);
            self.spawn_recovery_worker(gen, &[2000, 3000, 4000], false);
            return false;
        }
        let dev = Arc::clone(&self.dev);
        std::thread::spawn(move || dev.reset_stale_connections());
        true
    }

    fn teardown_transport_keep_display(&mut self, sync_for_exit: bool) {
        self.enter_mode(TakeoverMode::Idle);
        reset_dead_client_guard();
        self.stop_edge_sensor(sync_for_exit);
        self.stop_dp_return_watcher(sync_for_exit);
        self.dev.stop_persistent_shell_async();
        self.dev.set_keep_warm(false);

        if let Ok(mut gg) = GLOBAL_CLIENT.lock() {
            *gg = None;
        }
        let taken = self.client.lock().ok().and_then(|mut g| g.take());
        if let Some(c) = taken {
            if sync_for_exit {
                c.close_sync();
            } else {
                c.close();
            }
        }
    }

    fn spawn_recovery_worker(&self, gen: u32, backoffs_ms: &[u64], notify_on_fail: bool) {
        set_recovering_gen(gen);

        let gen_ref = Arc::clone(&self.recovery_gen);
        let cfg_ref = Arc::clone(&self.cfg);
        let dev = Arc::clone(&self.dev);
        let adb_path = self.adb_path.clone();
        let server_path = self.scrcpy_dir.join("scrcpy-server");
        let host = self.host_hwnd;
        let client_slot = Arc::clone(&self.client);
        let schedule = backoffs_ms.to_vec();

        std::thread::spawn(move || {
            let cancelled = || gen_ref.load(Ordering::Acquire) != gen;
            let live_addr = || {
                cfg_ref
                    .lock()
                    .map(|c| c.tv_address.clone())
                    .unwrap_or_default()
            };

            for (attempt, &delay_ms) in schedule.iter().enumerate() {
                let mut slept = 0u64;
                while slept < delay_ms {
                    if cancelled() {
                        return;
                    }
                    let step = (delay_ms - slept).min(150);
                    std::thread::sleep(Duration::from_millis(step));
                    slept += step;
                }
                if cancelled() {
                    return;
                }
                if attempt == 0 {
                    dev.reset_stale_connections();
                }
                if !dev.reconnect_force() || cancelled() {
                    continue;
                }
                match dev.query_focus() {
                    Some(Focus::External) => {
                        // Display already switched back to DP/HDMI while offline.
                        // Guard with cancelled() + CAS on generation so a stale worker never clears a newer recovery!
                        if !cancelled() && clear_recovering_if_gen(gen) {
                            unsafe {
                                // lParam = 1 marks recovery-originated return (validated against recovery_gen)
                                PostMessageW(host as HWND, WM_DP_RETURNED, gen as WPARAM, 1);
                            }
                        }
                        return;
                    }
                    Some(Focus::TV) => {
                        let cur_addr = live_addr();
                        if connect_and_install_client(
                            &dev,
                            &adb_path,
                            server_path.clone(),
                            cur_addr,
                            host,
                            &client_slot,
                            &gen_ref,
                            gen,
                        )
                        .is_ok()
                        {
                            return;
                        }
                    }
                    None => {}
                }
            }

            // Router DHCP IP-change fallback: if direct reconnect to old IP failed, scan LAN once
            // for a verified Xiaomi/Redmi TV/monitor and auto-update config.ini if found.
            if !cancelled() {
                let scan_old_addr = live_addr();
                let gen_scan = Arc::clone(&gen_ref);
                if let Some(found) = crate::lan_scan::rediscover_xiaomi_tv(
                    &dev,
                    &scan_old_addr,
                    move || gen_scan.load(Ordering::Acquire) != gen,
                ) {
                    if !cancelled()
                        && crate::lan_scan::apply_rediscovered_address(
                            &cfg_ref,
                            &dev,
                            &scan_old_addr,
                            &found,
                        )
                    {
                        let notify_ip_updated = |verb: &str| {
                            let raw = Box::into_raw(Box::new(format!(
                                "检测到电视 IP 变更为 {}（{}），{}",
                                found.addr, found.label, verb
                            )));
                            unsafe {
                                if PostMessageW(host as HWND, WM_TV_IP_UPDATED, 0, raw as LPARAM) == 0 {
                                    let _ = Box::from_raw(raw);
                                }
                            }
                        };
                        match dev.query_focus() {
                            Some(Focus::External) => {
                                if !cancelled() && clear_recovering_if_gen(gen) {
                                    notify_ip_updated("已自动更新地址");
                                    unsafe {
                                        PostMessageW(host as HWND, WM_DP_RETURNED, gen as WPARAM, 1);
                                    }
                                }
                                return;
                            }
                            Some(Focus::TV) => {
                                if connect_and_install_client(
                                    &dev,
                                    &adb_path,
                                    server_path.clone(),
                                    found.addr.clone(),
                                    host,
                                    &client_slot,
                                    &gen_ref,
                                    gen,
                                )
                                .is_ok()
                                {
                                    notify_ip_updated("已自动更新并重连");
                                    return;
                                }
                            }
                            None => {}
                        }
                    }
                }
            }

            if !cancelled() && clear_recovering_if_gen(gen) {
                unsafe {
                    PostMessageW(
                        host as HWND,
                        WM_RECOVERY_FAILED,
                        if notify_on_fail { 1 } else { 0 },
                        gen as LPARAM,
                    );
                }
            }
        });
    }

    fn capture_pc_cursor_if_visible(&mut self) {
        unsafe {
            let mut pt: POINT = std::mem::zeroed();
            if GetCursorPos(&mut pt) != 0 {
                if self
                    .display
                    .topo
                    .visible_pc_monitors
                    .iter()
                    .any(|m| rect_contains(&m.rect, pt.x, pt.y))
                {
                    self.saved_pc_cursor = Some(pt);
                }
            }
        }
    }

    /// Parks the Windows cursor out of sight while controlling the TV:
    /// - Extend mode with ghost TV monitor: inside the invisible 27U ghost rect (100% hidden on laptop!)
    /// - Single-screen / Duplicate mode: extreme bottom-right pixel of PC monitor (arrow off-screen!)
    fn park_pc_cursor_hidden(&self) {
        unsafe {
            if let Some(ref ghost) = self.display.topo.tv_ghost_monitor {
                let gx = ghost.rect.left + ((ghost.rect.right - ghost.rect.left) / 4).min(160);
                let gy = ghost.rect.top + ((ghost.rect.bottom - ghost.rect.top) / 4).min(160);
                SetCursorPos(gx, gy);
            } else if let Some(pc) = self.display.topo.visible_pc_monitors.first() {
                SetCursorPos(pc.rect.right - 1, pc.rect.bottom - 1);
            }
        }
    }

    fn desired_tv_edge_side(&self) -> TvStripSide {
        let edge_on = EDGE_SWITCH_ATOMIC.load(Ordering::Relaxed);
        // Keep the 3px transparent TV strip warm/VISIBLE during both TvFocused AND TvStandby
        // (zero interference while user is on PC, and 0ms WindowManager redraw latency on re-entry!).
        // Only hide it in TvLocked (single-screen) or Idle or when edge_switch is disabled.
        let mode = self.mode();
        if (mode == TakeoverMode::TvFocused || mode == TakeoverMode::TvStandby) && edge_on {
            if let Some(pc_side) = self.display.topo.edge_side {
                return tv_strip_for_pc_edge(pc_side);
            }
        }
        TvStripSide::None
    }

    fn sync_tv_edge_sensor_side(&self) {
        let side = self.desired_tv_edge_side();
        TV_STRIP_SIDE.store(side as u8, Ordering::Release);
        TV_EDGE_ACTIVE.store(false, Ordering::Release);
        TV_EDGE_PUSH_ACCUM.store(0, Ordering::Relaxed);
        if let Ok(g) = self.edge_sensor.try_lock() {
            if let Some(ref sensor) = *g {
                sensor.set_side(side.as_cmd());
            }
        }
    }

    fn start_edge_sensor_async(&self, delay_ms: u64) {
        let gen = self.edge_sensor_gen.fetch_add(1, Ordering::AcqRel).wrapping_add(1);
        let gen_ref = Arc::clone(&self.edge_sensor_gen);
        let slot = Arc::clone(&self.edge_sensor);
        let dev = Arc::clone(&self.dev);
        let adb_path = self.adb_path.clone();
        let host = self.host_hwnd;
        let addr = self
            .cfg
            .lock()
            .map(|c| c.tv_address.clone())
            .unwrap_or_default();
        let init_side = self.desired_tv_edge_side().as_cmd();

        std::thread::spawn(move || {
            // Take prior sensor under lock and shut it down OUTSIDE the lock.
            let prev = slot.lock().ok().and_then(|mut g| g.take());
            if let Some(old) = prev {
                old.shutdown();
            }
            if delay_ms > 0 {
                let mut slept = 0u64;
                while slept < delay_ms {
                    if gen_ref.load(Ordering::Acquire) != gen || !current_mode().is_session_active() {
                        return;
                    }
                    let step = (delay_ms - slept).min(150);
                    std::thread::sleep(Duration::from_millis(step));
                    slept += step;
                }
            }
            if gen_ref.load(Ordering::Acquire) != gen || !current_mode().is_session_active() {
                return;
            }
            let gen_for_exit = gen;
            if let Some(sensor) = TvEdgeSensor::start(&dev, &adb_path, &addr, init_side, move || {
                if host != 0 {
                    unsafe {
                        PostMessageW(host as HWND, WM_EDGE_SENSOR_EXITED, gen_for_exit as WPARAM, 0);
                    }
                }
            }) {
                // Re-validate generation & active mode INSIDE `slot.lock()` to close the TOCTOU window
                // against concurrent `stop_edge_sensor()` or mode/lid changes.
                let displaced_or_cancelled = if let Ok(mut g) = slot.lock() {
                    if gen_ref.load(Ordering::Acquire) != gen || !current_mode().is_session_active() {
                        Some(sensor)
                    } else {
                        let live_cmd =
                            TvStripSide::from_u8(TV_STRIP_SIDE.load(Ordering::Acquire)).as_cmd();
                        if live_cmd != init_side {
                            sensor.set_side(live_cmd);
                        }
                        g.replace(sensor)
                    }
                } else {
                    Some(sensor)
                };
                if let Some(extra) = displaced_or_cancelled {
                    extra.shutdown();
                }
            }
        });
    }

    fn stop_edge_sensor(&self, sync_for_exit: bool) {
        let gen = self.edge_sensor_gen.fetch_add(1, Ordering::AcqRel).wrapping_add(1);
        TV_STRIP_SIDE.store(TvStripSide::None as u8, Ordering::Release);
        TV_EDGE_ACTIVE.store(false, Ordering::Release);
        TV_EDGE_PUSH_ACCUM.store(0, Ordering::Relaxed);
        let slot = Arc::clone(&self.edge_sensor);
        if sync_for_exit {
            let old = slot.lock().ok().and_then(|mut g| g.take());
            if let Some(sensor) = old {
                sensor.shutdown();
            }
            return;
        }
        let gen_ref = Arc::clone(&self.edge_sensor_gen);
        std::thread::spawn(move || {
            if gen_ref.load(Ordering::Acquire) != gen {
                return;
            }
            let old = slot.lock().ok().and_then(|mut g| {
                if gen_ref.load(Ordering::Acquire) == gen {
                    g.take()
                } else {
                    None
                }
            });
            if let Some(sensor) = old {
                sensor.shutdown();
            }
        });
    }

    pub fn toggle_focus_ui(&mut self) -> TakeoverMode {
        match self.mode() {
            TakeoverMode::TvFocused => {
                self.refresh_topology();
                if self.display.topo.has_visible_pc() {
                    TV_LAST_EXITED_BY_EDGE.store(false, Ordering::Release);
                    self.enter_mode(TakeoverMode::TvStandby);
                } else {
                    self.enter_mode(TakeoverMode::TvLocked);
                }
            }
            TakeoverMode::TvStandby => {
                TV_LAST_EXITED_BY_EDGE.store(false, Ordering::Release);
                self.refresh_topology();
                self.capture_last_pc_window();
                self.capture_pc_cursor_if_visible();
                if self.display.topo.has_visible_pc() {
                    self.enter_mode(TakeoverMode::TvFocused);
                } else {
                    self.enter_mode(TakeoverMode::TvLocked);
                }
            }
            TakeoverMode::TvLocked => {
                TV_LAST_EXITED_BY_EDGE.store(false, Ordering::Release);
                // Re-check if user opened lid or plugged a screen
                self.refresh_topology();
                if self.display.topo.has_visible_pc() {
                    self.enter_mode(TakeoverMode::TvStandby);
                }
            }
            TakeoverMode::Idle => {}
        }
        self.mode()
    }

    pub fn on_edge_enter_tv_ui(&mut self, entry_ratio_10k: usize) {
        if self.mode() != TakeoverMode::TvStandby {
            return;
        }
        diag_log!("EDGE", "PC -> TV ratio_10k={}", entry_ratio_10k);
        self.refresh_topology();
        self.capture_last_pc_window();
        // Save matching PC edge point in case the user later returns via hotkey
        self.saved_pc_cursor = Some(self.display.topo.point_on_pc_edge(entry_ratio_10k));
        if self.display.topo.has_visible_pc() {
            self.enter_mode(TakeoverMode::TvFocused);
            if let Some(client) = self.client.lock().ok().and_then(|g| g.clone()) {
                spawn_tv_cursor_edge_align(client, entry_ratio_10k);
            }
        } else {
            self.enter_mode(TakeoverMode::TvLocked);
        }
    }

    /// Phase 2 entry point: called when TV-side 3px edge overlay + outward push exits back to PC.
    pub fn on_tv_edge_exit_ui(&mut self, y_ratio_10k: usize) {
        if self.mode() != TakeoverMode::TvFocused {
            return;
        }
        diag_log!("EDGE", "TV -> PC ratio_10k={}", y_ratio_10k);
        self.refresh_topology();
        if !self.display.topo.has_visible_pc() {
            return;
        }
        TV_LAST_EXITED_BY_EDGE.store(true, Ordering::Release);
        let pt = self.display.topo.point_on_pc_edge(y_ratio_10k);
        self.saved_pc_cursor = Some(pt);
        self.enter_mode(TakeoverMode::TvStandby);
    }

    pub fn on_lid_state_changed(&mut self, is_open: bool) {
        let prev = LID_OPEN_ATOMIC.swap(is_open, Ordering::AcqRel);
        if prev != is_open {
            let cur_mode = self.mode();
            diag_log!(
                "POWER",
                "lid changed {} -> {} mode={:?} pending_restore={}",
                prev,
                is_open,
                cur_mode,
                self.display.has_pending_restore()
            );
            let (reconciled, timer_act) = self.display.on_lid_changed(is_open, cur_mode);
            self.apply_display_timer(timer_act);
            if let Some(next_mode) = reconciled {
                self.apply_reconciled_mode(cur_mode, next_mode);
            }
        }
    }

    pub fn on_display_changed(&mut self) {
        let cur_mode = self.mode();
        let (reconciled, timer_act) = self.display.on_display_changed(cur_mode);
        self.apply_display_timer(timer_act);
        if let Some(next_mode) = reconciled {
            self.apply_reconciled_mode(cur_mode, next_mode);
        }
    }

    pub fn on_deferred_display_restore_ui(&mut self) {
        self.kill_deferred_display_restore_timer();
        let timer_act = self.display.on_deferred_restore_timer(self.mode());
        self.apply_display_timer(timer_act);
    }

    fn apply_display_timer(&self, action: DisplayTimerAction) {
        match action {
            DisplayTimerAction::None => {}
            DisplayTimerAction::Schedule(delay_ms) => {
                self.schedule_deferred_display_restore(delay_ms);
            }
            DisplayTimerAction::Cancel => {
                self.kill_deferred_display_restore_timer();
            }
        }
    }

    fn schedule_deferred_display_restore(&self, delay_ms: u32) {
        if self.host_hwnd != 0 {
            unsafe {
                SetTimer(
                    self.host_hwnd as HWND,
                    TIMER_DEFERRED_DISPLAY_RESTORE,
                    delay_ms,
                    None,
                );
            }
        }
    }

    fn kill_deferred_display_restore_timer(&self) {
        if self.host_hwnd != 0 {
            unsafe {
                KillTimer(self.host_hwnd as HWND, TIMER_DEFERRED_DISPLAY_RESTORE);
            }
        }
    }

    fn refresh_topology_and_reconcile(&mut self) {
        let cur = self.mode();
        let next = self.display.reconcile_active_mode(cur);
        self.apply_reconciled_mode(cur, next);
    }

    fn apply_reconciled_mode(&mut self, cur: TakeoverMode, next: TakeoverMode) {
        if next != cur {
            self.enter_mode(next);
            return;
        }
        match cur {
            TakeoverMode::TvFocused => {
                self.sync_tv_edge_sensor_side();
            }
            TakeoverMode::TvStandby => {
                self.sync_tv_edge_sensor_side();
                self.apply_standby_edge_or_fence();
            }
            TakeoverMode::TvLocked | TakeoverMode::Idle => {}
        }
    }

    fn enter_mode(&mut self, next: TakeoverMode) {
        let prev = self.mode();
        if prev != next {
            diag_log!(
                "MODE",
                "{:?} -> {:?} visible_pc={}",
                prev,
                next,
                self.display.topo.visible_pc_monitors.len()
            );
        }

        // When entering TV capture from PC (Idle/TvStandby), flush any held Windows modifiers
        // BEFORE switching MODE_ATOMIC so Windows never gets stuck with Ctrl/Shift/Alt held!
        if next.is_tv_capturing() && !prev.is_tv_capturing() {
            release_pc_modifiers_and_swallow();
        }

        MODE_ATOMIC.store(next as u8, Ordering::Release);

        match next {
            TakeoverMode::Idle => {
                TV_ALIGN_GEN.fetch_add(1, Ordering::AcqRel);
                TV_ALIGNING.store(false, Ordering::Release);
                TV_LAST_EXITED_BY_EDGE.store(false, Ordering::Release);
                HELD_MODS.store(0, Ordering::Release);
                TV_LBUTTON_DOWN.store(false, Ordering::Release);
                TV_STRIP_SIDE.store(TvStripSide::None as u8, Ordering::Release);
                TV_EDGE_ACTIVE.store(false, Ordering::Release);
                TV_EDGE_PUSH_ACCUM.store(0, Ordering::Relaxed);
                self.sticky_keys.restore();
                self.release_fence();
                self.hide_edge_trigger();
                self.set_raw_input(false);
                uninstall_mouse_hook();
                uninstall_keyboard_hook();
                // Restore remembered PC cursor if it was parked hidden
                if prev.is_tv_capturing() {
                    if let Some(pt) = self.saved_pc_cursor.take() {
                        unsafe {
                            SetCursorPos(pt.x, pt.y);
                        }
                    }
                }
            }
            TakeoverMode::TvLocked | TakeoverMode::TvFocused => {
                if next == TakeoverMode::TvLocked {
                    TV_LAST_EXITED_BY_EDGE.store(false, Ordering::Release);
                }
                // Preserve physically held modifiers & mouse button when switching between
                // TvFocused <-> TvLocked (both actively capture input) so lid/hotplug events
                // never drop held modifier metastates or orphan Android key-up events.
                if !prev.is_tv_capturing() {
                    HELD_MODS.store(0, Ordering::Release);
                    TV_LBUTTON_DOWN.store(false, Ordering::Release);
                    let now = get_tick_count();
                    TV_ENTER_GRACE_UNTIL.store(now.wrapping_add(TV_ENTER_GRACE_MS), Ordering::Release);
                }
                self.sticky_keys.suppress();
                self.release_fence();
                self.hide_edge_trigger();
                // Hide Windows cursor off the visible laptop screen while controlling TV
                self.park_pc_cursor_hidden();
                install_keyboard_hook();
                install_mouse_hook();
                self.set_raw_input(true);
                self.sync_tv_edge_sensor_side();
                self.sync_pc_clipboard_to_tv_if_changed();
            }
            TakeoverMode::TvStandby => {
                TV_ALIGN_GEN.fetch_add(1, Ordering::AcqRel);
                TV_ALIGNING.store(false, Ordering::Release);
                TV_LBUTTON_DOWN.store(false, Ordering::Release);
                self.sticky_keys.restore();
                self.sync_tv_edge_sensor_side();
                // Release any held keys/buttons on TV first so zero stuck keys!
                if prev.is_tv_capturing() {
                    swallow_currently_held_modifiers();
                    if let Ok(g) = self.client.lock() {
                        if let Some(ref c) = *g {
                            c.release_all_inputs();
                        }
                    }
                } else {
                    HELD_MODS.store(0, Ordering::Release);
                }
                self.set_raw_input(false);
                uninstall_mouse_hook();
                install_keyboard_hook(); // Keeps only ToggleFocus / ReturnDp active!
                // Restore remembered PC cursor position (for hotkey) or matched edge point (for edge exit)
                let pt = self
                    .saved_pc_cursor
                    .filter(|p| {
                        self.display
                            .topo
                            .visible_pc_monitors
                            .iter()
                            .any(|m| rect_contains(&m.rect, p.x, p.y))
                    })
                    .unwrap_or(self.display.topo.return_cursor_pt);
                unsafe {
                    SetCursorPos(pt.x, pt.y);
                }
                self.restore_visible_pc_focus();
                self.apply_standby_edge_or_fence();
            }
        }
    }

    fn apply_standby_edge_or_fence(&mut self) {
        let edge_on = self
            .cfg
            .lock()
            .map(|c| c.edge_switch)
            .unwrap_or(true);
        if edge_on {
            self.release_fence();
            self.show_edge_trigger();
        } else {
            self.hide_edge_trigger();
            if let Some(r) = self.display.topo.pc_fence_rect {
                unsafe {
                    ClipCursor(&r);
                }
                self.fence_active = true;
            } else {
                self.release_fence();
            }
        }
    }

    fn release_fence(&mut self) {
        if self.fence_active {
            unsafe {
                ClipCursor(ptr::null());
            }
            self.fence_active = false;
        }
    }

    fn show_edge_trigger(&self) {
        show_edge_trigger_window(self.edge_hwnd as HWND, &self.display.topo);
    }

    fn hide_edge_trigger(&self) {
        hide_edge_trigger_window(self.edge_hwnd as HWND);
    }

    fn capture_last_pc_window(&mut self) {
        let ghost = self.display.topo.tv_ghost_monitor.as_ref().map(|m| m.rect);
        unsafe {
            let fg = GetForegroundWindow();
            if fg.is_null() || fg == self.host_hwnd as HWND || fg == self.edge_hwnd as HWND {
                return;
            }
            if is_valid_focusable_pc_window(fg, ghost) {
                self.last_pc_hwnd = fg as usize;
            }
        }
    }

    fn restore_visible_pc_focus(&self) {
        let ghost = self.display.topo.tv_ghost_monitor.as_ref().map(|m| m.rect);
        unsafe {
            // If Windows already has a valid visible non-cloaked PC window focused (not stranded
            // on the invisible ghost TV monitor), leave focus untouched so we never steal it into
            // a stale or hidden system window!
            let cur_fg = GetForegroundWindow();
            if !cur_fg.is_null()
                && cur_fg != self.host_hwnd as HWND
                && cur_fg != self.edge_hwnd as HWND
                && is_valid_focusable_pc_window(cur_fg, ghost)
            {
                return;
            }
            let mut target: HWND = self.last_pc_hwnd as HWND;
            let valid = !target.is_null()
                && IsWindow(target) != 0
                && is_valid_focusable_pc_window(target, ghost);
            if !valid {
                target = pick_visible_pc_window(ghost)
                    .unwrap_or(ptr::null_mut());
            }
            if !target.is_null() {
                let cls = window_class_name(target);
                let mut r: windows_sys::Win32::Foundation::RECT = std::mem::zeroed();
                let _ = GetWindowRect(target, &mut r);
                diag_log!(
                    "FOCUS",
                    "restore_visible_pc_focus -> cls={} rect=({},{},{},{}) fallback={}",
                    cls,
                    r.left,
                    r.top,
                    r.right,
                    r.bottom,
                    !valid
                );
                SetForegroundWindow(target);
            }
        }
    }

    fn sync_pc_clipboard_to_tv_if_changed(&mut self) {
        let enabled = self
            .cfg
            .lock()
            .map(|c| c.clipboard_sync)
            .unwrap_or(true);
        if let Some(text) =
            self.clip_guard
                .take_pc_to_tv(enabled, clipboard_sequence(), read_pc_clipboard_text)
        {
            if let Ok(g) = self.client.lock() {
                if let Some(ref c) = *g {
                    c.set_tv_clipboard(&text, false);
                }
            }
        }
    }

    pub fn on_tv_clipboard_ui(&mut self, text: String) {
        let enabled = self
            .cfg
            .lock()
            .map(|c| c.clipboard_sync)
            .unwrap_or(true);
        let host = self.host_hwnd as HWND;
        self.clip_guard
            .apply_tv_to_pc(enabled, &text, |t| write_pc_clipboard_text(host, t));
    }

    pub fn start_dp_return_watcher(&self) {
        self.stop_dp_return_watcher(false);
        let watch_gen = self.watch_gen.fetch_add(1, Ordering::AcqRel).wrapping_add(1);
        let dev = Arc::clone(&self.dev);
        let adb_path = self.adb_path.clone();
        let addr = self
            .cfg
            .lock()
            .map(|c| c.tv_address.clone())
            .unwrap_or_default();
        let handle = spawn_dp_return_watcher(dev, adb_path, addr, self.host_hwnd, watch_gen);
        if let Ok(mut g) = self.watch_handle.lock() {
            *g = Some(handle);
        }
    }

    fn stop_dp_return_watcher(&self, sync_for_exit: bool) {
        self.watch_gen.fetch_add(1, Ordering::AcqRel);
        let handle = self.watch_handle.lock().ok().and_then(|mut g| g.take());
        if let Some(handle) = handle {
            if sync_for_exit {
                handle.cancel_sync();
            } else {
                handle.cancel_async();
            }
        }
    }

    pub fn stop(&mut self) {
        let _ = next_nonzero_gen(&self.recovery_gen);
        clear_recovering_all();
        self.suspended_was_active = false;
        self.teardown_transport_keep_display(false);
        let timer_act = self.display.on_session_stop(false);
        self.apply_display_timer(timer_act);
    }

    pub fn stop_for_exit(&mut self) {
        let _ = next_nonzero_gen(&self.recovery_gen);
        clear_recovering_all();
        self.suspended_was_active = false;
        self.teardown_transport_keep_display(true);
        let timer_act = self.display.on_session_stop(true);
        self.apply_display_timer(timer_act);
        if self.edge_hwnd != 0 {
            let h = self.edge_hwnd as HWND;
            self.edge_hwnd = 0;
            unsafe {
                DestroyWindow(h);
            }
        }
    }

    fn set_raw_input(&mut self, enable: bool) {
        if self.raw_input_active == enable {
            return;
        }
        if set_raw_input_device(self.host_hwnd as HWND, enable) {
            self.raw_input_active = enable;
        }
    }
}

pub fn log_diag_snapshot_ui(payload: WPARAM) {
    use windows_sys::Win32::UI::Input::KeyboardAndMouse::{
        GetAsyncKeyState, VK_CONTROL, VK_LBUTTON, VK_LWIN, VK_MENU, VK_RWIN, VK_SHIFT,
    };
    let hook_mode = TakeoverMode::from_u8((payload & 0xFF) as u8);
    let hook_mods = ((payload >> 8) & 0xFF) as u8;
    let hook_held = ((payload >> 16) & 0xFFFF) as u16;
    let cur_mode = current_mode();
    let block_fs = BLOCK_EDGE_ON_FULLSCREEN.load(Ordering::Relaxed);
    unsafe {
        let fg = GetForegroundWindow();
        let cls = window_class_name(fg);
        let cloaked = is_window_cloaked(fg);
        let style = if fg.is_null() {
            0
        } else {
            GetWindowLongW(fg, GWL_STYLE) as u32
        };
        let mut wr: windows_sys::Win32::Foundation::RECT = std::mem::zeroed();
        if !fg.is_null() {
            let _ = GetWindowRect(fg, &mut wr);
        }
        let down = |vk: u16| (GetAsyncKeyState(vk as i32) as u16 & 0x8000) != 0;
        diag_log!(
            "DIAG",
            "ctrl+shift+esc hook_mode={:?} cur_mode={:?} block_fs={} hook_mods=0x{:02x} held=0x{:04x} async(ctrl={} alt={} shift={} win={} lbtn={}) fg_cls={} cloaked={} style=0x{:08x} wr=({},{},{},{})",
            hook_mode,
            cur_mode,
            block_fs,
            hook_mods,
            hook_held,
            down(VK_CONTROL),
            down(VK_MENU),
            down(VK_SHIFT),
            down(VK_LWIN) || down(VK_RWIN),
            down(VK_LBUTTON),
            cls,
            cloaked,
            style,
            wr.left,
            wr.top,
            wr.right,
            wr.bottom
        );
    }
}

/// On a single panel, stay on the PC when preparation fails. A second
/// visible screen lets the user retry control from the tray after HOME.
fn prepare_for_tv<T>(
    visible_pc: bool,
    prepare: impl FnOnce() -> Result<T, String>,
    switch: impl FnOnce() -> Result<(), String>,
    discard: impl FnOnce(T),
) -> Result<T, String> {
    if visible_pc {
        switch()?;
        return prepare();
    }
    let pending = prepare()?;
    if let Err(err) = switch() {
        discard(pending);
        return Err(err);
    }
    Ok(pending)
}

fn connect_and_install_client(
    dev: &Arc<DeviceController>,
    adb_path: &PathBuf,
    server_path: PathBuf,
    addr: String,
    host_hwnd: usize,
    client_slot: &Arc<Mutex<Option<Arc<ScrcpyControlClient>>>>,
    gen_ref: &AtomicU32,
    generation: u32,
) -> Result<(), String> {
    let client = open_client(dev, adb_path, server_path, addr, host_hwnd)?;
    publish_client(Some(client), client_slot, host_hwnd, true, gen_ref, generation)
}

fn open_client(
    dev: &Arc<DeviceController>,
    adb_path: &PathBuf,
    server_path: PathBuf,
    addr: String,
    host_hwnd: usize,
) -> Result<Arc<ScrcpyControlClient>, String> {
    let host_clip = host_hwnd;
    let host_exit = host_hwnd;

    ScrcpyControlClient::connect(
        dev,
        adb_path.clone(),
        server_path,
        addr,
        move |text| {
            let raw = Box::into_raw(Box::new(text));
            unsafe {
                if PostMessageW(host_clip as HWND, WM_TV_CLIPBOARD, 0, raw as LPARAM) == 0 {
                    let _ = Box::from_raw(raw);
                }
            }
        },
        move || unsafe {
            PostMessageW(host_exit as HWND, WM_CONTROL_EXITED, 0, 0);
        },
    )
}

// An EXITED message from the hooks or socket may outlive its client. Serialize
// this decision with publish_client: either a live replacement already won, or
// invalidate in-flight publications before releasing the slot for teardown.
fn claim_disconnect<T>(
    client_slot: &Mutex<Option<T>>,
    generation: &AtomicU32,
    is_alive: impl FnOnce(&T) -> bool,
) -> Option<u32> {
    let slot = client_slot.lock().ok()?;
    if slot.as_ref().is_some_and(is_alive) {
        return None;
    }
    Some(next_nonzero_gen(generation))
}

fn publish_client(
    prepared: Option<Arc<ScrcpyControlClient>>,
    client_slot: &Arc<Mutex<Option<Arc<ScrcpyControlClient>>>>,
    host_hwnd: usize,
    prefer_standby: bool,
    gen_ref: &AtomicU32,
    generation: u32,
) -> Result<(), String> {
    let installed = (|| {
        let mut slot = client_slot.lock().ok()?;
        let mut global = GLOBAL_CLIENT.lock().ok()?;
        let client = prepared.as_ref().or(slot.as_ref())?;
        if gen_ref.load(Ordering::Acquire) != generation || !client.is_alive() {
            return None;
        }
        if unsafe {
            PostMessageW(host_hwnd as HWND, WM_CONTROL_READY, prefer_standby as WPARAM, generation as LPARAM)
        } == 0 {
            return None;
        }
        *global = Some(Arc::clone(client));
        Some(prepared.as_ref().and_then(|new| slot.replace(Arc::clone(new))))
    })();
    match installed {
        Some(old) => {
            if let Some(c) = old { c.close(); }
            Ok(())
        }
        None => {
            if let Some(c) = prepared { c.close(); }
            Err("控制通道已断开或接管已取消".into())
        }
    }
}

/// Validates a `WM_DP_RETURNED` generation against the decoupled `watch_gen` (for `dp_watcher`)
/// or `recovery_gen` (for recovery-discovered external input) so failed manual re-switches never
/// silently kill an active `dp_watcher`.
fn dp_return_gen_matches(msg_gen: u32, from_recovery: bool, cur_watch_gen: u32, cur_recovery_gen: u32) -> bool {
    if from_recovery {
        msg_gen == cur_recovery_gen
    } else {
        msg_gen == cur_watch_gen
    }
}

/// Persists an Extend-mode auto-detected physical TV direction into `config.ini` whenever it
/// changes, while leaving single-screen / duplicate fallbacks untouched (0 disk writes when unchanged).
fn persist_detected_edge_side(cfg: &Arc<Mutex<AppConfig>>, topo: &DisplayTopology) -> bool {
    if !topo.edge_trigger_is_ghost {
        return false;
    }
    let Some(side) = topo.edge_side else {
        return false;
    };
    if let Ok(mut c) = cfg.lock() {
        if c.tv_edge_side != side {
            c.tv_edge_side = side;
            if let Err(e) = c.save() {
                diag_log!("CFG", "auto-save TvEdgeSide skipped/failed: {}", e);
                return false;
            }
            diag_log!("TOPO", "auto-saved TvEdgeSide={}", side.as_str());
            return true;
        }
    }
    false
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::display::MonitorDesc;
    use windows_sys::Win32::Foundation::RECT;

    #[test]
    fn cancelled_recovery_generation_cannot_clear_newer_recovery_state() {
        let gen_counter = AtomicU32::new(u32::MAX - 1);
        let gen1 = next_nonzero_gen(&gen_counter);
        let gen2 = next_nonzero_gen(&gen_counter);
        assert_eq!(gen1, u32::MAX);
        assert_eq!(gen2, 1); // skips 0 sentinel on wraparound

        set_recovering_gen(gen1);
        assert!(is_recovering());

        // Newer recovery starts while gen1 is still blocked in query_focus()
        set_recovering_gen(gen2);
        assert!(is_recovering());

        // Stale gen1 returns and tries to clear its own recovery flag -> MUST NOT clear gen2!
        assert!(!clear_recovering_if_gen(gen1));
        assert!(is_recovering());

        // Active gen2 finishes -> clears cleanly
        assert!(clear_recovering_if_gen(gen2));
        assert!(!is_recovering());
        clear_recovering_all();
    }

    #[test]
    fn delayed_exit_leaves_a_live_replacement_and_its_ready_message_intact() {
        let slot = Mutex::new(Some(true));
        let generation = AtomicU32::new(7);
        assert_eq!(claim_disconnect(&slot, &generation, |live| *live), None);
        assert_eq!(generation.load(Ordering::Acquire), 7);
    }

    #[test]
    fn disconnect_cancels_unpublished_clients_before_teardown() {
        for entry in [Some(false), None] {
            let slot = Mutex::new(entry);
            let generation = AtomicU32::new(7);
            assert_eq!(claim_disconnect(&slot, &generation, |live| *live), Some(8));
            assert_eq!(generation.load(Ordering::Acquire), 8);
        }
    }

    #[test]
    fn single_panel_never_switches_without_a_prepared_channel() {
        let result = prepare_for_tv(false, || Err::<(), _>("no server".into()), || panic!(), |_| panic!());
        assert_eq!(result.unwrap_err(), "no server");
        let discarded = std::cell::Cell::new(false);
        let result = prepare_for_tv(false, || Ok(42), || Err("HOME failed".into()), |id| {
            assert_eq!(id, 42);
            discarded.set(true);
        });
        assert!(result.is_err() && discarded.get());
    }

    #[test]
    fn second_screen_allows_home_before_control_and_manual_retry() {
        let switched = std::cell::Cell::new(false);
        let result = prepare_for_tv(true, || {
            assert!(switched.get());
            Err::<(), _>("no server".into())
        }, || { switched.set(true); Ok(()) }, |_| panic!());
        assert!(result.is_err() && switched.get());
        let failed = prepare_for_tv(true, || panic!(), || Err("HOME failed".into()), |_: ()| panic!());
        assert!(failed.is_err());
    }

    fn dummy_topo(is_ghost: bool, side: Option<EdgeSide>) -> DisplayTopology {
        let r = RECT { left: 0, top: 0, right: 1920, bottom: 1080 };
        DisplayTopology {
            visible_pc_monitors: vec![MonitorDesc {
                is_internal: true,
                rect: r,
                work_area: r,
                dpi_scale: 1.0,
            }],
            tv_ghost_monitor: None,
            edge_side: side,
            edge_trigger_rect: Some(r),
            edge_trigger_is_ghost: is_ghost,
            seam_coord: 0,
            seam_span: (0, 1080),
            return_cursor_pt: POINT { x: 100, y: 100 },
            pc_fence_rect: None,
        }
    }

    #[test]
    fn persist_detected_edge_side_saves_only_on_real_extend_change() {
        let tmp = std::env::temp_dir().join(format!(
            "mikvm_edge_side_test_{}.ini",
            std::process::id()
        ));
        let _ = std::fs::remove_file(&tmp);
        let cfg = Arc::new(Mutex::new(AppConfig::load(tmp.clone())));

        // Single-screen fallback must NOT overwrite config
        assert!(!persist_detected_edge_side(
            &cfg,
            &dummy_topo(false, Some(EdgeSide::Right))
        ));
        assert_eq!(cfg.lock().unwrap().tv_edge_side, EdgeSide::Left);

        // Extend-mode ghost seam detection updates memory AND persists to disk
        assert!(persist_detected_edge_side(
            &cfg,
            &dummy_topo(true, Some(EdgeSide::Right))
        ));
        assert_eq!(cfg.lock().unwrap().tv_edge_side, EdgeSide::Right);
        let reloaded = AppConfig::load(tmp.clone());
        assert_eq!(reloaded.tv_edge_side, EdgeSide::Right);

        // Repeating the same side is a no-op (no unnecessary disk write)
        assert!(!persist_detected_edge_side(
            &cfg,
            &dummy_topo(true, Some(EdgeSide::Right))
        ));

        let _ = std::fs::remove_file(&tmp);
    }

    #[test]
    fn dp_watcher_generation_survives_failed_manual_reswitch() {
        // Active session: watch_gen = 1, recovery_gen = 1; failed re-switch bumps recovery_gen -> 2
        assert!(dp_return_gen_matches(1, false, 1, 2));
        // Stopped watcher (watch_gen bumped to 2) rejects stale watcher event
        assert!(!dp_return_gen_matches(1, false, 2, 2));
        // Stale recovery return (gen 1 vs cur 2) is rejected; current recovery return (gen 2) matches
        assert!(!dp_return_gen_matches(1, true, 1, 2));
        assert!(dp_return_gen_matches(2, true, 1, 2));
    }

    #[derive(Clone, Copy, Debug, PartialEq, Eq)]
    enum FakeLayout {
        ExtendRight,
        InternalOnly,
    }

    struct FakeDisplayBackendState {
        layout: FakeLayout,
        switch_calls: u32,
        restore_calls: u32,
        next_token: u32,
        saved_token: Option<u32>,
        scripted_restore_results: std::collections::VecDeque<bool>,
    }

    struct FakeDisplayBackend {
        state: Mutex<FakeDisplayBackendState>,
    }

    impl FakeDisplayBackend {
        fn new(layout: FakeLayout) -> Arc<Self> {
            Arc::new(Self {
                state: Mutex::new(FakeDisplayBackendState {
                    layout,
                    switch_calls: 0,
                    restore_calls: 0,
                    next_token: 0,
                    saved_token: None,
                    scripted_restore_results: std::collections::VecDeque::new(),
                }),
            })
        }

        fn push_restore_results(&self, results: &[bool]) {
            let mut st = self.state.lock().unwrap();
            st.scripted_restore_results.extend(results.iter().copied());
        }

        fn layout(&self) -> FakeLayout {
            self.state.lock().unwrap().layout
        }

        fn counts(&self) -> (u32, u32) {
            let st = self.state.lock().unwrap();
            (st.switch_calls, st.restore_calls)
        }
    }

    impl DisplayBackend for FakeDisplayBackend {
        fn query_topology(
            &self,
            tv_hint: &str,
            lid_open: bool,
            fallback_side: EdgeSide,
        ) -> DisplayTopology {
            use crate::display::{resolve_topology_from_targets, RawTarget};

            let layout = self.state.lock().unwrap().layout;
            let mut raw = vec![RawTarget {
                source_key: (1, 0, 0),
                friendly_name: "Built-in Laptop Panel".to_string(),
                edid_mfg: 0x0610,
                is_internal: true,
                rect: RECT { left: 0, top: 0, right: 2560, bottom: 1600 },
            }];
            if layout == FakeLayout::ExtendRight {
                raw.push(RawTarget {
                    source_key: (1, 0, 1),
                    friendly_name: "Redmi G Pro 27U".to_string(),
                    edid_mfg: 0xA961,
                    is_internal: false,
                    rect: RECT { left: 2560, top: 0, right: 6400, bottom: 2160 },
                });
            }
            resolve_topology_from_targets(&raw, tv_hint, lid_open, fallback_side, |r| (r, 1.0))
        }

        fn switch_internal_only(&self) -> Option<crate::display::DisplayConfigSnapshot> {
            let mut st = self.state.lock().unwrap();
            st.switch_calls += 1;
            st.next_token += 1;
            let tok = st.next_token;
            st.saved_token = Some(tok);
            st.layout = FakeLayout::InternalOnly;
            Some(crate::display::DisplayConfigSnapshot::Fake(tok))
        }

        fn restore_config(&self, snapshot: &crate::display::DisplayConfigSnapshot) -> bool {
            let mut st = self.state.lock().unwrap();
            st.restore_calls += 1;
            let token_ok = matches!(
                snapshot,
                crate::display::DisplayConfigSnapshot::Fake(t) if st.saved_token == Some(*t)
            );
            if !token_ok {
                return false;
            }
            let ok = st.scripted_restore_results.pop_front().unwrap_or(true);
            if ok {
                st.layout = FakeLayout::ExtendRight;
                st.saved_token = None;
            }
            ok
        }
    }

    fn temp_cfg_for_display_test(name: &str, auto_internal: bool) -> (Arc<Mutex<AppConfig>>, PathBuf) {
        let nanos = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map(|d| d.as_nanos())
            .unwrap_or(0);
        let path = std::env::temp_dir().join(format!(
            "mikvm_disp_sm_{}_{}_{}.ini",
            name,
            std::process::id(),
            nanos
        ));
        let _ = std::fs::remove_file(&path);
        let mut cfg = AppConfig::load(path.clone());
        cfg.auto_internal_on_tv = auto_internal;
        cfg.tv_edge_side = EdgeSide::Left;
        (Arc::new(Mutex::new(cfg)), path)
    }

    #[test]
    fn display_lifecycle_full_chain_extend_internal_lid_close_dp_return_debounced_restore() {
        let (cfg, cfg_path) = temp_cfg_for_display_test("full_chain", true);
        let fake = FakeDisplayBackend::new(FakeLayout::ExtendRight);
        // First lid-open restore attempt simulates CCD transient failure, second retry succeeds.
        fake.push_restore_results(&[false, true]);

        // 1. Startup in Extend mode detects TV on Right and auto-persists TvEdgeSide=Right.
        let mut sm = DisplayLifecycle::new(Arc::clone(&fake) as Arc<dyn DisplayBackend>, Arc::clone(&cfg), true);
        assert_eq!(sm.topo.edge_side, Some(EdgeSide::Right));
        assert!(sm.topo.tv_ghost_monitor.is_some());
        assert_eq!(cfg.lock().unwrap().tv_edge_side, EdgeSide::Right);

        // 2. Switch to TV with AutoInternalOnTv=true -> collapses Extend -> InternalOnly while keeping PC visible.
        let (mode, timer) = sm.on_session_ready(false);
        assert_eq!(mode, TakeoverMode::TvFocused);
        assert_eq!(timer, DisplayTimerAction::Cancel);
        assert_eq!(fake.layout(), FakeLayout::InternalOnly);
        assert_eq!(fake.counts(), (1, 0));
        assert!(sm.topo.has_visible_pc());
        assert!(sm.topo.tv_ghost_monitor.is_none());
        assert_eq!(sm.topo.edge_side, Some(EdgeSide::Right)); // uses persisted Right side

        // 3. Close laptop lid while in TvFocused -> zero visible PC screens -> TvLocked.
        let (reconciled, timer) = sm.on_lid_changed(false, mode);
        assert_eq!(reconciled, Some(TakeoverMode::TvLocked));
        assert_eq!(timer, DisplayTimerAction::None);
        assert!(!sm.topo.has_visible_pc());

        // 4. Physical remote switches back to DP while lid is closed -> defers Extend restore.
        let timer = sm.on_session_stop(false);
        assert_eq!(timer, DisplayTimerAction::Cancel);
        assert!(sm.has_pending_restore());
        assert_eq!(fake.layout(), FakeLayout::InternalOnly);
        assert_eq!(fake.counts(), (1, 0));

        // 5. Open lid while Idle -> schedules initial 650ms deferred restore timer.
        let (reconciled, timer) = sm.on_lid_changed(true, TakeoverMode::Idle);
        assert_eq!(reconciled, None);
        assert_eq!(timer, DisplayTimerAction::Schedule(LID_OPEN_RESTORE_INITIAL_MS));

        // 6. Windows CCD emits WM_DISPLAYCHANGE while waking panel -> debounces to 250ms.
        let (reconciled, timer) = sm.on_display_changed(TakeoverMode::Idle);
        assert_eq!(reconciled, None);
        assert_eq!(timer, DisplayTimerAction::Schedule(LID_OPEN_RESTORE_DEBOUNCE_MS));

        // 7. First timer fires: scripted transient failure -> schedules 1000ms retry, keeps snapshot.
        let timer = sm.on_deferred_restore_timer(TakeoverMode::Idle);
        assert_eq!(timer, DisplayTimerAction::Schedule(LID_OPEN_RESTORE_RETRY_MS));
        assert!(sm.has_pending_restore());
        assert_eq!(fake.layout(), FakeLayout::InternalOnly);
        assert_eq!(fake.counts(), (1, 1));
        // Another WM_DISPLAYCHANGE during attempt 1 must NOT reset debounce back to 250ms.
        assert_eq!(sm.on_display_changed(TakeoverMode::Idle), (None, DisplayTimerAction::None));

        // 8. Retry timer fires: restores Extend cleanly and refreshes topology.
        let timer = sm.on_deferred_restore_timer(TakeoverMode::Idle);
        assert_eq!(timer, DisplayTimerAction::None);
        assert!(!sm.has_pending_restore());
        assert_eq!(fake.layout(), FakeLayout::ExtendRight);
        assert_eq!(fake.counts(), (1, 2));
        assert!(sm.topo.tv_ghost_monitor.is_some());

        let _ = std::fs::remove_file(&cfg_path);
    }

    #[test]
    fn display_lifecycle_reentry_and_reclose_cancel_deferred_restore_without_losing_snapshot() {
        let (cfg, cfg_path) = temp_cfg_for_display_test("reentry", true);
        let fake = FakeDisplayBackend::new(FakeLayout::ExtendRight);
        let mut sm = DisplayLifecycle::new(Arc::clone(&fake) as Arc<dyn DisplayBackend>, Arc::clone(&cfg), true);

        // Extend -> TV (InternalOnly) -> Lid close (TvLocked) -> DP return (deferred restore).
        let (mode, _) = sm.on_session_ready(false);
        assert_eq!(mode, TakeoverMode::TvFocused);
        assert_eq!(sm.on_lid_changed(false, mode).0, Some(TakeoverMode::TvLocked));
        sm.on_session_stop(false);
        assert!(sm.has_pending_restore());

        // Lid opens -> arms 650ms timer -> lid closes again before timer fires -> cancels timer, keeps pending.
        assert_eq!(
            sm.on_lid_changed(true, TakeoverMode::Idle),
            (None, DisplayTimerAction::Schedule(LID_OPEN_RESTORE_INITIAL_MS))
        );
        assert_eq!(
            sm.on_lid_changed(false, TakeoverMode::Idle),
            (None, DisplayTimerAction::Cancel)
        );
        assert!(sm.has_pending_restore());
        // Stale timer callback while lid is closed must be a no-op.
        assert_eq!(sm.on_deferred_restore_timer(TakeoverMode::Idle), DisplayTimerAction::None);
        assert_eq!(fake.counts(), (1, 0));

        // Lid opens again -> arms 650ms -> WM_DISPLAYCHANGE debounces to 250ms.
        assert_eq!(
            sm.on_lid_changed(true, TakeoverMode::Idle),
            (None, DisplayTimerAction::Schedule(LID_OPEN_RESTORE_INITIAL_MS))
        );
        assert_eq!(
            sm.on_display_changed(TakeoverMode::Idle),
            (None, DisplayTimerAction::Schedule(LID_OPEN_RESTORE_DEBOUNCE_MS))
        );

        // Mid-way re-entry back to TV BEFORE debounce timer fires:
        // must cancel timer, clear pending flag, keep saved Extend snapshot, and NOT switch a 2nd time!
        let (reenter_mode, timer) = sm.on_session_ready(true);
        assert_eq!(reenter_mode, TakeoverMode::TvStandby);
        assert_eq!(timer, DisplayTimerAction::Cancel);
        assert!(!sm.has_pending_restore());
        assert_eq!(fake.counts(), (1, 0));
        assert_eq!(fake.layout(), FakeLayout::InternalOnly);

        // Stale timer tick arriving while session is active must NOT restore Extend.
        assert_eq!(sm.on_deferred_restore_timer(reenter_mode), DisplayTimerAction::None);
        assert_eq!(fake.counts(), (1, 0));

        // While recovering, restore_if_idle must stay hands-off; once Idle & lid open, restores Extend immediately!
        sm.restore_if_idle(TakeoverMode::Idle, true);
        assert_eq!(fake.counts(), (1, 0));
        sm.on_session_stop(false);
        assert_eq!(fake.layout(), FakeLayout::ExtendRight);
        assert_eq!(fake.counts(), (1, 1));
        assert!(!sm.has_pending_restore());

        let _ = std::fs::remove_file(&cfg_path);
    }
}
