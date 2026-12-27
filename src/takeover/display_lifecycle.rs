//! In-memory multi-monitor display lifecycle state machine for TV takeover sessions.
//! Coordinates topology queries, Extend-mode `TvEdgeSide` auto-persistence,
//! `AutoInternalOnTv` Extend<->Internal switching, and lid-open debounced restoration
//! behind the `DisplayBackend` seam.

use super::state::TakeoverMode;
use crate::config::AppConfig;
use crate::display::{DisplayBackend, DisplayTopology, EdgeSide, SavedDisplayConfig};
use std::sync::{Arc, Mutex};

const LID_OPEN_RESTORE_INITIAL_MS: u32 = 650;
const LID_OPEN_RESTORE_DEBOUNCE_MS: u32 = 250;
const LID_OPEN_RESTORE_RETRY_MS: u32 = 1000;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) enum DisplayTimerAction {
    None,
    Schedule(u32),
    Cancel,
}

/// Coordinates multi-monitor topology queries, `TvEdgeSide` auto-persistence,
/// `AutoInternalOnTv` Extend<->Internal switching, and lid-open debounced restoration
/// through the `DisplayBackend` seam so the entire state machine is testable in memory.
pub(super) struct DisplayLifecycle {
    backend: Arc<dyn DisplayBackend>,
    cfg: Arc<Mutex<AppConfig>>,
    topo: DisplayTopology,
    saved_display: SavedDisplayConfig,
    display_restore_attempt: u8,
    lid_open: bool,
}

