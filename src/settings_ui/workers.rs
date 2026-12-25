use super::layout::{
    get_edit_text, set_control_enabled, set_status_text, ID_BTN_SCAN, ID_BTN_UPDATE, ID_EDIT_ADDR,
    ID_LBL_STATUS,
};
use crate::adb::DeviceController;
use crate::config::to_wide;
use crate::lan_scan::{scan_lan_adb_devices, DiscoveredDevice};
use crate::update::{check_latest_release, prepare_self_update, PreparedUpdate, UpdateCheckResult};
use std::sync::atomic::{AtomicU64, AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};
use windows_sys::Win32::Foundation::{HWND, LPARAM, WPARAM};
use windows_sys::Win32::UI::WindowsAndMessaging::{GetDlgItem, PostMessageW, SetWindowTextW, WM_APP};

pub(super) const WM_TEST_DONE: u32 = WM_APP + 50;
pub(super) const WM_SCAN_DONE: u32 = WM_APP + 51;
pub(super) const WM_UPDATE_DONE: u32 = WM_APP + 52;
pub(super) const WM_APPLY_UPDATE_DONE: u32 = WM_APP + 53;

const BUSY_CLAIMING: u64 = u64::MAX;
const STATUS_BOTH_BUSY: &str = "上一次扫描与更新任务仍在后台执行，请稍候...";
const STATUS_SCAN_BUSY: &str = "上一次局域网扫描仍在后台执行，请稍候...";
const STATUS_UPDATE_BUSY: &str = "上一次更新任务仍在后台执行，请稍候...";

static ACTIVE_SETTINGS_HWND: AtomicUsize = AtomicUsize::new(0);
static SCAN_BUSY_GEN: AtomicU64 = AtomicU64::new(0);
static UPDATE_BUSY_GEN: AtomicU64 = AtomicU64::new(0);
static SCAN_GEN: AtomicU64 = AtomicU64::new(0);
static UPDATE_GEN: AtomicU64 = AtomicU64::new(0);
static TEST_GEN: AtomicU64 = AtomicU64::new(0);

static SCAN_RESULT: ResultSlot<Vec<DiscoveredDevice>> = ResultSlot::new();
static UPDATE_RESULT: ResultSlot<UpdateCheckResult> = ResultSlot::new();
static APPLY_UPDATE_RESULT: ResultSlot<ApplyUpdatePayload> = ResultSlot::new();

pub(super) struct ApplyUpdatePayload {
    pub result: Result<PreparedUpdate, String>,
    pub fallback_url: String,
}

impl ApplyUpdatePayload {
    pub(super) fn cleanup_staging(self) {
        if let Ok(prep) = self.result {
            prep.cleanup();
        }
    }
}

struct ResultSlot<T> {
    inner: Mutex<Option<(u64, T)>>,
}

impl<T> ResultSlot<T> {
    const fn new() -> Self {
        Self {
            inner: Mutex::new(None),
        }
    }

    /// Stores `(gen, value)` only if `gen_counter` still matches `gen`.
    /// Returns any discarded value (either `value` if stale/poisoned, or an overwritten entry)
    /// so callers with explicit cleanup (e.g. `PreparedUpdate::cleanup`) never leak staging dirs.
    fn store_if_current(&self, gen: u64, gen_counter: &AtomicU64, value: T) -> Option<T> {
        if gen_counter.load(Ordering::Acquire) != gen {
            return Some(value);
        }
        match self.inner.lock() {
            Ok(mut slot) => slot.replace((gen, value)).map(|(_, old)| old),
            Err(_) => Some(value),
        }
    }

    fn take_if_gen(&self, gen: u64) -> Option<T> {
        let mut slot = self.inner.lock().ok()?;
        if slot.as_ref().is_some_and(|(g, _)| *g == gen) {
            slot.take().map(|(_, v)| v)
        } else {
            None
        }
    }

    fn take_any(&self) -> Option<T> {
        self.inner.lock().ok()?.take().map(|(_, v)| v)
    }
}

fn is_busy(busy_gen: &AtomicU64) -> bool {
    busy_gen.load(Ordering::SeqCst) != 0
}

