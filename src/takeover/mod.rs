mod connect;
mod display_lifecycle;
mod dp_watcher;
mod edge;
mod hooks;
mod state;

// `connect` also defines `StartControlParams`, `TakeoverSession::run_start_control_blocking`,
// and disconnect-recovery workers.
pub use connect::ControlStarter;
pub(crate) use edge::EDGE_CLASS;
pub use hooks::handle_raw_input;
pub use state::{
    current_mode, is_channel_running, is_lid_open, is_recovering, set_block_edge_on_fullscreen,
    TakeoverMode, WM_CONTROL_EXITED, WM_CONTROL_READY, WM_DIAG_SNAPSHOT, WM_DP_RETURNED,
    WM_EDGE_ENTER_TV, WM_EDGE_SENSOR_EXITED, WM_IDLE_DRAIN_DONE, WM_RECOVERY_FAILED,
    WM_TRIGGER_RETURN_DP, WM_TRIGGER_TOGGLE_FOCUS, WM_TV_CLIPBOARD, WM_TV_EDGE_EXIT,
    WM_TV_IP_UPDATED,
};

use crate::adb::DeviceController;
use crate::clipboard::{
    clipboard_sequence, read_pc_clipboard_text, write_pc_clipboard_text, ClipboardSyncGuard,
};
use crate::config::AppConfig;
use crate::display::{
    is_valid_focusable_pc_window, is_window_cloaked, pick_visible_pc_window, rect_contains,
    window_class_name, Win32DisplayBackend,
};
use crate::keymap::KeyMap;
use crate::scrcpy_proto::ScrcpyControlClient;
use connect::{claim_disconnect, dp_return_gen_matches};
use display_lifecycle::{DisplayLifecycle, DisplayTimerAction};
use dp_watcher::{spawn_dp_return_watcher, DpWatchHandle};
use edge::{
    create_edge_trigger_window, hide_edge_trigger_window, show_edge_trigger_window,
    spawn_tv_cursor_edge_align, TvEdgeSensor,
};
use hooks::{
    install_keyboard_hook, install_mouse_hook, is_keyboard_hook_installed,
    release_pc_modifiers_and_swallow, reset_dead_client_guard, set_raw_input_device,
    swallow_currently_held_modifiers, swallow_if_physically_down, uninstall_keyboard_hook,
    uninstall_mouse_hook, StickyKeysGuard,
};
use state::*;
use std::path::PathBuf;
use std::ptr;
use std::sync::atomic::{AtomicU32, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;
use windows_sys::Win32::Foundation::{HWND, POINT, WPARAM};
use windows_sys::Win32::UI::WindowsAndMessaging::*;

pub const TIMER_DEFERRED_DISPLAY_RESTORE: usize = 1;
pub const TIMER_IDLE_DRAIN_CLEANUP: usize = 4;
const IDLE_DRAIN_POLL_MS: u32 = 600;
const IDLE_DRAIN_QUIET_MS: u32 = 1200;
const IDLE_DRAIN_MAX_MS: u32 = 15_000;
const MAX_EDGE_SENSOR_RESTARTS: u8 = 3;

pub struct TakeoverSession {
    scrcpy_dir: PathBuf,
    cfg: Arc<Mutex<AppConfig>>,
    dev: Arc<DeviceController>,
    host_hwnd: usize,
    edge_hwnd: usize,
    client: Arc<Mutex<Option<Arc<ScrcpyControlClient>>>>,
    active_tv_addr: Option<String>,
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

impl TakeoverSession {
    pub fn new(
        scrcpy_dir: PathBuf,
        cfg: Arc<Mutex<AppConfig>>,
        dev: Arc<DeviceController>,
        host_hwnd: HWND,
    ) -> Self {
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
            cfg,
            dev,
            host_hwnd: host_hwnd as usize,
            edge_hwnd: edge_hwnd as usize,
            client: Arc::new(Mutex::new(None)),
            active_tv_addr: None,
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
        ControlStarter::new(
            self.scrcpy_dir.clone(),
            Arc::clone(&self.cfg),
            Arc::clone(&self.dev),
            self.host_hwnd,
            Arc::clone(&self.client),
            Arc::clone(&self.recovery_gen),
        )
    }

    pub fn is_running(&self) -> bool {
        if let Ok(g) = self.client.lock() {
            if let Some(ref c) = *g {
                return c.is_alive();
            }
        }
        false
    }

    /// Syncs runtime config into hooks/topology. Returns `true` if the active/recovering
    /// session was stopped because `TvAddress` changed to a different TV.
    pub fn sync_config(&mut self) -> bool {
        let (live_addr, edge_on, block_fs, res_pc, res_tv, keymap) = self
            .cfg
            .lock()
            .map(|c| {
                (
                    c.tv_address.clone(),
                    c.edge_switch,
                    c.block_edge_on_fullscreen,
                    c.edge_resistance_pc,
                    c.edge_resistance_tv,
                    c.keymap.clone(),
                )
            })
            .unwrap_or_else(|_| (String::new(), true, false, 120, 180, KeyMap::default()));
        if let Ok(mut km) = ACTIVE_KEYMAP.lock() {
            *km = Some(keymap);
        }
        EDGE_SWITCH_ATOMIC.store(edge_on, Ordering::Relaxed);
        BLOCK_EDGE_ON_FULLSCREEN.store(block_fs, Ordering::Relaxed);
        EDGE_RES_PC.store(res_pc.clamp(0, 300), Ordering::Relaxed);
        EDGE_RES_TV.store(res_tv.clamp(0, 300), Ordering::Relaxed);

        let client_addr = self
            .client
            .lock()
            .ok()
            .and_then(|g| g.as_ref().map(|c| c.tv_address().to_string()));
        if should_stop_session_for_address_change(
            current_mode().is_session_active() || self.suspended_was_active,
            is_recovering(),
            client_addr.as_deref(),
            self.active_tv_addr.as_deref(),
            &live_addr,
        ) {
            diag_log!(
                "TAKEOVER",
                "TvAddress changed (session={:?} client={:?} -> {}); stopping previous session",
                self.active_tv_addr,
                client_addr,
                live_addr
            );
            self.stop();
            return true;
        }
        if current_mode().is_session_active() {
            self.refresh_topology_and_reconcile();
        }
        false
    }

    fn handle_channel_dropped_before_ready(&mut self, was_recovering: bool) {
        if was_recovering {
            let next_gen = crate::next_nonzero_u32(&self.recovery_gen);
            diag_log!("RESIL", "recovered channel dropped before ready; restarting recovery");
            self.teardown_transport_keep_display(false);
            self.starter()
                .spawn_recovery_worker(next_gen, &[1000, 2000, 4000], true);
        } else {
            self.stop();
        }
    }

    pub fn on_control_ready_ui(&mut self, prefer_standby: bool, generation: u32) {
        if self.recovery_gen.load(Ordering::Acquire) != generation {
            return;
        }
        let was_recovering = is_recovering();
        if !self.is_running() {
            self.handle_channel_dropped_before_ready(was_recovering);
            return;
        }
        self.active_tv_addr = self
            .client
            .lock()
            .ok()
            .and_then(|g| g.as_ref().map(|c| c.tv_address().to_string()))
            .or_else(|| self.cfg.lock().ok().map(|c| c.tv_address.clone()));
        clear_recovering_all();
        self.suspended_was_active = false;
        reset_dead_client_guard();
        let stopped_for_addr = self.sync_config();
        match decide_after_ready_sync(stopped_for_addr, self.is_running(), was_recovering) {
            ReadySyncAction::Continue => {}
            ReadySyncAction::CancelledForAddressChange => return,
            ReadySyncAction::RestartRecovery => {
                self.handle_channel_dropped_before_ready(true);
                return;
            }
            ReadySyncAction::StopSession => {
                self.handle_channel_dropped_before_ready(false);
                return;
            }
        }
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
            || !current_mode().is_session_active()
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
        if !current_mode().is_session_active() || is_recovering() {
            return;
        }
        let Some(gen) = claim_disconnect(&self.client, &self.recovery_gen, |c| c.is_alive()) else {
            return;
        };
        diag_log!("RESIL", "control channel exited unexpectedly; starting backoff recovery");
        self.teardown_transport_keep_display(false);
        self.starter()
            .spawn_recovery_worker(gen, &[1000, 2000, 4000], true);
    }

    /// PC entering sleep/hibernation: cleanly release hooks and close live sockets so wake never hangs.
    pub fn on_power_suspend_ui(&mut self) {
        let was_active = current_mode().is_session_active() || is_recovering();
        diag_log!("POWER", "suspend was_active={}", was_active);
        self.suspended_was_active |= was_active;
        self.last_resume_tick = 0;
        let _ = crate::next_nonzero_u32(&self.recovery_gen);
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
        self.display.restore_if_idle(current_mode(), is_recovering());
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
        self.display.refresh_topology();
        diag_log!("POWER", "resume suspended_was_active={}", self.suspended_was_active);

        if self.suspended_was_active {
            self.suspended_was_active = false;
            let gen = crate::next_nonzero_u32(&self.recovery_gen);
            self.starter()
                .spawn_recovery_worker(gen, &[2000, 3000, 4000], false);
            return false;
        }
        let dev = Arc::clone(&self.dev);
        std::thread::spawn(move || dev.reset_stale_connections());
        true
    }

    fn teardown_transport_keep_display(&mut self, sync_for_exit: bool) {
        self.enter_mode(TakeoverMode::Idle);
        if sync_for_exit {
            self.finish_idle_key_drain();
        }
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

    fn capture_pc_cursor_if_visible(&mut self) {
        unsafe {
            let mut pt: POINT = std::mem::zeroed();
            if GetCursorPos(&mut pt) != 0 {
                if self
                    .display
                    .topo()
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
            if let Some(ref ghost) = self.display.topo().tv_ghost_monitor {
                let gx = ghost.rect.left + ((ghost.rect.right - ghost.rect.left) / 4).min(160);
                let gy = ghost.rect.top + ((ghost.rect.bottom - ghost.rect.top) / 4).min(160);
                SetCursorPos(gx, gy);
            } else if let Some(pc) = self.display.topo().visible_pc_monitors.first() {
                SetCursorPos(pc.rect.right - 1, pc.rect.bottom - 1);
            }
        }
    }

    fn desired_tv_edge_side(&self) -> TvStripSide {
        let edge_on = EDGE_SWITCH_ATOMIC.load(Ordering::Relaxed);
        // Keep the 3px transparent TV strip warm/VISIBLE during both TvFocused AND TvStandby
        // (zero interference while user is on PC, and 0ms WindowManager redraw latency on re-entry!).
        // Only hide it in TvLocked (single-screen) or Idle or when edge_switch is disabled.
        let mode = current_mode();
        if (mode == TakeoverMode::TvFocused || mode == TakeoverMode::TvStandby) && edge_on {
            if let Some(pc_side) = self.display.topo().edge_side {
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
        let gen = crate::next_nonzero_u32(&self.edge_sensor_gen);
        let gen_ref = Arc::clone(&self.edge_sensor_gen);
        let slot = Arc::clone(&self.edge_sensor);
        let dev = Arc::clone(&self.dev);
        let host = self.host_hwnd;
        let addr = self
            .cfg
            .lock()
            .map(|c| c.tv_address.clone())
            .unwrap_or_default();
        let init_side = self.desired_tv_edge_side().as_cmd();

        std::thread::spawn(move || {
            // Validate generation INSIDE `slot.lock()` before taking so a stale startup thread
            // can never steal and shut down a newer generation's already-published sensor.
            let prev = take_sensor_if_current(&slot, &gen_ref, gen);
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
            if let Some(sensor) = TvEdgeSensor::start(&dev, &addr, init_side, move || {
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
        let gen = crate::next_nonzero_u32(&self.edge_sensor_gen);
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
            if let Some(sensor) = take_sensor_if_current(&slot, &gen_ref, gen) {
                sensor.shutdown();
            }
        });
    }

    pub fn toggle_focus_ui(&mut self) -> TakeoverMode {
        match current_mode() {
            TakeoverMode::TvFocused => {
                self.display.refresh_topology();
                if self.display.topo().has_visible_pc() {
                    TV_LAST_EXITED_BY_EDGE.store(false, Ordering::Release);
                    self.enter_mode(TakeoverMode::TvStandby);
                } else {
                    self.enter_mode(TakeoverMode::TvLocked);
                }
            }
            TakeoverMode::TvStandby => {
                TV_LAST_EXITED_BY_EDGE.store(false, Ordering::Release);
                self.display.refresh_topology();
                self.capture_last_pc_window();
                self.capture_pc_cursor_if_visible();
                if self.display.topo().has_visible_pc() {
                    self.enter_mode(TakeoverMode::TvFocused);
                } else {
                    self.enter_mode(TakeoverMode::TvLocked);
                }
            }
            TakeoverMode::TvLocked => {
                TV_LAST_EXITED_BY_EDGE.store(false, Ordering::Release);
                // Re-check if user opened lid or plugged a screen
                self.display.refresh_topology();
                if self.display.topo().has_visible_pc() {
                    self.enter_mode(TakeoverMode::TvStandby);
                }
            }
            TakeoverMode::Idle => {}
        }
        current_mode()
    }

    pub fn on_edge_enter_tv_ui(&mut self, entry_ratio_10k: usize) {
        if current_mode() != TakeoverMode::TvStandby {
            return;
        }
        diag_log!("EDGE", "PC -> TV ratio_10k={}", entry_ratio_10k);
        self.display.refresh_topology();
        self.capture_last_pc_window();
        // Save matching PC edge point in case the user later returns via hotkey
        self.saved_pc_cursor = Some(self.display.topo().point_on_pc_edge(entry_ratio_10k));
        if self.display.topo().has_visible_pc() {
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
        if current_mode() != TakeoverMode::TvFocused {
            return;
        }
        diag_log!("EDGE", "TV -> PC ratio_10k={}", y_ratio_10k);
        self.display.refresh_topology();
        if !self.display.topo().has_visible_pc() {
            return;
        }
        TV_LAST_EXITED_BY_EDGE.store(true, Ordering::Release);
        let pt = self.display.topo().point_on_pc_edge(y_ratio_10k);
        self.saved_pc_cursor = Some(pt);
        self.enter_mode(TakeoverMode::TvStandby);
    }

    pub fn on_lid_state_changed(&mut self, is_open: bool) {
        let prev = LID_OPEN_ATOMIC.swap(is_open, Ordering::AcqRel);
        if prev != is_open {
            let cur_mode = current_mode();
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
        let cur_mode = current_mode();
        let (reconciled, timer_act) = self.display.on_display_changed(cur_mode);
        self.apply_display_timer(timer_act);
        if let Some(next_mode) = reconciled {
            self.apply_reconciled_mode(cur_mode, next_mode);
        }
    }

    pub fn on_deferred_display_restore_ui(&mut self) {
        self.kill_deferred_display_restore_timer();
        let timer_act = self.display.on_deferred_restore_timer(current_mode());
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
        let cur = current_mode();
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

    fn begin_idle_key_drain(&self) {
        let now = get_tick_count();
        IDLE_DRAIN_STARTED_MS.store(now, Ordering::Release);
        IDLE_DRAIN_LAST_MS.store(now, Ordering::Release);
        if self.host_hwnd != 0 {
            unsafe {
                SetTimer(
                    self.host_hwnd as HWND,
                    TIMER_IDLE_DRAIN_CLEANUP,
                    IDLE_DRAIN_POLL_MS,
                    None,
                );
            }
        }
    }

    fn cancel_idle_drain_timer(&self) {
        if self.host_hwnd != 0 {
            unsafe {
                KillTimer(self.host_hwnd as HWND, TIMER_IDLE_DRAIN_CLEANUP);
            }
        }
    }

    fn finish_idle_key_drain(&self) {
        self.cancel_idle_drain_timer();
        uninstall_keyboard_hook();
    }

    pub fn on_idle_drain_done_ui(&mut self) {
        if current_mode() != TakeoverMode::Idle {
            self.cancel_idle_drain_timer();
            return;
        }
        self.finish_idle_key_drain();
    }

    pub fn on_idle_drain_timer_ui(&mut self) {
        if current_mode() != TakeoverMode::Idle {
            self.cancel_idle_drain_timer();
            return;
        }
        let now = get_tick_count();
        let started = IDLE_DRAIN_STARTED_MS.load(Ordering::Acquire);
        let last = IDLE_DRAIN_LAST_MS.load(Ordering::Acquire);
        if should_expire_idle_drain(!swallowed_any_set(), started, last, now) {
            self.finish_idle_key_drain();
        }
    }

    fn enter_mode(&mut self, next: TakeoverMode) {
        let prev = current_mode();
        if prev != next {
            diag_log!(
                "MODE",
                "{:?} -> {:?} visible_pc={}",
                prev,
                next,
                self.display.topo().visible_pc_monitors.len()
            );
        }

        // When entering TV capture from PC (Idle/TvStandby), flush any held Windows modifiers
        // BEFORE switching MODE_ATOMIC so Windows never gets stuck with Ctrl/Shift/Alt held!
        if next.is_tv_capturing() && !prev.is_tv_capturing() {
            release_pc_modifiers_and_swallow();
            if prev == TakeoverMode::Idle {
                if let Some(vk) = self
                    .cfg
                    .lock()
                    .ok()
                    .and_then(|c| c.keymap.get(crate::keymap::KeyAction::ReturnDp))
                    .map(|ch| ch.vk)
                {
                    swallow_if_physically_down(vk);
                }
            }
        }

        MODE_ATOMIC.store(next as u8, Ordering::Release);

        match next {
            TakeoverMode::Idle => {
                TV_ALIGN_GEN.fetch_add(1, Ordering::AcqRel);
                TV_ALIGNING.store(false, Ordering::Release);
                TV_LAST_EXITED_BY_EDGE.store(false, Ordering::Release);
                if prev.is_tv_capturing() {
                    swallow_currently_held_modifiers();
                } else {
                    HELD_MODS.store(0, Ordering::Release);
                }
                TV_LBUTTON_DOWN.store(false, Ordering::Release);
                TV_STRIP_SIDE.store(TvStripSide::None as u8, Ordering::Release);
                TV_EDGE_ACTIVE.store(false, Ordering::Release);
                TV_EDGE_PUSH_ACCUM.store(0, Ordering::Relaxed);
                self.sticky_keys.restore();
                self.release_fence();
                hide_edge_trigger_window(self.edge_hwnd as HWND);
                self.set_raw_input(false);
                uninstall_mouse_hook();
                if prev.is_session_active() && is_keyboard_hook_installed() && swallowed_any_set() {
                    self.begin_idle_key_drain();
                } else {
                    self.finish_idle_key_drain();
                }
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
                self.cancel_idle_drain_timer();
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
                hide_edge_trigger_window(self.edge_hwnd as HWND);
                // Hide Windows cursor off the visible laptop screen while controlling TV
                self.park_pc_cursor_hidden();
                install_keyboard_hook();
                install_mouse_hook();
                self.set_raw_input(true);
                self.sync_tv_edge_sensor_side();
                self.sync_pc_clipboard_to_tv_if_changed();
            }
            TakeoverMode::TvStandby => {
                self.cancel_idle_drain_timer();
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
                            .topo()
                            .visible_pc_monitors
                            .iter()
                            .any(|m| rect_contains(&m.rect, p.x, p.y))
                    })
                    .unwrap_or(self.display.topo().return_cursor_pt);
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
            show_edge_trigger_window(self.edge_hwnd as HWND, self.display.topo());
        } else {
            hide_edge_trigger_window(self.edge_hwnd as HWND);
            if let Some(r) = self.display.topo().pc_fence_rect {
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

    fn capture_last_pc_window(&mut self) {
        let ghost = self.display.topo().tv_ghost_monitor.as_ref().map(|m| m.rect);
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
        let ghost = self.display.topo().tv_ghost_monitor.as_ref().map(|m| m.rect);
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
        let watch_gen = crate::next_nonzero_u32(&self.watch_gen);
        let dev = Arc::clone(&self.dev);
        let addr = self
            .cfg
            .lock()
            .map(|c| c.tv_address.clone())
            .unwrap_or_default();
        let handle = spawn_dp_return_watcher(dev, addr, self.host_hwnd, watch_gen);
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
        let _ = crate::next_nonzero_u32(&self.recovery_gen);
        clear_recovering_all();
        self.suspended_was_active = false;
        self.active_tv_addr = None;
        self.teardown_transport_keep_display(false);
        let timer_act = self.display.on_session_stop(false);
        self.apply_display_timer(timer_act);
    }

    pub fn stop_for_exit(&mut self) {
        let _ = crate::next_nonzero_u32(&self.recovery_gen);
        clear_recovering_all();
        self.suspended_was_active = false;
        self.active_tv_addr = None;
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

fn should_expire_idle_drain(
    all_released: bool,
    started_ms: u32,
    last_activity_ms: u32,
    now_ms: u32,
) -> bool {
    all_released
        || now_ms.wrapping_sub(last_activity_ms) >= IDLE_DRAIN_QUIET_MS
        || now_ms.wrapping_sub(started_ms) >= IDLE_DRAIN_MAX_MS
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum ReadySyncAction {
    Continue,
    CancelledForAddressChange,
    RestartRecovery,
    StopSession,
}

fn decide_after_ready_sync(
    stopped_for_addr: bool,
    is_running: bool,
    was_recovering: bool,
) -> ReadySyncAction {
    if stopped_for_addr {
        ReadySyncAction::CancelledForAddressChange
    } else if is_running {
        ReadySyncAction::Continue
    } else if was_recovering {
        ReadySyncAction::RestartRecovery
    } else {
        ReadySyncAction::StopSession
    }
}

fn should_stop_session_for_address_change(
    session_active: bool,
    recovering: bool,
    client_addr: Option<&str>,
    active_addr: Option<&str>,
    live_addr: &str,
) -> bool {
    let live = live_addr.trim();
    if let Some(c_addr) = client_addr {
        if !c_addr.trim().eq_ignore_ascii_case(live) {
            return true;
        }
    }
    if (session_active || recovering)
        && active_addr.is_some_and(|a| !a.trim().eq_ignore_ascii_case(live))
    {
        return true;
    }
    false
}

fn take_sensor_if_current<T>(
    slot: &Mutex<Option<T>>,
    gen_ref: &AtomicU32,
    gen: u32,
) -> Option<T> {
    slot.lock().ok().and_then(|mut g| {
        if gen_ref.load(Ordering::Acquire) == gen {
            g.take()
        } else {
            None
        }
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn address_change_stops_stale_session_or_recovery_but_keeps_matching_client() {
        // Active client pointing to old TV A must stop when TvAddress changes to TV B
        assert!(should_stop_session_for_address_change(
            true,
            false,
            Some("192.168.1.100:5555"),
            Some("192.168.1.100:5555"),
            "192.168.1.200:5555",
        ));
        // Recovering session without a client yet must also stop when TvAddress changes
        assert!(should_stop_session_for_address_change(
            false,
            true,
            None,
            Some("192.168.1.100:5555"),
            "192.168.1.200:5555",
        ));
        // Matching active client (e.g. post-rediscovery reconnect) stays intact
        assert!(!should_stop_session_for_address_change(
            true,
            false,
            Some("192.168.1.200:5555"),
            Some("192.168.1.200:5555"),
            "192.168.1.200:5555",
        ));
        // Idle session with no client is untouched
        assert!(!should_stop_session_for_address_change(
            false,
            false,
            None,
            None,
            "192.168.1.200:5555",
        ));
    }

    #[test]
    fn stale_edge_sensor_starter_cannot_take_newer_generation_sensor() {
        let slot: Mutex<Option<&'static str>> = Mutex::new(None);
        let gen_ref = AtomicU32::new(0);

        let gen1 = crate::next_nonzero_u32(&gen_ref);
        let gen2 = crate::next_nonzero_u32(&gen_ref);

        // Generation 2 publishes its sensor first
        assert_eq!(take_sensor_if_current(&slot, &gen_ref, gen2), None);
        *slot.lock().unwrap() = Some("sensor-gen2");

        // Delayed generation 1 thread finally runs its initial take: must NOT steal gen 2's sensor
        assert_eq!(take_sensor_if_current(&slot, &gen_ref, gen1), None);
        assert_eq!(*slot.lock().unwrap(), Some("sensor-gen2"));

        // Matching generation 2 (or a newer stop generation) can still take it cleanly
        assert_eq!(
            take_sensor_if_current(&slot, &gen_ref, gen2),
            Some("sensor-gen2")
        );
        assert_eq!(*slot.lock().unwrap(), None);
    }

    #[test]
    fn ready_sync_distinguishes_address_cancel_from_unexpected_channel_drop() {
        assert_eq!(
            decide_after_ready_sync(true, false, true),
            ReadySyncAction::CancelledForAddressChange
        );
        assert_eq!(
            decide_after_ready_sync(false, true, true),
            ReadySyncAction::Continue
        );
        // Channel dropped right after `clear_recovering_all()` during recovery: must restart recovery!
        assert_eq!(
            decide_after_ready_sync(false, false, true),
            ReadySyncAction::RestartRecovery
        );
        // Channel dropped on non-recovery initial start: must call stop() to restore display layout!
        assert_eq!(
            decide_after_ready_sync(false, false, false),
            ReadySyncAction::StopSession
        );
    }

    #[test]
    fn idle_drain_expiry_extends_during_active_hold_and_stops_when_quiet_or_capped() {
        assert!(should_expire_idle_drain(true, 1000, 1000, 1010));
        // Active auto-repeats keep last_activity_ms fresh -> keep draining
        assert!(!should_expire_idle_drain(false, 1000, 2900, 3500));
        // Quiet for >= 1200ms (e.g. lost keyup) -> expire cleanly
        assert!(should_expire_idle_drain(false, 1000, 2000, 3200));
        // Hard 15s cap expires even if activity never stops
        assert!(should_expire_idle_drain(false, 1000, 15_950, 16_000));
    }
}