impl DisplayLifecycle {
    pub(super) fn new(
        backend: Arc<dyn DisplayBackend>,
        cfg: Arc<Mutex<AppConfig>>,
        lid_open: bool,
    ) -> Self {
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

    pub(super) fn topo(&self) -> &DisplayTopology {
        &self.topo
    }

    pub(super) fn refresh_topology(&mut self) {
        let (hint, fallback) = self
            .cfg
            .lock()
            .map(|c| (c.tv_monitor_hint.clone(), c.tv_edge_side))
            .unwrap_or_else(|_| ("Mi Monitor".to_string(), EdgeSide::Left));
        self.topo = self.backend.query_topology(&hint, self.lid_open, fallback);
        // Remember & persist auto-detected physical side whenever Extend mode gives us a real seam
        persist_detected_edge_side(&self.cfg, &self.topo);
    }

    pub(super) fn has_pending_restore(&self) -> bool {
        self.saved_display.has_pending_restore()
    }

    pub(super) fn on_session_ready(
        &mut self,
        prefer_standby: bool,
    ) -> (TakeoverMode, DisplayTimerAction) {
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

    pub(super) fn reconcile_active_mode(&mut self, cur: TakeoverMode) -> TakeoverMode {
        self.refresh_topology();
        match cur {
            TakeoverMode::TvLocked if self.topo.has_visible_pc() => TakeoverMode::TvFocused,
            TakeoverMode::TvFocused | TakeoverMode::TvStandby if !self.topo.has_visible_pc() => {
                TakeoverMode::TvLocked
            }
            _ => cur,
        }
    }

    pub(super) fn on_lid_changed(
        &mut self,
        is_open: bool,
        cur_mode: TakeoverMode,
    ) -> (Option<TakeoverMode>, DisplayTimerAction) {
        if self.lid_open == is_open {
            return (None, DisplayTimerAction::None);
        }
        self.lid_open = is_open;
        if cur_mode.is_session_active() {
            (
                Some(self.reconcile_active_mode(cur_mode)),
                DisplayTimerAction::None,
            )
        } else if is_open && self.saved_display.has_pending_restore() {
            // Wait briefly for Windows CCD to finish waking the internal panel and applying
            // its saved lid-open topology before restoring the user's prior Extend layout.
            self.display_restore_attempt = 0;
            (
                None,
                DisplayTimerAction::Schedule(LID_OPEN_RESTORE_INITIAL_MS),
            )
        } else if !is_open {
            // Keep pending_restore_on_lid_open intact for the next lid-open, just stop timer.
            self.display_restore_attempt = 0;
            (None, DisplayTimerAction::Cancel)
        } else {
            (None, DisplayTimerAction::None)
        }
    }

    pub(super) fn on_display_changed(
        &mut self,
        cur_mode: TakeoverMode,
    ) -> (Option<TakeoverMode>, DisplayTimerAction) {
        if cur_mode.is_session_active() {
            (
                Some(self.reconcile_active_mode(cur_mode)),
                DisplayTimerAction::None,
            )
        } else {
            self.refresh_topology();
            if self.lid_open
                && self.saved_display.has_pending_restore()
                && self.display_restore_attempt == 0
            {
                // Windows CCD just finished switching topology after lid-open; debounce briefly
                // then restore Extend right behind it.
                (
                    None,
                    DisplayTimerAction::Schedule(LID_OPEN_RESTORE_DEBOUNCE_MS),
                )
            } else {
                (None, DisplayTimerAction::None)
            }
        }
    }

    pub(super) fn on_deferred_restore_timer(
        &mut self,
        cur_mode: TakeoverMode,
    ) -> DisplayTimerAction {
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

    pub(super) fn on_session_stop(&mut self, sync_for_exit: bool) -> DisplayTimerAction {
        self.display_restore_attempt = 0;
        if sync_for_exit {
            self.saved_display.restore_if_needed();
        } else {
            self.saved_display.restore_or_defer(self.lid_open);
        }
        DisplayTimerAction::Cancel
    }

    pub(super) fn restore_if_idle(&mut self, cur_mode: TakeoverMode, recovering: bool) {
        if !cur_mode.is_session_active() && !recovering {
            self.saved_display.restore_or_defer(self.lid_open);
        }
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
    use std::path::PathBuf;
    use windows_sys::Win32::Foundation::{POINT, RECT};

    fn dummy_topo(is_ghost: bool, side: Option<EdgeSide>) -> DisplayTopology {
        let r = RECT {
            left: 0,
            top: 0,
            right: 1920,
            bottom: 1080,
        };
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
            seam_segments: vec![crate::display::SeamSegment {
                start: 0,
                end: 1080,
                seam: 0,
            }],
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
                edid_product: 0,
                is_internal: true,
                rect: RECT {
                    left: 0,
                    top: 0,
                    right: 2560,
                    bottom: 1600,
                },
            }];
            if layout == FakeLayout::ExtendRight {
                raw.push(RawTarget {
                    source_key: (1, 0, 1),
                    friendly_name: "Redmi G Pro 27U".to_string(),
                    edid_mfg: 0xA961,
                    edid_product: 0,
                    is_internal: false,
                    rect: RECT {
                        left: 2560,
                        top: 0,
                        right: 6400,
                        bottom: 2160,
                    },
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

    fn temp_cfg_for_display_test(
        name: &str,
        auto_internal: bool,
    ) -> (Arc<Mutex<AppConfig>>, PathBuf) {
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
        let mut sm = DisplayLifecycle::new(
            Arc::clone(&fake) as Arc<dyn DisplayBackend>,
            Arc::clone(&cfg),
            true,
        );
        assert_eq!(sm.topo().edge_side, Some(EdgeSide::Right));
        assert!(sm.topo().tv_ghost_monitor.is_some());
        assert_eq!(cfg.lock().unwrap().tv_edge_side, EdgeSide::Right);

        // 2. Switch to TV with AutoInternalOnTv=true -> collapses Extend -> InternalOnly while keeping PC visible.
        let (mode, timer) = sm.on_session_ready(false);
        assert_eq!(mode, TakeoverMode::TvFocused);
        assert_eq!(timer, DisplayTimerAction::Cancel);
        assert_eq!(fake.layout(), FakeLayout::InternalOnly);
        assert_eq!(fake.counts(), (1, 0));
        assert!(sm.topo().has_visible_pc());
        assert!(sm.topo().tv_ghost_monitor.is_none());
        assert_eq!(sm.topo().edge_side, Some(EdgeSide::Right)); // uses persisted Right side

        // 3. Close laptop lid while in TvFocused -> zero visible PC screens -> TvLocked.
        let (reconciled, timer) = sm.on_lid_changed(false, mode);
        assert_eq!(reconciled, Some(TakeoverMode::TvLocked));
        assert_eq!(timer, DisplayTimerAction::None);
        assert!(!sm.topo().has_visible_pc());

        // 4. Physical remote switches back to DP while lid is closed -> defers Extend restore.
        let timer = sm.on_session_stop(false);
        assert_eq!(timer, DisplayTimerAction::Cancel);
        assert!(sm.has_pending_restore());
        assert_eq!(fake.layout(), FakeLayout::InternalOnly);
        assert_eq!(fake.counts(), (1, 0));

        // 5. Open lid while Idle -> schedules initial 650ms deferred restore timer.
        let (reconciled, timer) = sm.on_lid_changed(true, TakeoverMode::Idle);
        assert_eq!(reconciled, None);
        assert_eq!(
            timer,
            DisplayTimerAction::Schedule(LID_OPEN_RESTORE_INITIAL_MS)
        );

        // 6. Windows CCD emits WM_DISPLAYCHANGE while waking panel -> debounces to 250ms.
        let (reconciled, timer) = sm.on_display_changed(TakeoverMode::Idle);
        assert_eq!(reconciled, None);
        assert_eq!(
            timer,
            DisplayTimerAction::Schedule(LID_OPEN_RESTORE_DEBOUNCE_MS)
        );

        // 7. First timer fires: scripted transient failure -> schedules 1000ms retry, keeps snapshot.
        let timer = sm.on_deferred_restore_timer(TakeoverMode::Idle);
        assert_eq!(
            timer,
            DisplayTimerAction::Schedule(LID_OPEN_RESTORE_RETRY_MS)
        );
        assert!(sm.has_pending_restore());
        assert_eq!(fake.layout(), FakeLayout::InternalOnly);
        assert_eq!(fake.counts(), (1, 1));
        // Another WM_DISPLAYCHANGE during attempt 1 must NOT reset debounce back to 250ms.
        assert_eq!(
            sm.on_display_changed(TakeoverMode::Idle),
            (None, DisplayTimerAction::None)
        );

        // 8. Retry timer fires: restores Extend cleanly and refreshes topology.
        let timer = sm.on_deferred_restore_timer(TakeoverMode::Idle);
        assert_eq!(timer, DisplayTimerAction::None);
        assert!(!sm.has_pending_restore());
        assert_eq!(fake.layout(), FakeLayout::ExtendRight);
        assert_eq!(fake.counts(), (1, 2));
        assert!(sm.topo().tv_ghost_monitor.is_some());

        let _ = std::fs::remove_file(&cfg_path);
    }

    #[test]
    fn display_lifecycle_reentry_and_reclose_cancel_deferred_restore_without_losing_snapshot() {
        let (cfg, cfg_path) = temp_cfg_for_display_test("reentry", true);
        let fake = FakeDisplayBackend::new(FakeLayout::ExtendRight);
        let mut sm = DisplayLifecycle::new(
            Arc::clone(&fake) as Arc<dyn DisplayBackend>,
            Arc::clone(&cfg),
            true,
        );

        // Extend -> TV (InternalOnly) -> Lid close (TvLocked) -> DP return (deferred restore).
        let (mode, _) = sm.on_session_ready(false);
        assert_eq!(mode, TakeoverMode::TvFocused);
        assert_eq!(sm.on_lid_changed(false, mode).0, Some(TakeoverMode::TvLocked));
        sm.on_session_stop(false);
        assert!(sm.has_pending_restore());

        // Lid opens -> arms 650ms timer -> lid closes again before timer fires -> cancels timer, keeps pending.
        assert_eq!(
            sm.on_lid_changed(true, TakeoverMode::Idle),
            (
                None,
                DisplayTimerAction::Schedule(LID_OPEN_RESTORE_INITIAL_MS)
            )
        );
        assert_eq!(
            sm.on_lid_changed(false, TakeoverMode::Idle),
            (None, DisplayTimerAction::Cancel)
        );
        assert!(sm.has_pending_restore());
        // Stale timer callback while lid is closed must be a no-op.
        assert_eq!(
            sm.on_deferred_restore_timer(TakeoverMode::Idle),
            DisplayTimerAction::None
        );
        assert_eq!(fake.counts(), (1, 0));

        // Lid opens again -> arms 650ms -> WM_DISPLAYCHANGE debounces to 250ms.
        assert_eq!(
            sm.on_lid_changed(true, TakeoverMode::Idle),
            (
                None,
                DisplayTimerAction::Schedule(LID_OPEN_RESTORE_INITIAL_MS)
            )
        );
        assert_eq!(
            sm.on_display_changed(TakeoverMode::Idle),
            (
                None,
                DisplayTimerAction::Schedule(LID_OPEN_RESTORE_DEBOUNCE_MS)
            )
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
        assert_eq!(
            sm.on_deferred_restore_timer(reenter_mode),
            DisplayTimerAction::None
        );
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