fn try_acquire_busy_gen(busy_gen: &AtomicU64, gen_counter: &AtomicU64) -> Option<u64> {
    if busy_gen
        .compare_exchange(0, BUSY_CLAIMING, Ordering::SeqCst, Ordering::SeqCst)
        .is_err()
    {
        return None;
    }
    let gen = crate::next_nonzero_u64(gen_counter, BUSY_CLAIMING);
    busy_gen.store(gen, Ordering::SeqCst);
    Some(gen)
}

fn release_busy_gen(busy_gen: &AtomicU64, owner_gen: u64) -> bool {
    if owner_gen == 0 || owner_gen == BUSY_CLAIMING {
        return false;
    }
    busy_gen
        .compare_exchange(owner_gen, 0, Ordering::SeqCst, Ordering::SeqCst)
        .is_ok()
}

struct BusyGenGuard<'a> {
    slot: &'a AtomicU64,
    gen: u64,
    released: bool,
}

impl<'a> BusyGenGuard<'a> {
    fn new(slot: &'a AtomicU64, gen: u64) -> Self {
        Self {
            slot,
            gen,
            released: false,
        }
    }

    fn release_now(&mut self) {
        if !self.released {
            self.released = true;
            release_busy_gen(self.slot, self.gen);
        }
    }
}

impl Drop for BusyGenGuard<'_> {
    fn drop(&mut self) {
        self.release_now();
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum CompletionAction {
    ApplyCurrent,
    StaleRestoreButton,
    StaleKeepDisabled,
}

fn classify_completion(msg_gen: u64, current_gen: u64, busy_gen: u64) -> CompletionAction {
    if msg_gen == current_gen {
        CompletionAction::ApplyCurrent
    } else if busy_gen == 0 {
        CompletionAction::StaleRestoreButton
    } else {
        CompletionAction::StaleKeepDisabled
    }
}

#[derive(Debug, PartialEq, Eq)]
enum ClaimedCompletion<T> {
    ApplyCurrent(Option<T>),
    StaleRestoreButton(Option<T>),
    StaleKeepDisabled(Option<T>),
}

fn claim_completion<T>(
    slot: &ResultSlot<T>,
    msg_gen: u64,
    gen_counter: &AtomicU64,
    busy_gen: &AtomicU64,
) -> ClaimedCompletion<T> {
    let payload = slot.take_if_gen(msg_gen);
    match classify_completion(
        msg_gen,
        gen_counter.load(Ordering::Acquire),
        busy_gen.load(Ordering::SeqCst),
    ) {
        CompletionAction::ApplyCurrent => ClaimedCompletion::ApplyCurrent(payload),
        CompletionAction::StaleRestoreButton => ClaimedCompletion::StaleRestoreButton(payload),
        CompletionAction::StaleKeepDisabled => ClaimedCompletion::StaleKeepDisabled(payload),
    }
}

fn publish_worker_result_with<T>(
    slot: &ResultSlot<T>,
    gen: u64,
    gen_counter: &AtomicU64,
    busy_guard: &mut BusyGenGuard<'_>,
    value: T,
    post: impl FnOnce() -> bool,
    mut cleanup: impl FnMut(T),
) -> bool {
    if let Some(discarded) = slot.store_if_current(gen, gen_counter, value) {
        cleanup(discarded);
    }
    // Release busy ownership BEFORE posting so the UI thread never sees a transient
    // false-busy window after handling the completion message. Pairs with
    // ACTIVE_SETTINGS_HWND.store(..., SeqCst) in attach_active_window (Dekker).
    busy_guard.release_now();
    let posted = post();
    if !posted {
        if let Some(discarded) = slot.take_if_gen(gen) {
            cleanup(discarded);
        }
    }
    posted
}

fn finish_worker_result<T>(
    slot: &ResultSlot<T>,
    gen: u64,
    gen_counter: &AtomicU64,
    busy_guard: &mut BusyGenGuard<'_>,
    msg: u32,
    value: T,
    cleanup: impl FnMut(T),
) {
    let _ = publish_worker_result_with(
        slot,
        gen,
        gen_counter,
        busy_guard,
        value,
        || unsafe { post_to_active_settings(msg, gen as WPARAM, 0) },
        cleanup,
    );
}

fn busy_status_text(scan_busy: bool, update_busy: bool) -> &'static str {
    match (scan_busy, update_busy) {
        (true, true) => STATUS_BOTH_BUSY,
        (true, false) => STATUS_SCAN_BUSY,
        (false, true) => STATUS_UPDATE_BUSY,
        (false, false) => "",
    }
}

