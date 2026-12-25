//! Background control-channel setup and disconnect-recovery workers for `TakeoverSession`.
//! Keeps all blocking ADB/TCP/LAN-rediscovery work off the UI thread while preserving:
//! - lock order `client_slot -> GLOBAL_CLIENT` in `publish_client` (never inverted against teardown)
//! - `WM_CONTROL_READY` posted before `run_start_control_blocking` returns (preceding `WM_SOURCE_CONFIRMED`)
//! - `recovery_gen` completely decoupled from `dp_watcher`'s `watch_gen`.

use super::state::{
    clear_recovering_all, clear_recovering_if_gen, is_lid_open, set_recovering_gen, GLOBAL_CLIENT,
    WM_CONTROL_EXITED, WM_CONTROL_READY, WM_DP_RETURNED, WM_RECOVERY_FAILED, WM_TV_CLIPBOARD,
    WM_TV_IP_UPDATED,
};
use super::TakeoverSession;
use crate::adb::{DeviceController, Focus};
use crate::config::AppConfig;
use crate::display::query_display_topology;
use crate::scrcpy_proto::ScrcpyControlClient;
use std::path::PathBuf;
use std::sync::atomic::{AtomicU32, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;
use windows_sys::Win32::Foundation::{HWND, LPARAM, WPARAM};
use windows_sys::Win32::UI::WindowsAndMessaging::PostMessageW;

/// Lock-free cloneable handle allowing background workers to prepare a control connection
/// without ever locking the UI-thread-owned `TakeoverSession`.
#[derive(Clone)]
pub struct ControlStarter {
    scrcpy_dir: PathBuf,
    cfg: Arc<Mutex<AppConfig>>,
    dev: Arc<DeviceController>,
    host_hwnd: usize,
    client: Arc<Mutex<Option<Arc<ScrcpyControlClient>>>>,
    recovery_gen: Arc<AtomicU32>,
}

impl ControlStarter {
    pub(super) fn new(
        scrcpy_dir: PathBuf,
        cfg: Arc<Mutex<AppConfig>>,
        dev: Arc<DeviceController>,
        host_hwnd: usize,
        client: Arc<Mutex<Option<Arc<ScrcpyControlClient>>>>,
        recovery_gen: Arc<AtomicU32>,
    ) -> Self {
        Self {
            scrcpy_dir,
            cfg,
            dev,
            host_hwnd,
            client,
            recovery_gen,
        }
    }

    pub fn start_control_params(&self) -> StartControlParams {
        let generation = crate::next_nonzero_u32(&self.recovery_gen);
        clear_recovering_all();
        StartControlParams {
            scrcpy_dir: self.scrcpy_dir.clone(),
            cfg: Arc::clone(&self.cfg),
            dev: Arc::clone(&self.dev),
            host_hwnd: self.host_hwnd,
            client: Arc::clone(&self.client),
            recovery_gen: Arc::clone(&self.recovery_gen),
            generation,
            lid_open: is_lid_open(),
        }
    }

    pub(super) fn spawn_recovery_worker(self, gen: u32, backoffs_ms: &[u64], notify_on_fail: bool) {
        set_recovering_gen(gen);

        let gen_ref = self.recovery_gen;
        let cfg_ref = self.cfg;
        let dev = self.dev;
        let server_path = self.scrcpy_dir.join("scrcpy-server");
        let host = self.host_hwnd;
        let client_slot = self.client;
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
                        if open_client(&dev, server_path.clone(), cur_addr, host)
                            .and_then(|c| {
                                publish_client(Some(c), &client_slot, host, true, &gen_ref, gen)
                            })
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
                            crate::post_boxed_msg(
                                host as HWND,
                                WM_TV_IP_UPDATED,
                                0,
                                format!(
                                    "检测到电视 IP 变更为 {}（{}），{}",
                                    found.addr, found.label, verb
                                ),
                            );
                        };
                        match dev.query_focus() {
                            Some(Focus::External) => {
                                if !cancelled() && clear_recovering_if_gen(gen) {
                                    notify_ip_updated("已自动更新地址");
                                    unsafe {
                                        PostMessageW(
                                            host as HWND,
                                            WM_DP_RETURNED,
                                            gen as WPARAM,
                                            1,
                                        );
                                    }
                                }
                                return;
                            }
                            Some(Focus::TV) => {
                                if open_client(&dev, server_path.clone(), found.addr.clone(), host)
                                    .and_then(|c| {
                                        publish_client(
                                            Some(c),
                                            &client_slot,
                                            host,
                                            true,
                                            &gen_ref,
                                            gen,
                                        )
                                    })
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
}

/// Lightweight cloneable snapshot used to establish the control channel on a background thread
/// WITHOUT holding any UI-thread session lock across network/ADB I/O.
pub struct StartControlParams {
    scrcpy_dir: PathBuf,
    cfg: Arc<Mutex<AppConfig>>,
    dev: Arc<DeviceController>,
    host_hwnd: usize,
    client: Arc<Mutex<Option<Arc<ScrcpyControlClient>>>>,
    recovery_gen: Arc<AtomicU32>,
    generation: u32,
    lid_open: bool,
}

impl TakeoverSession {
    /// Worker only. A prepared socket cannot capture input or change the PC
    /// display layout until the TV actually reports the requested source.
    pub fn run_start_control_blocking(
        params: StartControlParams,
        switch: Option<&mut dyn FnMut(&str) -> Result<(), String>>,
    ) -> Result<(), String> {
        let (addr, hint, side) = params
            .cfg
            .lock()
            .map(|c| (c.tv_address.clone(), c.tv_monitor_hint.clone(), c.tv_edge_side))
            .map_err(|_| "无法读取电视配置")?;
        let current = || {
            params.recovery_gen.load(Ordering::Acquire) == params.generation
                && params.cfg.lock().is_ok_and(|c| c.tv_address == addr)
        };
        let prepare = || {
            if !current() {
                return Err("接管已取消".into());
            }
            // On a second screen HOME and its read-back can take several seconds.
            // Only decide whether to reuse the socket when preparation actually runs.
            if params
                .client
                .lock()
                .is_ok_and(|g| g.as_ref().is_some_and(|c| c.is_alive() && c.controls(&addr)))
            {
                return Ok(None);
            }
            open_client(
                &params.dev,
                params.scrcpy_dir.join("scrcpy-server"),
                addr.clone(),
                params.host_hwnd,
            )
            .map(Some)
        };
        let prepared = if let Some(switch) = switch {
            let visible = query_display_topology(&hint, params.lid_open, side).has_visible_pc();
            prepare_for_tv(
                visible,
                prepare,
                || {
                    if !current() {
                        return Err("接管已取消".into());
                    }
                    switch(&addr)
                },
                |client| {
                    if let Some(c) = client {
                        c.close();
                    }
                },
            )?
        } else {
            prepare()?
        };
        if !current() {
            if let Some(c) = prepared {
                c.close();
            }
            return Err("接管已取消".into());
        }
        publish_client(
            prepared,
            &params.client,
            params.host_hwnd,
            false,
            &params.recovery_gen,
            params.generation,
        )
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

fn open_client(
    dev: &Arc<DeviceController>,
    server_path: PathBuf,
    addr: String,
    host_hwnd: usize,
) -> Result<Arc<ScrcpyControlClient>, String> {
    let host_clip = host_hwnd;
    let host_exit = host_hwnd;

    ScrcpyControlClient::connect(
        dev,
        server_path,
        addr,
        move |text| {
            crate::post_boxed_msg(host_clip as HWND, WM_TV_CLIPBOARD, 0, text);
        },
        move || unsafe {
            PostMessageW(host_exit as HWND, WM_CONTROL_EXITED, 0, 0);
        },
    )
}

// An EXITED message from the hooks or socket may outlive its client. Serialize
// this decision with publish_client: either a live replacement already won, or
// invalidate in-flight publications before releasing the slot for teardown.
pub(super) fn claim_disconnect<T>(
    client_slot: &Mutex<Option<T>>,
    generation: &AtomicU32,
    is_alive: impl FnOnce(&T) -> bool,
) -> Option<u32> {
    let slot = client_slot.lock().ok()?;
    if slot.as_ref().is_some_and(is_alive) {
        return None;
    }
    Some(crate::next_nonzero_u32(generation))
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
        // Lock order is fixed as `client_slot -> GLOBAL_CLIENT` (teardown releases `GLOBAL_CLIENT`
        // before locking `self.client` to prevent ABBA deadlocks).
        let mut slot = client_slot.lock().ok()?;
        let mut global = GLOBAL_CLIENT.lock().ok()?;
        let client = prepared.as_ref().or(slot.as_ref())?;
        if gen_ref.load(Ordering::Acquire) != generation || !client.is_alive() {
            return None;
        }
        if unsafe {
            PostMessageW(
                host_hwnd as HWND,
                WM_CONTROL_READY,
                prefer_standby as WPARAM,
                generation as LPARAM,
            )
        } == 0
        {
            return None;
        }
        *global = Some(Arc::clone(client));
        Some(prepared.as_ref().and_then(|new| slot.replace(Arc::clone(new))))
    })();
    match installed {
        Some(old) => {
            if let Some(c) = old {
                c.close();
            }
            Ok(())
        }
        None => {
            if let Some(c) = prepared {
                c.close();
            }
            Err("控制通道已断开或接管已取消".into())
        }
    }
}

/// Validates a `WM_DP_RETURNED` generation against the decoupled `watch_gen` (for `dp_watcher`)
/// or `recovery_gen` (for recovery-discovered external input) so failed manual re-switches never
/// silently kill an active `dp_watcher`.
pub(super) fn dp_return_gen_matches(
    msg_gen: u32,
    from_recovery: bool,
    cur_watch_gen: u32,
    cur_recovery_gen: u32,
) -> bool {
    if from_recovery {
        msg_gen == cur_recovery_gen
    } else {
        msg_gen == cur_watch_gen
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::takeover::state::is_recovering;

    static RECOVERING_TEST_LOCK: Mutex<()> = Mutex::new(());

    #[test]
    fn cancelled_recovery_generation_cannot_clear_newer_recovery_state() {
        let _guard = RECOVERING_TEST_LOCK.lock().unwrap();
        let gen_counter = AtomicU32::new(u32::MAX - 1);
        let gen1 = crate::next_nonzero_u32(&gen_counter);
        let gen2 = crate::next_nonzero_u32(&gen_counter);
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
        let result = prepare_for_tv(
            false,
            || Err::<(), _>("no server".into()),
            || panic!(),
            |_| panic!(),
        );
        assert_eq!(result.unwrap_err(), "no server");
        let discarded = std::cell::Cell::new(false);
        let result = prepare_for_tv(
            false,
            || Ok(42),
            || Err("HOME failed".into()),
            |id| {
                assert_eq!(id, 42);
                discarded.set(true);
            },
        );
        assert!(result.is_err() && discarded.get());
    }

    #[test]
    fn second_screen_allows_home_before_control_and_manual_retry() {
        let switched = std::cell::Cell::new(false);
        let result = prepare_for_tv(
            true,
            || {
                assert!(switched.get());
                Err::<(), _>("no server".into())
            },
            || {
                switched.set(true);
                Ok(())
            },
            |_| panic!(),
        );
        assert!(result.is_err() && switched.get());
        let failed = prepare_for_tv(
            true,
            || panic!(),
            || Err("HOME failed".into()),
            |_: ()| panic!(),
        );
        assert!(failed.is_err());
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

    #[test]
    fn control_starter_invalidates_recovery_and_aborts_superseded_start_without_io() {
        let _guard = RECOVERING_TEST_LOCK.lock().unwrap();
        let tmp = std::env::temp_dir().join(format!(
            "mikvm_connect_starter_test_{}.ini",
            std::process::id()
        ));
        let _ = std::fs::remove_file(&tmp);
        let cfg = Arc::new(Mutex::new(AppConfig::load(tmp.clone())));
        let dev = Arc::new(DeviceController::new(
            PathBuf::new(),
            PathBuf::new(),
            Arc::clone(&cfg),
        ));
        let client_slot = Arc::new(Mutex::new(None));
        let recovery_gen = Arc::new(AtomicU32::new(10));
        let starter = ControlStarter::new(
            PathBuf::new(),
            Arc::clone(&cfg),
            dev,
            0,
            Arc::clone(&client_slot),
            Arc::clone(&recovery_gen),
        );

        // Starting a fresh control session cancels active recovery and bumps recovery_gen.
        set_recovering_gen(10);
        assert!(is_recovering());
        let stale = starter.start_control_params();
        assert!(!is_recovering());
        assert_eq!(stale.generation, 11);
        assert_eq!(recovery_gen.load(Ordering::Acquire), 11);

        // Superseding start invalidates the prior StartControlParams before any ADB/Win32 I/O.
        let newer = starter.start_control_params();
        assert_eq!(newer.generation, 12);
        assert_eq!(
            TakeoverSession::run_start_control_blocking(stale, None),
            Err("接管已取消".to_string())
        );

        // Disconnect claim also invalidates an unpublished in-flight StartControlParams.
        assert_eq!(
            claim_disconnect(&client_slot, &recovery_gen, |_| false),
            Some(13)
        );
        assert_eq!(
            TakeoverSession::run_start_control_blocking(newer, None),
            Err("接管已取消".to_string())
        );

        clear_recovering_all();
        let _ = std::fs::remove_file(&tmp);
    }
}