fn next_status_after_stale_completion(
    current_text: &str,
    scan_busy: bool,
    update_busy: bool,
) -> Option<&'static str> {
    if matches!(
        current_text,
        STATUS_BOTH_BUSY | STATUS_SCAN_BUSY | STATUS_UPDATE_BUSY
    ) {
        Some(busy_status_text(scan_busy, update_busy))
    } else {
        None
    }
}

unsafe fn post_to_active_settings(msg: u32, wp: WPARAM, lp: LPARAM) -> bool {
    let raw = ACTIVE_SETTINGS_HWND.load(Ordering::SeqCst);
    if raw == 0 {
        return false;
    }
    PostMessageW(raw as HWND, msg, wp, lp) != 0
}

unsafe fn refresh_busy_status_if_placeholder(hwnd: HWND) {
    let lbl = GetDlgItem(hwnd, ID_LBL_STATUS);
    if lbl.is_null() {
        return;
    }
    let current = get_edit_text(hwnd, ID_LBL_STATUS);
    if let Some(next) = next_status_after_stale_completion(
        &current,
        is_busy(&SCAN_BUSY_GEN),
        is_busy(&UPDATE_BUSY_GEN),
    ) {
        SetWindowTextW(lbl, to_wide(next).as_ptr());
    }
}

unsafe fn complete_async_action<T>(
    hwnd: HWND,
    btn_id: i32,
    msg_gen: u64,
    slot: &ResultSlot<T>,
    gen_counter: &AtomicU64,
    busy_gen: &AtomicU64,
    on_discard: impl FnOnce(T),
) -> Option<T> {
    match claim_completion(slot, msg_gen, gen_counter, busy_gen) {
        ClaimedCompletion::StaleKeepDisabled(payload) => {
            if let Some(p) = payload {
                on_discard(p);
            }
            None
        }
        ClaimedCompletion::StaleRestoreButton(payload) => {
            if let Some(p) = payload {
                on_discard(p);
            }
            set_control_enabled(hwnd, btn_id, true);
            refresh_busy_status_if_placeholder(hwnd);
            None
        }
        ClaimedCompletion::ApplyCurrent(payload) => {
            set_control_enabled(hwnd, btn_id, true);
            payload
        }
    }
}

/// Publishes the newly created dialog HWND (SeqCst) AFTER all controls exist and BEFORE
/// reading busy flags, pairing with worker SeqCst release-before-post (Dekker) so a
/// reopened window never misses a wakeup.
pub(super) unsafe fn attach_active_window(hwnd: HWND) {
    ACTIVE_SETTINGS_HWND.store(hwnd as usize, Ordering::SeqCst);
    let scan_busy = is_busy(&SCAN_BUSY_GEN);
    let update_busy = is_busy(&UPDATE_BUSY_GEN);
    if scan_busy {
        set_control_enabled(hwnd, ID_BTN_SCAN, false);
    }
    if update_busy {
        set_control_enabled(hwnd, ID_BTN_UPDATE, false);
    }
    let initial_status = busy_status_text(scan_busy, update_busy);
    if !initial_status.is_empty() {
        set_status_text(hwnd, initial_status);
    }
}

/// Clears active HWND, bumps all async operation generations so in-flight workers cannot
/// inject stale results into a reopened window, and drains pending slots (cleaning up any
/// staged update directory).
pub(super) fn detach_and_invalidate_window(hwnd: HWND) {
    let _ = ACTIVE_SETTINGS_HWND.compare_exchange(
        hwnd as usize,
        0,
        Ordering::SeqCst,
        Ordering::SeqCst,
    );
    let _ = crate::next_nonzero_u64(&SCAN_GEN, BUSY_CLAIMING);
    let _ = crate::next_nonzero_u64(&UPDATE_GEN, BUSY_CLAIMING);
    let _ = crate::next_nonzero_u64(&TEST_GEN, BUSY_CLAIMING);
    let _ = SCAN_RESULT.take_any();
    let _ = UPDATE_RESULT.take_any();
    if let Some(payload) = APPLY_UPDATE_RESULT.take_any() {
        payload.cleanup_staging();
    }
}

pub(super) unsafe fn spawn_scan(hwnd: HWND, dev: Arc<DeviceController>) {
    let Some(gen) = try_acquire_busy_gen(&SCAN_BUSY_GEN, &SCAN_GEN) else {
        set_status_text(hwnd, STATUS_SCAN_BUSY);
        return;
    };
    let hint = get_edit_text(hwnd, ID_EDIT_ADDR);
    set_control_enabled(hwnd, ID_BTN_SCAN, false);
    set_status_text(hwnd, "正在扫描局域网 5555 无线 ADB 设备...");
    std::thread::spawn(move || {
        let mut busy_guard = BusyGenGuard::new(&SCAN_BUSY_GEN, gen);
        let found = scan_lan_adb_devices(&dev, &hint);
        finish_worker_result(
            &SCAN_RESULT,
            gen,
            &SCAN_GEN,
            &mut busy_guard,
            WM_SCAN_DONE,
            found,
            |_| {},
        );
    });
}

pub(super) fn spawn_test(dev: Arc<DeviceController>, addr: String) {
    let gen = crate::next_nonzero_u64(&TEST_GEN, BUSY_CLAIMING);
    std::thread::spawn(move || {
        let ok = dev.test_connect(&addr);
        unsafe {
            let _ = post_to_active_settings(WM_TEST_DONE, if ok { 1 } else { 0 }, gen as LPARAM);
        }
    });
}

pub(super) fn is_current_test_gen(lp: LPARAM) -> bool {
    (lp as u64) == TEST_GEN.load(Ordering::Acquire)
}

pub(super) unsafe fn spawn_update_check(hwnd: HWND) {
    let Some(gen) = try_acquire_busy_gen(&UPDATE_BUSY_GEN, &UPDATE_GEN) else {
        set_status_text(hwnd, STATUS_UPDATE_BUSY);
        return;
    };
    set_control_enabled(hwnd, ID_BTN_UPDATE, false);
    set_status_text(hwnd, "正在检查 GitHub 最新版本...");
    std::thread::spawn(move || {
        let mut busy_guard = BusyGenGuard::new(&UPDATE_BUSY_GEN, gen);
        let res = check_latest_release();
        finish_worker_result(
            &UPDATE_RESULT,
            gen,
            &UPDATE_GEN,
            &mut busy_guard,
            WM_UPDATE_DONE,
            res,
            |_| {},
        );
    });
}

pub(super) unsafe fn spawn_apply_update(hwnd: HWND, latest: String, fallback_url: String) {
    let Some(dl_gen) = try_acquire_busy_gen(&UPDATE_BUSY_GEN, &UPDATE_GEN) else {
        set_status_text(hwnd, STATUS_UPDATE_BUSY);
        return;
    };
    set_control_enabled(hwnd, ID_BTN_UPDATE, false);
    set_status_text(hwnd, &format!("正在下载 {} 并校验 SHA256...", latest));
    std::thread::spawn(move || {
        let mut busy_guard = BusyGenGuard::new(&UPDATE_BUSY_GEN, dl_gen);
        let prep = prepare_self_update(&latest);
        finish_worker_result(
            &APPLY_UPDATE_RESULT,
            dl_gen,
            &UPDATE_GEN,
            &mut busy_guard,
            WM_APPLY_UPDATE_DONE,
            ApplyUpdatePayload {
                result: prep,
                fallback_url,
            },
            ApplyUpdatePayload::cleanup_staging,
        );
    });
}

pub(super) unsafe fn complete_scan(hwnd: HWND, wp: WPARAM) -> Option<Vec<DiscoveredDevice>> {
    complete_async_action(
        hwnd,
        ID_BTN_SCAN,
        wp as u64,
        &SCAN_RESULT,
        &SCAN_GEN,
        &SCAN_BUSY_GEN,
        |_| {},
    )
}

pub(super) unsafe fn complete_update_check(hwnd: HWND, wp: WPARAM) -> Option<UpdateCheckResult> {
    complete_async_action(
        hwnd,
        ID_BTN_UPDATE,
        wp as u64,
        &UPDATE_RESULT,
        &UPDATE_GEN,
        &UPDATE_BUSY_GEN,
        |_| {},
    )
}

pub(super) unsafe fn complete_apply_update(hwnd: HWND, wp: WPARAM) -> Option<ApplyUpdatePayload> {
    complete_async_action(
        hwnd,
        ID_BTN_UPDATE,
        wp as u64,
        &APPLY_UPDATE_RESULT,
        &UPDATE_GEN,
        &UPDATE_BUSY_GEN,
        ApplyUpdatePayload::cleanup_staging,
    )
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn settings_reopen_restores_button_and_status_when_stale_worker_finishes() {
        let busy = AtomicU64::new(0);
        let gen_counter = AtomicU64::new(0);

        // Window A starts a scan task (gen = 1).
        let gen1 = try_acquire_busy_gen(&busy, &gen_counter).expect("first acquire succeeds");
        assert_eq!(gen1, 1);
        assert!(is_busy(&busy));

        // Duplicate attempt while running is rejected WITHOUT advancing gen_counter.
        assert_eq!(try_acquire_busy_gen(&busy, &gen_counter), None);
        assert_eq!(gen_counter.load(Ordering::Acquire), 1);

        // Window A closes -> generation bumps to 2, but worker gen1 is still running.
        let win_b_gen = crate::next_nonzero_u64(&gen_counter, BUSY_CLAIMING);
        assert_eq!(win_b_gen, 2);
        assert!(is_busy(&busy));
        assert_eq!(busy_status_text(true, false), STATUS_SCAN_BUSY);

        // Old worker gen1 finishes: releases busy BEFORE posting stale completion message.
        assert!(release_busy_gen(&busy, gen1));
        assert!(!is_busy(&busy));

        // Window B receives WM_SCAN_DONE(gen1): must NOT apply stale result, MUST restore button!
        assert_eq!(
            classify_completion(gen1, win_b_gen, busy.load(Ordering::SeqCst)),
            CompletionAction::StaleRestoreButton
        );
        assert_eq!(
            next_status_after_stale_completion(STATUS_SCAN_BUSY, false, false),
            Some("")
        );
        // Dual-busy banner steps down cleanly when only one task finished, and user messages stay untouched.
        assert_eq!(
            next_status_after_stale_completion(STATUS_BOTH_BUSY, false, true),
            Some(STATUS_UPDATE_BUSY)
        );
        assert_eq!(
            next_status_after_stale_completion("连接成功！设备已就绪", false, false),
            None
        );
    }

    #[test]
    fn settings_busy_gen_cas_blocks_non_owner_and_release_before_post_allows_followup() {
        let busy = AtomicU64::new(0);
        let gen_counter = AtomicU64::new(0);

        // Task 1 (e.g. check_latest_release) acquires gen1 and releases BEFORE posting WM_UPDATE_DONE.
        let gen1 = try_acquire_busy_gen(&busy, &gen_counter).unwrap();
        {
            let mut guard = BusyGenGuard::new(&busy, gen1);
            guard.release_now();
            assert!(!is_busy(&busy));
            assert_eq!(
                classify_completion(
                    gen1,
                    gen_counter.load(Ordering::Acquire),
                    busy.load(Ordering::SeqCst)
                ),
                CompletionAction::ApplyCurrent
            );

            // Immediate follow-up (e.g. clicking IDYES to start prepare_self_update) succeeds with zero false-busy!
            let gen2 = try_acquire_busy_gen(&busy, &gen_counter)
                .expect("follow-up download after release-before-post must succeed");
            assert_eq!(gen2, 2);

            // Non-owner stale gen1 CANNOT release gen2's busy slot, and dropping guard1 is also a no-op!
            assert!(!release_busy_gen(&busy, gen1));
            assert_eq!(busy.load(Ordering::SeqCst), gen2);
            assert_eq!(
                classify_completion(gen1, gen2, busy.load(Ordering::SeqCst)),
                CompletionAction::StaleKeepDisabled
            );
            drop(guard);
            assert_eq!(busy.load(Ordering::SeqCst), gen2);

            // RAII drop of owner guard2 releases busy slot cleanly.
            let _guard2 = BusyGenGuard::new(&busy, gen2);
        }
        assert!(!is_busy(&busy));
    }

    #[test]
    fn busy_gen_guard_release_is_idempotent_and_rejects_sentinel_gens() {
        let busy = AtomicU64::new(BUSY_CLAIMING);
        assert!(!release_busy_gen(&busy, 0));
        assert!(!release_busy_gen(&busy, BUSY_CLAIMING));
        assert_eq!(busy.load(Ordering::SeqCst), BUSY_CLAIMING);

        busy.store(0, Ordering::SeqCst);
        let gen_counter = AtomicU64::new(0);
        let gen1 = try_acquire_busy_gen(&busy, &gen_counter).unwrap();
        let mut guard1 = BusyGenGuard::new(&busy, gen1);

        guard1.release_now();
        assert!(!is_busy(&busy));

        // Second release_now() and subsequent Drop must be complete no-ops even after a new owner acquires.
        let gen2 = try_acquire_busy_gen(&busy, &gen_counter).unwrap();
        let _guard2 = BusyGenGuard::new(&busy, gen2);
        guard1.release_now();
        assert_eq!(busy.load(Ordering::SeqCst), gen2);
        drop(guard1);
        assert_eq!(busy.load(Ordering::SeqCst), gen2);
    }

    #[test]
    fn result_slot_enforces_gen_matching_and_returns_discarded_payloads() {
        let slot: ResultSlot<&'static str> = ResultSlot::new();
        let gen_counter = AtomicU64::new(5);

        // Stale store is rejected and returned to caller for cleanup without mutating the slot.
        assert_eq!(slot.store_if_current(4, &gen_counter, "stale"), Some("stale"));
        assert_eq!(slot.take_any(), None);

        // Matching store succeeds and returns None; overwriting returns the prior payload.
        assert_eq!(slot.store_if_current(5, &gen_counter, "first"), None);
        assert_eq!(slot.store_if_current(5, &gen_counter, "second"), Some("first"));

        // Mismatched take_if_gen preserves the stored value; matching take_if_gen drains it.
        assert_eq!(slot.take_if_gen(4), None);
        assert_eq!(slot.take_if_gen(5), Some("second"));
        assert_eq!(slot.take_if_gen(5), None);

        // take_any drains regardless of generation (WM_DESTROY cleanup path).
        assert_eq!(slot.store_if_current(5, &gen_counter, "pending"), None);
        assert_eq!(slot.take_any(), Some("pending"));
        assert_eq!(slot.take_any(), None);
    }

    #[test]
    fn claim_completion_routes_all_states_and_preserves_newer_slot_entries() {
        let slot: ResultSlot<&'static str> = ResultSlot::new();
        let gen_counter = AtomicU64::new(0);
        let busy = AtomicU64::new(0);

        // 1. Current completion delivers payload and drains slot.
        let gen1 = try_acquire_busy_gen(&busy, &gen_counter).unwrap();
        assert_eq!(slot.store_if_current(gen1, &gen_counter, "v1"), None);
        assert!(release_busy_gen(&busy, gen1));
        assert_eq!(
            claim_completion(&slot, gen1, &gen_counter, &busy),
            ClaimedCompletion::ApplyCurrent(Some("v1"))
        );
        // Re-claiming same gen after slot is empty yields ApplyCurrent(None).
        assert_eq!(
            claim_completion(&slot, gen1, &gen_counter, &busy),
            ClaimedCompletion::ApplyCurrent(None)
        );

        // 2. Stale completion when idle yields StaleRestoreButton and returns stale payload for cleanup.
        let gen2 = try_acquire_busy_gen(&busy, &gen_counter).unwrap();
        assert_eq!(slot.store_if_current(gen2, &gen_counter, "v2"), None);
        assert!(release_busy_gen(&busy, gen2));
        let _closed_bump = crate::next_nonzero_u64(&gen_counter, BUSY_CLAIMING);
        assert_eq!(
            claim_completion(&slot, gen2, &gen_counter, &busy),
            ClaimedCompletion::StaleRestoreButton(Some("v2"))
        );

        // 3. Stale completion while a newer task is active yields StaleKeepDisabled and does NOT steal newer payload.
        let gen3 = try_acquire_busy_gen(&busy, &gen_counter).unwrap();
        assert_eq!(slot.store_if_current(gen3, &gen_counter, "v3"), None);
        assert_eq!(
            claim_completion(&slot, gen2, &gen_counter, &busy),
            ClaimedCompletion::StaleKeepDisabled(None)
        );
        assert_eq!(slot.take_if_gen(gen3), Some("v3"));
        assert!(release_busy_gen(&busy, gen3));
    }

    #[test]
    fn publish_worker_result_releases_busy_before_post_and_reclaims_on_failed_post() {
        let slot: ResultSlot<&'static str> = ResultSlot::new();
        let gen_counter = AtomicU64::new(0);
        let busy = AtomicU64::new(0);

        // Case A: Successful post observes busy ALREADY cleared (Dekker release-before-post).
        let gen1 = try_acquire_busy_gen(&busy, &gen_counter).unwrap();
        let mut guard1 = BusyGenGuard::new(&busy, gen1);
        let mut cleaned = Vec::new();
        let posted = publish_worker_result_with(
            &slot,
            gen1,
            &gen_counter,
            &mut guard1,
            "ok-1",
            || {
                assert!(
                    !is_busy(&busy),
                    "busy slot MUST be released before posting completion message"
                );
                true
            },
            |v| cleaned.push(v),
        );
        assert!(posted);
        assert!(cleaned.is_empty());
        assert_eq!(slot.take_if_gen(gen1), Some("ok-1"));

        // Case B: Failed post (window closed mid-flight) reclaims slot and invokes cleanup.
        let gen2 = try_acquire_busy_gen(&busy, &gen_counter).unwrap();
        let mut guard2 = BusyGenGuard::new(&busy, gen2);
        let posted = publish_worker_result_with(
            &slot,
            gen2,
            &gen_counter,
            &mut guard2,
            "reclaim-me",
            || {
                assert!(!is_busy(&busy));
                false
            },
            |v| cleaned.push(v),
        );
        assert!(!posted);
        assert_eq!(cleaned, vec!["reclaim-me"]);
        assert_eq!(slot.take_any(), None);

        // Case C: Generation already bumped before publish -> cleaned immediately, busy still released before post.
        let gen3 = try_acquire_busy_gen(&busy, &gen_counter).unwrap();
        let mut guard3 = BusyGenGuard::new(&busy, gen3);
        let _bumped = crate::next_nonzero_u64(&gen_counter, BUSY_CLAIMING);
        cleaned.clear();
        let posted = publish_worker_result_with(
            &slot,
            gen3,
            &gen_counter,
            &mut guard3,
            "stale-payload",
            || {
                assert!(!is_busy(&busy));
                true
            },
            |v| cleaned.push(v),
        );
        assert!(posted);
        assert_eq!(cleaned, vec!["stale-payload"]);
        assert_eq!(slot.take_any(), None);
    }

    #[test]
    fn busy_status_and_placeholder_transitions_cover_all_combinations() {
        assert_eq!(busy_status_text(true, true), STATUS_BOTH_BUSY);
        assert_eq!(busy_status_text(true, false), STATUS_SCAN_BUSY);
        assert_eq!(busy_status_text(false, true), STATUS_UPDATE_BUSY);
        assert_eq!(busy_status_text(false, false), "");

        assert_eq!(
            next_status_after_stale_completion(STATUS_BOTH_BUSY, true, false),
            Some(STATUS_SCAN_BUSY)
        );
        assert_eq!(
            next_status_after_stale_completion(STATUS_BOTH_BUSY, false, true),
            Some(STATUS_UPDATE_BUSY)
        );
        assert_eq!(
            next_status_after_stale_completion(STATUS_UPDATE_BUSY, false, false),
            Some("")
        );
        assert_eq!(next_status_after_stale_completion("", false, false), None);
        assert_eq!(
            next_status_after_stale_completion("保存失败：权限不足", false, false),
            None
        );
    }
}
