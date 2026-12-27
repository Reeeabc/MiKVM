//! On-demand `MiTVDaemon.jar` process lifecycle, shadow kill handle (`daemon_child`),
//! address-scoped rootless negative-cache backoff, and coalescing slider worker (`DaemonSliderHub`).

use super::transport::{wait_child_bounded, DeviceState};
use super::{DeviceController, SuMode, MIN_BACKLIGHT};
use std::io::{BufRead, BufReader, Read, Write};
use std::os::windows::process::CommandExt;
use std::process::{Child, ChildStdin, Command, Stdio};
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{mpsc, Arc, Condvar, Mutex};
use std::time::{Duration, Instant};
use windows_sys::Win32::System::Threading::CREATE_NO_WINDOW;

const DAEMON_IDLE_SECS: u64 = 25;
const DAEMON_READY_TIMEOUT_MS: u64 = 2500;
const DAEMON_CMD_TIMEOUT_MS: u64 = 1200;
const DAEMON_FAIL_BACKOFF_SECS: u64 = 60;
const STEP_BL_SYNC_DELAY_MS: u64 = 450;

struct DaemonProc {
    addr: String,
    child: Arc<Mutex<Option<Child>>>,
    stdin: ChildStdin,
    lines_rx: mpsc::Receiver<String>,
}

impl DaemonProc {
    fn is_running(&self) -> bool {
        self.child
            .lock()
            .ok()
            .and_then(|mut g| g.as_mut().map(|c| matches!(c.try_wait(), Ok(None))))
            .unwrap_or(false)
    }

    fn send_cmd(&mut self, cmd: &str) -> Option<String> {
        if self.stdin.write_all(cmd.as_bytes()).is_err()
            || self.stdin.write_all(b"\n").is_err()
            || self.stdin.flush().is_err()
        {
            return None;
        }
        self.lines_rx
            .recv_timeout(Duration::from_millis(DAEMON_CMD_TIMEOUT_MS))
            .ok()
            .map(|l| l.trim().to_string())
    }

    fn shutdown(mut self) {
        let _ = self.stdin.write_all(b"Q\n");
        let _ = self.stdin.flush();
        drop(self.stdin);
        let child_opt = self.child.lock().ok().and_then(|mut g| g.take());
        if let Some(mut child) = child_opt {
            let _ = wait_child_bounded(&mut child, 350);
        }
    }
}

fn kill_shared_child(slot: &Mutex<Option<Arc<Mutex<Option<Child>>>>>) {
    let handle = slot.lock().ok().and_then(|mut g| g.take());
    if let Some(child_arc) = handle {
        if let Ok(mut cg) = child_arc.lock() {
            if let Some(mut child) = cg.take() {
                let _ = child.kill();
                let _ = child.wait();
            }
        }
    }
}

fn sanitize_log_snippet(bytes: &[u8]) -> String {
    let text = String::from_utf8_lossy(bytes);
    let mut out = String::new();
    let mut prev_space = false;
    for ch in text.chars() {
        let c = if ch.is_control() || ch.is_whitespace() {
            ' '
        } else {
            ch
        };
        if c == ' ' {
            if !out.is_empty() && !prev_space {
                out.push(' ');
                prev_space = true;
            }
        } else {
            out.push(c);
            prev_space = false;
        }
        if out.chars().count() >= 200 {
            break;
        }
    }
    out.trim().to_string()
}

fn parse_daemon_get_reply(resp: &str) -> (Option<i32>, Option<i32>) {
    let mut parts = resp.split_whitespace();
    if parts.next() != Some("G") {
        return (None, None);
    }
    let bl = parts
        .next()
        .and_then(|s| s.parse::<i32>().ok())
        .filter(|v| (0..=100).contains(v));
    let vol = parts
        .next()
        .and_then(|s| s.parse::<i32>().ok())
        .filter(|v| (0..=100).contains(v));
    (bl, vol)
}

/// Exact O(1) composition of any non-empty sequence of relative backlight steps
/// `x -> clamp(x + d, MIN_BACKLIGHT, 100)` over `x in 0..=100`.
///
/// Any sequence of clamped additions reduces losslessly to `clamp(x + offset, min_out, max_out)`,
/// preserving boundary clamping semantics even when opposite steps coalesce in the same batch
/// (e.g. `100 -> +5 -> -5 => 95`, `98 -> +5 -> -10 => 90`, `1 -> -5 -> +5 => 6`).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
struct StepChain {
    offset: i32,
    min_out: i32,
    max_out: i32,
}

impl StepChain {
    fn single(delta: i32) -> Self {
        let d = delta.clamp(-100, 100);
        let min_out = d.clamp(MIN_BACKLIGHT, 100);
        let max_out = (100 + d).clamp(MIN_BACKLIGHT, 100);
        let offset = if min_out == max_out { 0 } else { d };
        Self {
            offset,
            min_out,
            max_out,
        }
    }

    fn then(self, delta: i32) -> Self {
        let d = delta.clamp(-100, 100);
        let min_out = (self.min_out + d).clamp(MIN_BACKLIGHT, 100);
        let max_out = (self.max_out + d).clamp(MIN_BACKLIGHT, 100);
        let offset = if min_out == max_out {
            0
        } else {
            self.offset.saturating_add(d)
        };
        Self {
            offset,
            min_out,
            max_out,
        }
    }

    fn apply(self, base: i32) -> i32 {
        base.saturating_add(self.offset)
            .clamp(self.min_out, self.max_out)
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum BacklightOp {
    /// Absolute backlight target (`MIN_BACKLIGHT..=100`).
    /// `schedule_sync` is `true` when modified by a hotkey step (schedules 450ms delayed PQ sync)
    /// and `false` for explicit slider drags (synced on mouse release via `sync_backlight`).
    Set { value: i32, schedule_sync: bool },
    /// Exact ordered composition of relative hotkey steps applied on top of the current backlight.
    Step(StepChain),
}

#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub(super) struct DeviceTarget {
    pub(super) addr: String,
    pub(super) epoch: u64,
}

#[derive(Default, Debug, PartialEq, Eq)]
struct SliderQueue {
    target: Option<DeviceTarget>,
    backlight_op: Option<BacklightOp>,
    volume: Option<i32>,
    sync_backlight: Option<i32>,
    warm: bool,
    stop_daemon: bool,
}

impl SliderQueue {
    fn has_work(&self) -> bool {
        self.backlight_op.is_some()
            || self.volume.is_some()
            || self.sync_backlight.is_some()
            || self.warm
            || self.stop_daemon
    }

    fn runs_backlight(&self) -> bool {
        !self.stop_daemon && self.backlight_op.is_some()
    }

    fn bind_target(&mut self, target: DeviceTarget) {
        let mismatch = self.target.as_ref().is_some_and(|prev| {
            prev.epoch != target.epoch || !prev.addr.eq_ignore_ascii_case(&target.addr)
        });
        if mismatch {
            self.backlight_op = None;
            self.volume = None;
            self.sync_backlight = None;
            self.warm = false;
        }
        self.target = Some(target);
    }
}

fn compute_slider_idle_wait(
    pending_bl_sync_at: Option<Instant>,
    daemon_alive: bool,
    keep_warm: bool,
    last_activity: Instant,
) -> Duration {
    if let Some(at) = pending_bl_sync_at {
        let now = Instant::now();
        if now >= at {
            Duration::from_millis(1)
        } else {
            at - now
        }
    } else if daemon_alive && !keep_warm {
        let elapsed = last_activity.elapsed();
        let idle = Duration::from_secs(DAEMON_IDLE_SECS);
        if elapsed >= idle {
            Duration::from_millis(1)
        } else {
            idle - elapsed
        }
    } else {
        Duration::from_secs(60)
    }
}

/// Internal seam separating `slider_worker_loop`'s coalescing and delayed `pending_bl_sync`
/// state machine from live ADB/daemon/DDC I/O so tests can drive exact timelines in memory.
trait SliderBackend {
    fn now(&self) -> Instant {
        Instant::now()
    }
    fn is_target_current(&self, target: &DeviceTarget) -> bool;
    fn clear_daemon(&mut self);
    fn warm_daemon(&mut self, target: &DeviceTarget);
    fn read_backlight_fallback(&mut self, target: &DeviceTarget) -> Option<i32>;
    fn write_backlight(&mut self, target: &DeviceTarget, val: i32) -> bool;
    fn write_volume(&mut self, target: &DeviceTarget, val: i32);
    fn sync_backlight(&mut self, target: &DeviceTarget, val: i32);
}

/// Snapshot taken before a background hardware backlight readout (`query_status`).
///
/// Only probes started while no backlight write is queued or in-flight (`idle_epoch.is_some()`)
/// and finished before any write is enqueued or completes can populate `BacklightCache`.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) struct BacklightProbe {
    idle_epoch: Option<u64>,
}

/// Result of a fast warm `MiTVDaemon` status query (`G`).
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub(super) struct WarmStatus {
    pub(super) backlight: Option<i32>,
    pub(super) volume: Option<i32>,
    pub(super) got_raw_bl: bool,
}

struct BacklightState {
    value: Option<i32>,
    /// Monotonically incremented on every backlight enqueue (drag or step) and every
    /// worker hardware-write completion so concurrent status probes reject stale readouts.
    probe_epoch: u64,
    /// Monotonically incremented only on explicit absolute drags (`queue_backlight`).
    /// Newer drags supersede older popped worker operations, whereas newer additive hotkey
    /// steps preserve already-popped steps so consecutive steps never drop.
    abs_gen: u64,
    /// True while `SliderQueue` holds a pending `backlight_op`.
    queued: bool,
    /// True while the single slider worker is executing a popped `backlight_op` until
    /// hardware `write_backlight` finishes.
    in_flight: bool,
}

/// Leaf-locked cache coordinating backlight reads/writes across UI slider drags,
/// hotkey steps, the single slider worker, and background status probes.
///
/// Lock invariant: pure leaf lock — never acquires another mutex or performs I/O.
pub(super) struct BacklightCache {
    inner: Mutex<BacklightState>,
}

impl BacklightCache {
    fn new() -> Self {
        Self {
            inner: Mutex::new(BacklightState {
                value: None,
                probe_epoch: 0,
                abs_gen: 0,
                queued: false,
                in_flight: false,
            }),
        }
    }

    fn load(&self) -> Option<i32> {
        self.inner.lock().ok().and_then(|s| s.value)
    }

    #[cfg(test)]
    fn abs_gen(&self) -> u64 {
        self.inner.lock().map(|s| s.abs_gen).unwrap_or(0)
    }

    fn is_superseded(&self, expected_abs_gen: u64) -> bool {
        self.inner
            .lock()
            .map(|s| s.abs_gen != expected_abs_gen)
            .unwrap_or(false)
    }

    fn is_busy(&self) -> bool {
        self.inner
            .lock()
            .map(|s| s.queued || s.in_flight)
            .unwrap_or(false)
    }

    fn record_user_set(&self, val: i32, queued: bool) -> u64 {
        let clamped = val.clamp(0, 100);
        if let Ok(mut s) = self.inner.lock() {
            s.value = Some(clamped);
            s.probe_epoch = s.probe_epoch.wrapping_add(1);
            s.abs_gen = s.abs_gen.wrapping_add(1);
            if queued {
                s.queued = true;
            }
            s.abs_gen
        } else {
            0
        }
    }

    fn record_user_step(&self, coalesced_set_value: Option<i32>, has_queued_bl: bool) {
        if let Ok(mut s) = self.inner.lock() {
            if let Some(v) = coalesced_set_value {
                s.value = Some(v.clamp(0, 100));
            }
            s.probe_epoch = s.probe_epoch.wrapping_add(1);
            s.queued = has_queued_bl;
        }
    }

    fn on_worker_dequeue(&self, runs_backlight: bool) -> u64 {
        if let Ok(mut s) = self.inner.lock() {
            s.queued = false;
            if runs_backlight {
                s.in_flight = true;
            }
            s.abs_gen
        } else {
            0
        }
    }

    fn mark_in_flight(&self) {
        if let Ok(mut s) = self.inner.lock() {
            s.in_flight = true;
        }
    }

    /// Resolves and commits a popped relative step chain only if no newer explicit slider drag
    /// superseded `expected_abs_gen`. Newer additive steps do not bump `abs_gen`, so
    /// consecutive hotkey steps commit sequentially without dropping a step.
    fn commit_worker_step(
        &self,
        expected_abs_gen: u64,
        fallback_cur: i32,
        chain: StepChain,
    ) -> Option<i32> {
        let mut s = self.inner.lock().ok()?;
        if s.abs_gen != expected_abs_gen {
            return None;
        }
        let base = s.value.unwrap_or(fallback_cur);
        let next = chain.apply(base);
        s.value = Some(next);
        s.probe_epoch = s.probe_epoch.wrapping_add(1);
        Some(next)
    }

    fn finish_worker_op(&self) {
        if let Ok(mut s) = self.inner.lock() {
            s.in_flight = false;
            s.probe_epoch = s.probe_epoch.wrapping_add(1);
        }
    }

    fn clear_for_device_change(&self) {
        if let Ok(mut s) = self.inner.lock() {
            s.value = None;
            s.probe_epoch = s.probe_epoch.wrapping_add(1);
            s.abs_gen = s.abs_gen.wrapping_add(1);
        }
    }

    fn begin_probe(&self) -> BacklightProbe {
        let idle_epoch = self.inner.lock().ok().and_then(|s| {
            if s.queued || s.in_flight {
                None
            } else {
                Some(s.probe_epoch)
            }
        });
        BacklightProbe { idle_epoch }
    }

    /// Commits a background hardware reading only if no backlight write was pending/in-flight
    /// when `probe` began and no write arrived or finished before commit.
    ///
    /// Returns `Some(clamped)` when fresh, `s.value` (authoritative cached target) when stale,
    /// or `None` when stale and no authoritative value is cached yet (avoiding leaking stale
    /// pre-step hardware readings to the UI).
    fn store_probe_if_fresh(&self, val: i32, probe: BacklightProbe) -> Option<i32> {
        let clamped = val.clamp(0, 100);
        let Ok(mut s) = self.inner.lock() else {
            return Some(clamped);
        };
        if let Some(expected_epoch) = probe.idle_epoch {
            if !s.queued && !s.in_flight && s.probe_epoch == expected_epoch {
                s.value = Some(clamped);
                return Some(clamped);
            }
        }
        s.value
    }
}

struct SliderLoopState {
    last_activity: Instant,
    pending_bl_sync: Option<(i32, Instant, DeviceTarget)>,
    last_bl_mtk_target: Option<DeviceTarget>,
}

impl SliderLoopState {
    fn new(now: Instant) -> Self {
        Self {
            last_activity: now,
            pending_bl_sync: None,
            last_bl_mtk_target: None,
        }
    }

    fn run_task(
        &mut self,
        task: SliderQueue,
        task_abs_gen: u64,
        keep_warm: &AtomicBool,
        cached_bl: &BacklightCache,
        ops: &mut impl SliderBackend,
    ) {
        if task.stop_daemon {
            ops.clear_daemon();
            self.pending_bl_sync = None;
            self.last_bl_mtk_target = None;
            return;
        }

        // Drop any stale pending backlight sync immediately if its device target was superseded.
        if let Some((_, _, ref sync_target)) = self.pending_bl_sync {
            if !ops.is_target_current(sync_target) {
                self.pending_bl_sync = None;
                self.last_bl_mtk_target = None;
            }
        }

        let task_target = task.target.unwrap_or_default();

        if task.warm && ops.is_target_current(&task_target) {
            ops.warm_daemon(&task_target);
            self.last_activity = ops.now();
        }

        if let Some(op) = task.backlight_op {
            cached_bl.mark_in_flight();
            if ops.is_target_current(&task_target) {
                match op {
                    BacklightOp::Step(chain) => {
                        if !cached_bl.is_superseded(task_abs_gen) {
                            let fallback_cur = cached_bl
                                .load()
                                .or_else(|| ops.read_backlight_fallback(&task_target))
                                .unwrap_or(50);
                            if ops.is_target_current(&task_target) {
                                if let Some(next) = cached_bl
                                    .commit_worker_step(task_abs_gen, fallback_cur, chain)
                                {
                                    let used_mtk = ops.write_backlight(&task_target, next);
                                    self.last_bl_mtk_target =
                                        if used_mtk { Some(task_target.clone()) } else { None };
                                    if used_mtk
                                        && !cached_bl.is_superseded(task_abs_gen)
                                        && ops.is_target_current(&task_target)
                                    {
                                        self.pending_bl_sync = Some((
                                            next,
                                            ops.now()
                                                + Duration::from_millis(STEP_BL_SYNC_DELAY_MS),
                                            task_target.clone(),
                                        ));
                                    } else {
                                        self.pending_bl_sync = None;
                                    }
                                    self.last_activity = ops.now();
                                }
                            }
                        }
                    }
                    BacklightOp::Set {
                        value,
                        schedule_sync,
                    } => {
                        if !cached_bl.is_superseded(task_abs_gen) {
                            if !schedule_sync {
                                // Cancel any stale hotkey-scheduled sync so an older level cannot overwrite a live drag.
                                self.pending_bl_sync = None;
                            }
                            let used_mtk = ops.write_backlight(&task_target, value);
                            self.last_bl_mtk_target =
                                if used_mtk { Some(task_target.clone()) } else { None };
                            if schedule_sync {
                                if used_mtk
                                    && !cached_bl.is_superseded(task_abs_gen)
                                    && ops.is_target_current(&task_target)
                                {
                                    self.pending_bl_sync = Some((
                                        value,
                                        ops.now() + Duration::from_millis(STEP_BL_SYNC_DELAY_MS),
                                        task_target.clone(),
                                    ));
                                } else {
                                    self.pending_bl_sync = None;
                                }
                            }
                            self.last_activity = ops.now();
                        }
                    }
                }
            }
            cached_bl.finish_worker_op();
        }

        if let Some(v) = task.volume {
            if ops.is_target_current(&task_target) {
                ops.write_volume(&task_target, v);
                self.last_activity = ops.now();
            }
        }

        if let Some(v) = task.sync_backlight {
            self.pending_bl_sync = None;
            if self.last_bl_mtk_target.as_ref() == Some(&task_target)
                && !cached_bl.is_superseded(task_abs_gen)
                && ops.is_target_current(&task_target)
            {
                ops.sync_backlight(&task_target, v);
            }
            self.last_activity = ops.now();
        } else if let Some((v, at, sync_target)) = self.pending_bl_sync.clone() {
            if !ops.is_target_current(&sync_target) {
                self.pending_bl_sync = None;
                self.last_bl_mtk_target = None;
            } else if ops.now() >= at {
                self.pending_bl_sync = None;
                if !cached_bl.is_busy() && ops.is_target_current(&sync_target) {
                    ops.sync_backlight(&sync_target, v);
                    self.last_activity = ops.now();
                }
            }
        }

        // Idle auto-shutdown when flyout is hidden & not in TV takeover
        if !keep_warm.load(Ordering::Acquire)
            && self.pending_bl_sync.is_none()
            && ops.now().saturating_duration_since(self.last_activity)
                >= Duration::from_secs(DAEMON_IDLE_SECS)
        {
            ops.clear_daemon();
        }
    }
}

/// Encapsulates `MiTVDaemon.jar` process state, shadow kill handle (`daemon_child`),
/// rootless backoff caches, and the coalescing backlight/volume worker queue.
pub(super) struct DaemonSliderHub {
    device_epoch: AtomicU64,
    daemon: Mutex<Option<DaemonProc>>,
    daemon_child: Mutex<Option<Arc<Mutex<Option<Child>>>>>,
    daemon_alive: AtomicBool,
    daemon_backoff: Mutex<Option<(String, Instant)>>,
    mtk_tool_backoff: Mutex<Option<(String, Instant)>>,
    keep_warm: AtomicBool,
    daemon_fail_logged: AtomicBool,
    cached_bl: BacklightCache,
    queue: Mutex<SliderQueue>,
    cv: Condvar,
    worker_started: AtomicBool,
}

fn is_addr_backed_off(slot: &Mutex<Option<(String, Instant)>>, addr: &str, now: Instant) -> bool {
    if let Ok(g) = slot.lock() {
        if let Some((ref backed_addr, until)) = *g {
            return backed_addr.eq_ignore_ascii_case(addr.trim()) && now < until;
        }
    }
    false
}

fn record_addr_backoff(slot: &Mutex<Option<(String, Instant)>>, addr: &str, now: Instant) {
    if let Ok(mut g) = slot.lock() {
        *g = Some((
            addr.trim().to_string(),
            now + Duration::from_secs(DAEMON_FAIL_BACKOFF_SECS),
        ));
    }
}

fn clear_addr_backoff(slot: &Mutex<Option<(String, Instant)>>) {
    if let Ok(mut g) = slot.lock() {
        *g = None;
    }
}

impl DaemonSliderHub {
    pub(super) fn new() -> Self {
        Self {
            device_epoch: AtomicU64::new(1),
            daemon: Mutex::new(None),
            daemon_child: Mutex::new(None),
            daemon_alive: AtomicBool::new(false),
            daemon_backoff: Mutex::new(None),
            mtk_tool_backoff: Mutex::new(None),
            keep_warm: AtomicBool::new(false),
            daemon_fail_logged: AtomicBool::new(false),
            cached_bl: BacklightCache::new(),
            queue: Mutex::new(SliderQueue::default()),
            cv: Condvar::new(),
            worker_started: AtomicBool::new(false),
        }
    }

    pub(super) fn device_epoch(&self) -> u64 {
        self.device_epoch.load(Ordering::Acquire)
    }

    fn capture_target(&self, dev: &DeviceController) -> DeviceTarget {
        let addr = dev.tv_address().trim().to_string();
        let epoch = self.device_epoch.load(Ordering::Acquire);
        DeviceTarget { addr, epoch }
    }

    fn is_target_current(&self, dev: &DeviceController, target: &DeviceTarget) -> bool {
        !target.addr.trim().is_empty()
            && self.device_epoch.load(Ordering::Acquire) == target.epoch
            && dev
                .tv_address()
                .trim()
                .eq_ignore_ascii_case(target.addr.trim())
    }

    /// Synchronously invalidates old-device queued slider ops, pending syncs, and backlight cache
    /// when `TvAddress` changes (pure leaf locks, safe on UI thread).
    pub(super) fn on_device_changed(&self) {
        self.device_epoch.fetch_add(1, Ordering::AcqRel);
        self.cached_bl.clear_for_device_change();
        if let Ok(mut q) = self.queue.lock() {
            *q = SliderQueue {
                stop_daemon: true,
                ..Default::default()
            };
            self.cv.notify_one();
        } else {
            self.cv.notify_one();
        }
    }

    pub(super) fn begin_backlight_probe(&self) -> BacklightProbe {
        self.cached_bl.begin_probe()
    }

    pub(super) fn cache_backlight_if_fresh(&self, val: i32, probe: BacklightProbe) -> Option<i32> {
        self.cached_bl.store_probe_if_fresh(val, probe)
    }

    fn dequeue_locked(&self, q: &mut SliderQueue) -> (SliderQueue, u64) {
        let task = std::mem::take(q);
        let task_abs_gen = self.cached_bl.on_worker_dequeue(task.runs_backlight());
        (task, task_abs_gen)
    }

    fn is_backed_off(&self, addr: &str, now: Instant) -> bool {
        is_addr_backed_off(&self.daemon_backoff, addr, now)
    }

    fn record_unavailable(&self, addr: &str, now: Instant) {
        record_addr_backoff(&self.daemon_backoff, addr, now);
    }

    fn clear_backoff(&self) {
        clear_addr_backoff(&self.daemon_backoff);
    }

    fn is_mtk_tool_backed_off(&self, addr: &str, now: Instant) -> bool {
        is_addr_backed_off(&self.mtk_tool_backoff, addr, now)
    }

    fn record_mtk_tool_unavailable(&self, addr: &str, now: Instant) {
        record_addr_backoff(&self.mtk_tool_backoff, addr, now);
    }

    fn clear_mtk_tool_backoff(&self) {
        clear_addr_backoff(&self.mtk_tool_backoff);
    }

    fn clear_daemon_locked(&self, guard: &mut Option<DaemonProc>) {
        self.daemon_alive.store(false, Ordering::Release);
        if let Ok(mut ch) = self.daemon_child.lock() {
            *ch = None;
        }
        if let Some(d) = guard.take() {
            d.shutdown();
        }
    }

    pub(super) fn reset_and_stop(&self) {
        self.clear_backoff();
        self.clear_mtk_tool_backoff();
        self.daemon_fail_logged.store(false, Ordering::Relaxed);
        self.stop_daemon_now();
    }

    pub(super) fn stop_daemon_now(&self) {
        if let Ok(mut q) = self.queue.lock() {
            q.stop_daemon = true;
            q.warm = false;
        }
        self.cv.notify_one();
        // Never block the UI thread indefinitely if a background worker holds `self.daemon`
        // across a slow ADB pipe; kill the shared child handle directly to unblock any pending read.
        if let Ok(mut g) = self.daemon.try_lock() {
            self.clear_daemon_locked(&mut g);
        } else {
            self.daemon_alive.store(false, Ordering::Release);
            kill_shared_child(&self.daemon_child);
        }
    }

    fn ensure_worker(dev: &Arc<DeviceController>) {
        if dev.daemon_hub.worker_started.swap(true, Ordering::AcqRel) {
            return;
        }
        let worker_dev = Arc::clone(dev);
        std::thread::spawn(move || worker_dev.daemon_hub.slider_worker_loop(&worker_dev));
    }

    pub(super) fn set_keep_warm(dev: &Arc<DeviceController>, warm: bool) {
        let target = if warm {
            Self::ensure_worker(dev);
            Some(dev.daemon_hub.capture_target(dev))
        } else {
            None
        };
        // Always update `keep_warm` under `self.queue` lock before notifying `self.cv` so
        // `slider_worker_loop` can never observe `keep_warm == true` and then miss the wakeup.
        if let Ok(mut q) = dev.daemon_hub.queue.lock() {
            dev.daemon_hub.keep_warm.store(warm, Ordering::Release);
            if let Some(t) = target {
                q.bind_target(t);
                q.warm = true;
            }
            dev.daemon_hub.cv.notify_one();
        } else {
            dev.daemon_hub.keep_warm.store(warm, Ordering::Release);
            dev.daemon_hub.cv.notify_one();
        }
    }

    pub(super) fn queue_backlight(dev: &Arc<DeviceController>, val: i32, commit_sync: bool) {
        let v = val.clamp(MIN_BACKLIGHT, 100);
        Self::ensure_worker(dev);
        let target = dev.daemon_hub.capture_target(dev);
        if let Ok(mut q) = dev.daemon_hub.queue.lock() {
            q.bind_target(target);
            q.backlight_op = Some(BacklightOp::Set {
                value: v,
                schedule_sync: false,
            });
            q.sync_backlight = if commit_sync { Some(v) } else { None };
            dev.daemon_hub.cached_bl.record_user_set(v, true);
        } else {
            dev.daemon_hub.cached_bl.record_user_set(v, false);
        }
        dev.daemon_hub.cv.notify_one();
    }

    pub(super) fn queue_volume(dev: &Arc<DeviceController>, val: i32) {
        let v = val.clamp(0, 100);
        Self::ensure_worker(dev);
        let target = dev.daemon_hub.capture_target(dev);
        if let Ok(mut q) = dev.daemon_hub.queue.lock() {
            q.bind_target(target);
            q.volume = Some(v);
        }
        dev.daemon_hub.cv.notify_one();
    }

    pub(super) fn queue_step_backlight(dev: &Arc<DeviceController>, delta: i32) {
        if delta == 0 {
            return;
        }
        Self::ensure_worker(dev);
        let target = dev.daemon_hub.capture_target(dev);
        if let Ok(mut q) = dev.daemon_hub.queue.lock() {
            q.bind_target(target);
            let coalesced_set = match q.backlight_op {
                Some(BacklightOp::Set { value, .. }) => {
                    let next = (value + delta).clamp(MIN_BACKLIGHT, 100);
                    q.backlight_op = Some(BacklightOp::Set {
                        value: next,
                        schedule_sync: true,
                    });
                    Some(next)
                }
                Some(BacklightOp::Step(chain)) => {
                    q.backlight_op = Some(BacklightOp::Step(chain.then(delta)));
                    None
                }
                None => {
                    q.backlight_op = Some(BacklightOp::Step(StepChain::single(delta)));
                    None
                }
            };
            q.sync_backlight = None;
            dev.daemon_hub
                .cached_bl
                .record_user_step(coalesced_set, q.backlight_op.is_some());
        } else {
            dev.daemon_hub.cached_bl.record_user_step(None, false);
        }
        dev.daemon_hub.cv.notify_one();
    }

    /// Prefer an existing daemon. On AOSP use a bounded G/Q session even on cold
    /// refresh, since MtkDirectTool can hang. Never leave a new idle child behind.
    pub(super) fn query_slider_status(
        &self,
        dev: &DeviceController,
        addr: &str,
        epoch: u64,
        probe: BacklightProbe,
        mode: SuMode,
    ) -> WarmStatus {
        if self.device_epoch.load(Ordering::Acquire) != epoch {
            return WarmStatus::default();
        }
        let raw = if let Ok(mut g) = self.daemon.lock() {
            let cold = mode == SuMode::Aosp && !g.as_ref().is_some_and(DaemonProc::is_running);
            if cold {
                let target = DeviceTarget {
                    addr: addr.trim().to_string(),
                    epoch,
                };
                if !self.start_daemon_locked(dev, &target, &mut g) {
                    return WarmStatus::default();
                }
            }
            let result = if let Some(ref mut d) = *g {
                if self.device_epoch.load(Ordering::Acquire) != epoch
                    || !d.addr.eq_ignore_ascii_case(addr.trim())
                {
                    // Stale/different-device probe must skip without disturbing the current TV's daemon.
                    None
                } else if let Some(resp) = d.send_cmd("G") {
                    Some(parse_daemon_get_reply(&resp))
                } else {
                    self.clear_daemon_locked(&mut g);
                    None
                }
            } else {
                None
            };
            if cold && !self.keep_warm.load(Ordering::Acquire) {
                self.clear_daemon_locked(&mut g);
            }
            result
        } else {
            None
        };
        if self.device_epoch.load(Ordering::Acquire) != epoch {
            return WarmStatus::default();
        }
        match raw {
            Some((bl_raw, vol)) => {
                let backlight = bl_raw.and_then(|b| self.cached_bl.store_probe_if_fresh(b, probe));
                WarmStatus {
                    backlight,
                    volume: vol,
                    got_raw_bl: bl_raw.is_some(),
                }
            }
            None => WarmStatus::default(),
        }
    }

    fn start_daemon_locked(
        &self,
        dev: &DeviceController,
        target: &DeviceTarget,
        guard: &mut Option<DaemonProc>,
    ) -> bool {
        // Lock order preserved: `self.daemon` -> `cfg.lock()` via `is_target_current()`.
        if !self.is_target_current(dev, target) {
            return false;
        }
        let addr = target.addr.trim();
        if let Some(ref d) = *guard {
            if d.is_running() && d.addr.eq_ignore_ascii_case(addr) {
                return true;
            }
        }
        // Always clear `daemon_alive` when dropping an exited/other-device child so the idle timer never spins.
        self.clear_daemon_locked(guard);
        let adb_path = dev.adb_path();
        if !adb_path.exists() {
            return false;
        }
        if self.is_backed_off(addr, Instant::now()) {
            return false;
        }
        let mode = dev.su_mode(addr, target.epoch);
        let Some(launch) = mode.daemon_launch() else {
            return false;
        };
        if dev.transport.query_state(addr, 600) != DeviceState::Device {
            return false;
        }
        dev.ensure_jars_deployed();
        if !self.is_target_current(dev, target) {
            return false;
        }
        let mut child = match Command::new(adb_path)
            .args(["-s", addr, "shell", &launch])
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .creation_flags(CREATE_NO_WINDOW)
            .spawn()
        {
            Ok(c) => c,
            Err(_) => return false,
        };

        let Some(stdin) = child.stdin.take() else {
            let _ = child.kill();
            let _ = child.wait();
            return false;
        };
        let Some(stdout_raw) = child.stdout.take() else {
            let _ = child.kill();
            let _ = child.wait();
            return false;
        };
        let stderr_raw = child.stderr.take();

        let (tx, rx) = mpsc::channel::<String>();
        std::thread::spawn(move || {
            let mut reader = BufReader::new(stdout_raw);
            let mut line = String::new();
            loop {
                line.clear();
                match reader.read_line(&mut line) {
                    Ok(0) | Err(_) => break,
                    Ok(_) => {
                        if tx.send(line.clone()).is_err() {
                            break;
                        }
                    }
                }
            }
        });

        let err_buf = Arc::new(Mutex::new(Vec::<u8>::new()));
        let (err_done_tx, err_done_rx) = mpsc::channel::<()>();
        if let Some(mut stderr_pipe) = stderr_raw {
            let err_buf_t = Arc::clone(&err_buf);
            std::thread::spawn(move || {
                let mut chunk = [0u8; 256];
                loop {
                    match stderr_pipe.read(&mut chunk) {
                        Ok(0) | Err(_) => break,
                        Ok(n) => {
                            if let Ok(mut buf) = err_buf_t.lock() {
                                if buf.len() < 512 {
                                    let take = (512 - buf.len()).min(n);
                                    buf.extend_from_slice(&chunk[..take]);
                                }
                            }
                        }
                    }
                }
                let _ = err_done_tx.send(());
            });
        } else {
            drop(err_done_tx);
        }

        let child_arc = Arc::new(Mutex::new(Some(child)));
        if let Ok(mut ch) = self.daemon_child.lock() {
            *ch = Some(Arc::clone(&child_arc));
        }

        let ready_line = rx
            .recv_timeout(Duration::from_millis(DAEMON_READY_TIMEOUT_MS))
            .unwrap_or_else(|err| match err {
                mpsc::RecvTimeoutError::Timeout => "<timeout>".into(),
                mpsc::RecvTimeoutError::Disconnected => "<eof>".into(),
            });
        if ready_line.trim() == "READY" {
            if !self.is_target_current(dev, target) {
                drop(stdin);
                kill_shared_child(&self.daemon_child);
                return false;
            }
            self.clear_backoff();
            diag_log!("ADB", "MiTVDaemon READY su={:?}", mode);
            self.daemon_fail_logged.store(false, Ordering::Relaxed);
            *guard = Some(DaemonProc {
                addr: addr.to_string(),
                child: child_arc,
                stdin,
                lines_rx: rx,
            });
            self.daemon_alive.store(true, Ordering::Release);
            true
        } else {
            drop(stdin);
            kill_shared_child(&self.daemon_child);
            let _ = err_done_rx.recv_timeout(Duration::from_millis(80));
            let err_snip = err_buf
                .lock()
                .map(|b| sanitize_log_snippet(&b))
                .unwrap_or_default();
            if self.is_target_current(dev, target) {
                // Negative-cache daemon unavailability for this device address so rootless sliders
                // never re-spawn `su 1000` / wait READY timeout on every 35ms tick.
                self.record_unavailable(addr, Instant::now());
                if !self.daemon_fail_logged.swap(true, Ordering::Relaxed) {
                    diag_log!(
                        "ADB",
                        "MiTVDaemon unavailable su={:?}, backing off {}s; first_line='{}' stderr='{}'",
                        mode,
                        DAEMON_FAIL_BACKOFF_SECS,
                        ready_line.trim(),
                        err_snip
                    );
                }
            }
            false
        }
    }

    fn daemon_cmd_for(
        &self,
        dev: &DeviceController,
        target: &DeviceTarget,
        cmd: &str,
    ) -> Option<String> {
        if !self.is_target_current(dev, target) {
            return None;
        }
        let mut guard = self.daemon.lock().ok()?;
        if !self.start_daemon_locked(dev, target, &mut guard) {
            return None;
        }
        if let Some(ref mut d) = *guard {
            if let Some(resp) = d.send_cmd(cmd) {
                return Some(resp);
            }
        }
        // Retry once after restarting dead/timed-out pipe if target is still current
        self.clear_daemon_locked(&mut guard);
        if self.start_daemon_locked(dev, target, &mut guard) {
            if let Some(ref mut d) = *guard {
                if let Some(resp) = d.send_cmd(cmd) {
                    return Some(resp);
                }
            }
            self.clear_daemon_locked(&mut guard);
        }
        None
    }

    /// Writes hardware backlight (1..=100) for `target`. Returns `true` if written via TV-side MTK
    /// register (requiring delayed system PQ settings sync), `false` if handled rootlessly via DDC/CI or failed.
    fn write_backlight_fast(&self, dev: &DeviceController, target: &DeviceTarget, v: i32) -> bool {
        self.write_backlight_fast_with_ddc(dev, target, v, crate::ddc::set_brightness)
    }

    fn write_backlight_fast_with_ddc(
        &self,
        dev: &DeviceController,
        target: &DeviceTarget,
        v: i32,
        try_ddc: impl FnOnce(&str, i32) -> bool,
    ) -> bool {
        let v = v.clamp(MIN_BACKLIGHT, 100);
        if !self.is_target_current(dev, target) {
            return false;
        }
        if let Some(resp) = self.daemon_cmd_for(dev, target, &format!("B {}", v)) {
            if resp.starts_with("OK") {
                return true;
            }
        }
        if !self.is_target_current(dev, target) {
            return false;
        }
        // Rootless DDC/CI path (instant hardware brightness on DP/HDMI without Root!)
        let hint = dev.tv_monitor_hint();
        if try_ddc(&hint, v) {
            return false;
        }
        // Fallback if MiTVDaemon & DDC/CI both unavailable (rooted MTK direct tool).
        // Strictly bound to `target` (never re-reading live `tv_address()`), using its own
        // address-scoped backoff so MiTVDaemon init failure never blocks MtkDirectTool.
        let addr = target.addr.trim();
        if self.is_target_current(dev, target)
            && !self.is_mtk_tool_backed_off(addr, Instant::now())
            && dev.su_mode(addr, target.epoch) == SuMode::Legacy
            && dev.test_connect(addr)
            && self.is_target_current(dev, target)
        {
            let cmd = format!(
                "su 1000 -c 'CLASSPATH=/data/local/tmp/MtkDirectTool.jar /system/bin/app_process /data/local/tmp MtkDirectTool set g_disp__disp_back_light {} 3' >/dev/null 2>&1",
                v
            );
            let (rc, _, _) = dev.shell_at(addr, &cmd, 3000);
            if rc == 0 {
                self.clear_mtk_tool_backoff();
                return true;
            }
            if self.is_target_current(dev, target) {
                self.record_mtk_tool_unavailable(addr, Instant::now());
            }
        }
        false
    }

    fn write_volume_fast(&self, dev: &DeviceController, target: &DeviceTarget, v: i32) {
        if !self.is_target_current(dev, target) {
            return;
        }
        if let Some(resp) = self.daemon_cmd_for(dev, target, &format!("V {}", v)) {
            if resp.starts_with("OK") {
                return;
            }
        }
        if !self.is_target_current(dev, target) {
            return;
        }
        // Fast rootless Binder fallback (~68ms, works without Root!), strictly bound to `target`.
        let addr = target.addr.trim();
        let cmd = format!(
            "cmd media_session volume --stream 3 --set {} --show",
            v
        );
        let (mut code, mut out, mut err) = dev.shell_at(addr, &cmd, 2000);
        if code != 0
            && self.is_target_current(dev, target)
            && dev.test_connect(addr)
            && self.is_target_current(dev, target)
        {
            (code, out, err) = dev.shell_at(addr, &cmd, 2500);
        }
        if code != 0 && self.is_target_current(dev, target) {
            diag_log!(
                "ADB",
                "volume fallback failed v={} rc={} out='{}' err='{}'",
                v,
                code,
                sanitize_log_snippet(out.as_bytes()),
                sanitize_log_snippet(err.as_bytes()),
            );
        }
    }

    fn sync_backlight_settings(&self, dev: &DeviceController, target: &DeviceTarget, v: i32) {
        if !self.is_target_current(dev, target) {
            return;
        }
        let cmd = format!(
            "am broadcast -a com.xiaomi.mitv.action.PIC_MODE_CHANGED --ei picmode 7 >/dev/null 2>&1; \
             settings put global picture_backlight {0}; settings put global xiaomi_picture_backlight {0}",
            v
        );
        let _ = dev.shell_at(target.addr.trim(), &cmd, 3000);
    }

    fn slider_worker_loop(&self, dev: &DeviceController) {
        struct LiveSliderBackend<'a> {
            hub: &'a DaemonSliderHub,
            dev: &'a DeviceController,
        }

        impl SliderBackend for LiveSliderBackend<'_> {
            fn is_target_current(&self, target: &DeviceTarget) -> bool {
                self.hub.is_target_current(self.dev, target)
            }

            fn clear_daemon(&mut self) {
                if let Ok(mut g) = self.hub.daemon.lock() {
                    self.hub.clear_daemon_locked(&mut g);
                }
            }

            fn warm_daemon(&mut self, target: &DeviceTarget) {
                if !self.hub.is_target_current(self.dev, target) {
                    return;
                }
                if let Ok(mut g) = self.hub.daemon.lock() {
                    if g.is_none() {
                        let _ = self.hub.start_daemon_locked(self.dev, target, &mut g);
                    }
                }
            }

            fn read_backlight_fallback(&mut self, target: &DeviceTarget) -> Option<i32> {
                if !self.hub.is_target_current(self.dev, target) {
                    return None;
                }
                if let Some(resp) = self.hub.daemon_cmd_for(self.dev, target, "G") {
                    if let (Some(bl), _) = parse_daemon_get_reply(&resp) {
                        return Some(bl);
                    }
                }
                if !self.hub.is_target_current(self.dev, target) {
                    return None;
                }
                let hint = self.dev.tv_monitor_hint();
                crate::ddc::get_brightness(&hint)
            }

            fn write_backlight(&mut self, target: &DeviceTarget, val: i32) -> bool {
                self.hub.write_backlight_fast(self.dev, target, val)
            }

            fn write_volume(&mut self, target: &DeviceTarget, val: i32) {
                self.hub.write_volume_fast(self.dev, target, val);
            }

            fn sync_backlight(&mut self, target: &DeviceTarget, val: i32) {
                self.hub.sync_backlight_settings(self.dev, target, val);
            }
        }

        let mut state = SliderLoopState::new(Instant::now());
        let mut backend = LiveSliderBackend { hub: self, dev };

        loop {
            let (task, task_abs_gen) = {
                let mut q = match self.queue.lock() {
                    Ok(g) => g,
                    Err(_) => return,
                };
                if !q.has_work() {
                    let wait_dur = compute_slider_idle_wait(
                        state.pending_bl_sync.as_ref().map(|(_, at, _)| *at),
                        self.daemon_alive.load(Ordering::Acquire),
                        self.keep_warm.load(Ordering::Acquire),
                        state.last_activity,
                    );
                    let (guard_after, _) = match self.cv.wait_timeout(q, wait_dur) {
                        Ok(r) => r,
                        Err(_) => return,
                    };
                    q = guard_after;
                }
                self.dequeue_locked(&mut q)
            };

            state.run_task(task, task_abs_gen, &self.keep_warm, &self.cached_bl, &mut backend);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::adb::tests::make_test_controller;
    use crate::adb::transport::FakeAdbTransport;

    struct FakeSliderBackend {
        now: Instant,
        current_target: Option<DeviceTarget>,
        write_bl_latency: Duration,
        mtk_mode: bool,
        fallback_bl: Option<i32>,
        fallback_reads: usize,
        writes_bl: Vec<i32>,
        writes_vol: Vec<i32>,
        syncs_bl: Vec<i32>,
        warm_calls: usize,
        clear_calls: usize,
        on_fallback_read: Option<Box<dyn FnMut()>>,
        on_write_bl: Option<Box<dyn FnMut(i32)>>,
    }

    impl FakeSliderBackend {
        fn new(now: Instant, mtk_mode: bool, fallback_bl: Option<i32>) -> Self {
            Self {
                now,
                current_target: None,
                write_bl_latency: Duration::ZERO,
                mtk_mode,
                fallback_bl,
                fallback_reads: 0,
                writes_bl: Vec::new(),
                writes_vol: Vec::new(),
                syncs_bl: Vec::new(),
                warm_calls: 0,
                clear_calls: 0,
                on_fallback_read: None,
                on_write_bl: None,
            }
        }
    }

    impl SliderBackend for FakeSliderBackend {
        fn now(&self) -> Instant {
            self.now
        }
        fn is_target_current(&self, target: &DeviceTarget) -> bool {
            self.current_target
                .as_ref()
                .is_none_or(|cur| cur == target)
        }
        fn clear_daemon(&mut self) {
            self.clear_calls += 1;
        }
        fn warm_daemon(&mut self, _target: &DeviceTarget) {
            self.warm_calls += 1;
        }
        fn read_backlight_fallback(&mut self, _target: &DeviceTarget) -> Option<i32> {
            self.fallback_reads += 1;
            if let Some(cb) = self.on_fallback_read.as_mut() {
                cb();
            }
            self.fallback_bl
        }
        fn write_backlight(&mut self, _target: &DeviceTarget, val: i32) -> bool {
            if let Some(cb) = self.on_write_bl.as_mut() {
                cb(val);
            }
            self.writes_bl.push(val);
            self.now += self.write_bl_latency;
            self.mtk_mode
        }
        fn write_volume(&mut self, _target: &DeviceTarget, val: i32) {
            self.writes_vol.push(val);
        }
        fn sync_backlight(&mut self, _target: &DeviceTarget, val: i32) {
            self.syncs_bl.push(val);
        }
    }

    #[test]
    fn clearing_dead_daemon_resets_daemon_alive_and_prevents_1ms_idle_spin() {
        let fake = Arc::new(FakeAdbTransport::new(vec![], vec![], vec![]));
        let dev = make_test_controller(fake);
        dev.daemon_hub.daemon_alive.store(true, Ordering::Release);
        {
            let mut g = dev.daemon_hub.daemon.lock().unwrap();
            dev.daemon_hub.clear_daemon_locked(&mut g);
        }
        assert!(!dev.daemon_hub.daemon_alive.load(Ordering::Acquire));
        let old = Instant::now() - Duration::from_secs(DAEMON_IDLE_SECS + 10);
        assert_eq!(
            compute_slider_idle_wait(
                None,
                dev.daemon_hub.daemon_alive.load(Ordering::Acquire),
                false,
                old
            ),
            Duration::from_secs(60)
        );
        assert_eq!(parse_daemon_get_reply("G 45 80"), (Some(45), Some(80)));
        assert_eq!(parse_daemon_get_reply("G -1 120"), (None, None));
    }

    #[test]
    fn daemon_backoff_is_scoped_by_address_and_clears_on_reset() {
        let fake = Arc::new(FakeAdbTransport::new(vec![], vec![], vec![]));
        let dev = make_test_controller(fake);
        let now = Instant::now();
        assert!(!dev.daemon_hub.is_backed_off("192.168.1.200:5555", now));

        dev.daemon_hub
            .record_unavailable("192.168.1.200:5555", now);
        assert!(dev
            .daemon_hub
            .is_backed_off("192.168.1.200:5555", now + Duration::from_secs(10)));
        // Different TV address is NOT blocked by the old address's negative cache
        assert!(!dev
            .daemon_hub
            .is_backed_off("192.168.1.201:5555", now + Duration::from_secs(10)));
        // Expired backoff allows retry
        assert!(!dev.daemon_hub.is_backed_off(
            "192.168.1.200:5555",
            now + Duration::from_secs(DAEMON_FAIL_BACKOFF_SECS + 1)
        ));

        dev.reset_stale_connections();
        assert!(!dev
            .daemon_hub
            .is_backed_off("192.168.1.200:5555", now + Duration::from_secs(1)));
    }

    #[test]
    fn sanitize_log_snippet_collapses_newlines_and_caps_length() {
        assert_eq!(
            sanitize_log_snippet(b"su: failed to exec -c:\r\n  Permission\tdenied\0\n"),
            "su: failed to exec -c: Permission denied"
        );
        let long = "x".repeat(300);
        assert_eq!(sanitize_log_snippet(long.as_bytes()).len(), 200);
    }

    #[test]
    fn rootless_sliders_keep_ddc_and_media_session_without_repeated_su() {
        let fake = Arc::new(FakeAdbTransport::new(
            vec![],
            vec![],
            vec![(127, "", "su: not found"), (0, "", "")],
        ));
        let dev = make_test_controller(Arc::clone(&fake));
        let hub = &dev.daemon_hub;
        let target = hub.capture_target(&dev);
        for _ in 0..2 {
            assert_eq!(dev.su_mode(&target.addr, target.epoch), SuMode::Unavailable);
        }
        let mut written = None;
        assert!(!hub.write_backlight_fast_with_ddc(&dev, &target, 51, |_, v| {
            written = Some(v);
            true
        }));
        assert_eq!(written, Some(51));
        hub.write_volume_fast(&dev, &target, 17);
        let cmds = fake.shell_cmds.lock().unwrap();
        assert_eq!(cmds.len(), 2);
        assert!(cmds[1].contains("cmd media_session volume --stream 3 --set 17"));
    }

    #[test]
    fn aosp_failed_daemon_never_starts_standalone_mtk_writer() {
        let fake = Arc::new(FakeAdbTransport::new(
            vec![DeviceState::Device],
            vec![],
            vec![
                (1, "", "su: failed to exec -c: Permission denied"),
                (0, "uid=1000(system) gid=1000(system)", ""),
            ],
        ));
        let dev = make_test_controller(Arc::clone(&fake));
        let target = dev.daemon_hub.capture_target(&dev);
        dev.daemon_hub.record_unavailable(&target.addr, Instant::now());
        for v in [20, 21] {
            assert!(!dev.daemon_hub.write_backlight_fast_with_ddc(&dev, &target, v, |_, _| false));
        }
        let cmds = fake.shell_cmds.lock().unwrap();
        assert!(!cmds.iter().any(|cmd| cmd.contains("MtkDirectTool set")));
        assert_eq!(cmds.len(), 2);
    }

    #[test]
    fn legacy_mtk_tool_backoff_is_independent_of_daemon_backoff() {
        let now = Instant::now();
        // 1. Daemon startup failure triggers daemon_backoff, yet MtkDirectTool write still succeeds.
        let fake_ok = Arc::new(FakeAdbTransport::new(
            vec![DeviceState::Device],
            vec![],
            vec![(0, "uid=1000(system)", ""), (0, "", "")],
        ));
        let dev_ok = make_test_controller(Arc::clone(&fake_ok));
        dev_ok
            .daemon_hub
            .record_unavailable("192.168.1.200:5555", now);
        assert!(dev_ok
            .daemon_hub
            .is_backed_off("192.168.1.200:5555", now + Duration::from_secs(1)));
        let target_ok = dev_ok.daemon_hub.capture_target(&dev_ok);
        assert!(dev_ok
            .daemon_hub
            .write_backlight_fast_with_ddc(&dev_ok, &target_ok, 45, |_, _| false));
        let cmds = fake_ok.shell_cmds.lock().unwrap();
        assert_eq!(cmds.len(), 2);
        assert_eq!(cmds[0], "su 1000 -c 'id'");
        assert!(cmds[1].contains("MtkDirectTool set g_disp__disp_back_light 45 3"));

        // 2. A legacy TV with a broken tool still backs off independently of the daemon.
        let fake_fail = Arc::new(FakeAdbTransport::new(
            vec![DeviceState::Device, DeviceState::Device],
            vec![],
            vec![(0, "uid=1000(system)", ""), (1, "", "MTK unavailable")],
        ));
        let dev_fail = make_test_controller(Arc::clone(&fake_fail));
        dev_fail
            .daemon_hub
            .record_unavailable("192.168.1.200:5555", now);
        let target_fail = dev_fail.daemon_hub.capture_target(&dev_fail);
        assert!(!dev_fail
            .daemon_hub
            .write_backlight_fast_with_ddc(&dev_fail, &target_fail, 45, |_, _| false));
        assert!(!dev_fail
            .daemon_hub
            .write_backlight_fast_with_ddc(&dev_fail, &target_fail, 50, |_, _| false));
        assert_eq!(fake_fail.shell_cmds.lock().unwrap().len(), 2);

        dev_fail.reset_stale_connections();
        assert!(!dev_fail
            .daemon_hub
            .is_mtk_tool_backed_off("192.168.1.200:5555", now + Duration::from_secs(1)));
    }

    #[test]
    fn address_change_blocks_pending_sync_inflight_fallback_and_stale_warm_probe_side_effects() {
        // 1. Scheduled pending_bl_sync for TV A must NOT fire after switching to TV B.
        let t0 = Instant::now();
        let cached_bl = BacklightCache::new();
        let keep_warm = AtomicBool::new(false);
        let mut state = SliderLoopState::new(t0);
        let target_a = DeviceTarget {
            addr: "192.168.1.100:5555".to_string(),
            epoch: 1,
        };
        let target_b = DeviceTarget {
            addr: "192.168.1.200:5555".to_string(),
            epoch: 2,
        };
        let mut ops = FakeSliderBackend::new(t0, true, Some(40));
        ops.current_target = Some(target_a.clone());

        cached_bl.record_user_step(None, true);
        let gen1 = cached_bl.on_worker_dequeue(true);
        state.run_task(
            SliderQueue {
                target: Some(target_a.clone()),
                backlight_op: Some(BacklightOp::Step(StepChain::single(10))),
                ..Default::default()
            },
            gen1,
            &keep_warm,
            &cached_bl,
            &mut ops,
        );
        assert!(state.pending_bl_sync.is_some());

        // Switch active TV to B before the 450ms sync deadline elapses.
        ops.current_target = Some(target_b);
        ops.now = t0 + Duration::from_millis(STEP_BL_SYNC_DELAY_MS + 10);
        state.run_task(
            SliderQueue::default(),
            cached_bl.abs_gen(),
            &keep_warm,
            &cached_bl,
            &mut ops,
        );
        assert!(ops.syncs_bl.is_empty());
        assert_eq!(state.pending_bl_sync, None);

        // 2. In-flight backlight write for TV A entering MtkDirectTool fallback after switching
        //    to TV B must NEVER re-read TV B's address or send commands to TV B.
        let fake = Arc::new(FakeAdbTransport::new(
            vec![DeviceState::Device],
            vec![],
            vec![(0, "", "")],
        ));
        let dev = Arc::new(make_test_controller(Arc::clone(&fake)));
        let stale_target_a = dev.daemon_hub.capture_target(&dev);
        let dev_cb = Arc::clone(&dev);
        let wrote = dev.daemon_hub.write_backlight_fast_with_ddc(
            &dev,
            &stale_target_a,
            75,
            move |_, _| {
                // Simulate user switching TvAddress to TV B mid-operation
                {
                    let mut cfg = dev_cb.cfg.lock().unwrap();
                    cfg.tv_address = "192.168.1.201:5555".to_string();
                }
                dev_cb.on_address_changed();
                false
            },
        );
        assert!(!wrote);
        assert!(fake.shell_cmds.lock().unwrap().is_empty());

        // 3. Stale read-only warm probe for old TV A must skip without shutting down TV B's daemon.
        let mut sleeper = Command::new("powershell.exe")
            .args([
                "-NoProfile",
                "-NonInteractive",
                "-Command",
                "Start-Sleep -Seconds 5",
            ])
            .stdin(Stdio::piped())
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .creation_flags(CREATE_NO_WINDOW)
            .spawn()
            .expect("spawn dummy daemon child");
        let stdin = sleeper.stdin.take().unwrap();
        let (_tx, rx) = mpsc::channel();
        let current_epoch = dev.daemon_hub.device_epoch();
        {
            let mut g = dev.daemon_hub.daemon.lock().unwrap();
            *g = Some(DaemonProc {
                addr: "192.168.1.201:5555".to_string(),
                child: Arc::new(Mutex::new(Some(sleeper))),
                stdin,
                lines_rx: rx,
            });
            dev.daemon_hub.daemon_alive.store(true, Ordering::Release);
        }
        let probe = dev.daemon_hub.begin_backlight_probe();
        // Old epoch / mismatched addr probe must leave TV B's daemon intact
        assert_eq!(
            dev.daemon_hub
                .query_slider_status(&dev, "192.168.1.200:5555", stale_target_a.epoch, probe, SuMode::Aosp),
            WarmStatus::default()
        );
        assert_eq!(
            dev.daemon_hub
                .query_slider_status(&dev, "192.168.1.200:5555", current_epoch, probe, SuMode::Aosp),
            WarmStatus::default()
        );
        assert!(dev.daemon_hub.daemon.lock().unwrap().is_some());
        assert!(dev.daemon_hub.daemon_alive.load(Ordering::Acquire));
        // Clean up dummy sleeper child
        dev.daemon_hub.stop_daemon_now();
    }

    #[test]
    fn set_keep_warm_false_synchronizes_with_queue_lock_before_notifying_cv() {
        let fake = Arc::new(FakeAdbTransport::new(vec![], vec![], vec![]));
        let dev = Arc::new(make_test_controller(fake));
        // Prevent the real worker thread from starting; drive the queue/cv protocol directly.
        dev.daemon_hub.worker_started.store(true, Ordering::Release);
        DaemonSliderHub::set_keep_warm(&dev, true);
        assert!(dev.daemon_hub.keep_warm.load(Ordering::Acquire));

        let q = dev.daemon_hub.queue.lock().unwrap();
        // While the waiter holds `queue.lock()`, `set_keep_warm(false)` must wait to acquire the
        // lock before flipping `keep_warm` and calling `cv.notify_one()`, preventing lost wakeups.
        let dev_bg = Arc::clone(&dev);
        let t = std::thread::spawn(move || {
            DaemonSliderHub::set_keep_warm(&dev_bg, false);
        });
        std::thread::sleep(Duration::from_millis(25));
        assert!(dev.daemon_hub.keep_warm.load(Ordering::Acquire));

        let (q_after, wait_res) = dev
            .daemon_hub
            .cv
            .wait_timeout(q, Duration::from_secs(2))
            .unwrap();
        assert!(!wait_res.timed_out());
        assert!(!dev.daemon_hub.keep_warm.load(Ordering::Acquire));
        drop(q_after);
        t.join().unwrap();
    }

    #[test]
    fn slider_queue_coalesces_steps_drag_and_volume_and_clamps_bounds() {
        let fake = Arc::new(FakeAdbTransport::new(vec![], vec![], vec![]));
        let dev = Arc::new(make_test_controller(fake));
        // Prevent worker thread from draining queue while asserting coalescing semantics.
        dev.daemon_hub.worker_started.store(true, Ordering::Release);

        // 1. Drag followed by relative steps folds in exact user order: 42 + 5 + 5 - 3 = 49.
        dev.queue_backlight(0, false);
        dev.queue_backlight(150, false);
        dev.queue_backlight(42, true);
        dev.queue_volume(-10);
        dev.queue_volume(130);
        dev.queue_volume(67);
        dev.queue_step_backlight(5);
        dev.queue_step_backlight(5);
        dev.queue_step_backlight(-3);

        let (q, _) = dev
            .daemon_hub
            .dequeue_locked(&mut dev.daemon_hub.queue.lock().unwrap());
        dev.daemon_hub.cached_bl.finish_worker_op();
        assert_eq!(
            q.backlight_op,
            Some(BacklightOp::Set {
                value: 49,
                schedule_sync: true,
            })
        );
        assert_eq!(q.sync_backlight, None);
        assert_eq!(q.volume, Some(67));
        assert_eq!(dev.daemon_hub.cached_bl.load(), Some(49));

        // 2. Relative steps followed by explicit drag: drag supersedes steps cleanly.
        dev.queue_step_backlight(5);
        dev.queue_step_backlight(5);
        dev.queue_backlight(35, true);
        let (q_drag, _) = dev
            .daemon_hub
            .dequeue_locked(&mut dev.daemon_hub.queue.lock().unwrap());
        dev.daemon_hub.cached_bl.finish_worker_op();
        assert_eq!(
            q_drag.backlight_op,
            Some(BacklightOp::Set {
                value: 35,
                schedule_sync: false,
            })
        );
        assert_eq!(q_drag.sync_backlight, Some(35));
        assert_eq!(dev.daemon_hub.cached_bl.load(), Some(35));

        // 3. Pure consecutive steps compose with exact boundary clamping (even when deltas sum to 0).
        dev.queue_step_backlight(5);
        dev.queue_step_backlight(5);
        dev.queue_step_backlight(-3);
        let (q_step, _) = dev
            .daemon_hub
            .dequeue_locked(&mut dev.daemon_hub.queue.lock().unwrap());
        dev.daemon_hub.cached_bl.finish_worker_op();
        assert_eq!(
            q_step.backlight_op,
            Some(BacklightOp::Step(
                StepChain::single(5).then(5).then(-3)
            ))
        );

        dev.queue_step_backlight(5);
        dev.queue_step_backlight(-5);
        assert!(dev.daemon_hub.cached_bl.is_busy());
        let (q_bounce, _) = dev
            .daemon_hub
            .dequeue_locked(&mut dev.daemon_hub.queue.lock().unwrap());
        dev.daemon_hub.cached_bl.finish_worker_op();
        assert_eq!(
            q_bounce.backlight_op,
            Some(BacklightOp::Step(StepChain::single(5).then(-5)))
        );
        assert!(!dev.daemon_hub.cached_bl.is_busy());
        assert!(dev.daemon_hub.begin_backlight_probe().idle_epoch.is_some());

        // 4. MIN_BACKLIGHT floor applies on 0%, and Set + Step clamps per folded step.
        dev.queue_backlight(0, false);
        let (q2, _) = dev
            .daemon_hub
            .dequeue_locked(&mut dev.daemon_hub.queue.lock().unwrap());
        dev.daemon_hub.cached_bl.finish_worker_op();
        assert_eq!(
            q2.backlight_op,
            Some(BacklightOp::Set {
                value: MIN_BACKLIGHT,
                schedule_sync: false,
            })
        );
        assert_eq!(q2.sync_backlight, None);

        dev.queue_backlight(100, false);
        dev.queue_step_backlight(5);
        dev.queue_step_backlight(-5);
        let (q3, _) = dev
            .daemon_hub
            .dequeue_locked(&mut dev.daemon_hub.queue.lock().unwrap());
        dev.daemon_hub.cached_bl.finish_worker_op();
        assert_eq!(
            q3.backlight_op,
            Some(BacklightOp::Set {
                value: 95,
                schedule_sync: true,
            })
        );
    }

    #[test]
    fn slider_loop_pending_bl_sync_schedules_cancels_on_drag_and_fires_on_deadline() {
        let t0 = Instant::now();
        let cached_bl = BacklightCache::new();
        let keep_warm = AtomicBool::new(false);
        let mut state = SliderLoopState::new(t0);
        let mut ops = FakeSliderBackend::new(t0, true, Some(40));
        // Simulate a slow 600ms cold-start write: debounce deadline MUST still be measured
        // from post-write completion (t0 + 600ms + 450ms), never expiring during the write itself.
        ops.write_bl_latency = Duration::from_millis(600);

        // 1. Hotkey step (+15 from fallback 40 -> 55) via MTK schedules pending_bl_sync at +450ms post-write.
        cached_bl.record_user_step(None, true);
        let gen1 = cached_bl.on_worker_dequeue(true);
        state.run_task(
            SliderQueue {
                backlight_op: Some(BacklightOp::Step(StepChain::single(15))),
                ..Default::default()
            },
            gen1,
            &keep_warm,
            &cached_bl,
            &mut ops,
        );
        let t_after_write = t0 + Duration::from_millis(600);
        assert_eq!(cached_bl.load(), Some(55));
        assert_eq!(ops.writes_bl, vec![55]);
        assert!(ops.syncs_bl.is_empty());
        assert_eq!(
            state.pending_bl_sync.as_ref().map(|(v, at, _)| (*v, *at)),
            Some((
                55,
                t_after_write + Duration::from_millis(STEP_BL_SYNC_DELAY_MS)
            ))
        );
        ops.write_bl_latency = Duration::ZERO;

        // 2. Wakeup before deadline does NOT sync yet and does NOT idle-shutdown daemon.
        ops.now = t_after_write + Duration::from_millis(200);
        state.run_task(
            SliderQueue::default(),
            cached_bl.abs_gen(),
            &keep_warm,
            &cached_bl,
            &mut ops,
        );
        assert!(ops.syncs_bl.is_empty());
        assert_eq!(ops.clear_calls, 0);

        // 3. Wakeup at deadline fires sync_backlight(55) and clears pending_bl_sync.
        let t_sync = t_after_write + Duration::from_millis(STEP_BL_SYNC_DELAY_MS);
        ops.now = t_sync;
        state.run_task(
            SliderQueue::default(),
            cached_bl.abs_gen(),
            &keep_warm,
            &cached_bl,
            &mut ops,
        );
        assert_eq!(ops.syncs_bl, vec![55]);
        assert_eq!(state.pending_bl_sync, None);

        // 4. Another hotkey step schedules pending_bl_sync, then live slider drag cancels it.
        let t2 = t_sync + Duration::from_millis(50);
        ops.now = t2;
        cached_bl.record_user_step(None, true);
        let gen4 = cached_bl.on_worker_dequeue(true);
        state.run_task(
            SliderQueue {
                backlight_op: Some(BacklightOp::Step(StepChain::single(-10))),
                ..Default::default()
            },
            gen4,
            &keep_warm,
            &cached_bl,
            &mut ops,
        );
        assert!(state.pending_bl_sync.is_some());
        ops.now = t2 + Duration::from_millis(10);
        let gen_drag = cached_bl.record_user_set(80, false);
        state.run_task(
            SliderQueue {
                backlight_op: Some(BacklightOp::Set {
                    value: 80,
                    schedule_sync: false,
                }),
                ..Default::default()
            },
            gen_drag,
            &keep_warm,
            &cached_bl,
            &mut ops,
        );
        assert_eq!(state.pending_bl_sync, None);
        assert_eq!(ops.writes_bl, vec![55, 45, 80]);
        assert_eq!(ops.syncs_bl, vec![55]);

        // 5. Explicit commit sync flushes immediately when last write used MTK; skipped in DDC mode.
        ops.now = t2 + Duration::from_millis(20);
        state.run_task(
            SliderQueue {
                sync_backlight: Some(80),
                ..Default::default()
            },
            cached_bl.abs_gen(),
            &keep_warm,
            &cached_bl,
            &mut ops,
        );
        assert_eq!(ops.syncs_bl, vec![55, 80]);

        ops.mtk_mode = false;
        ops.now = t2 + Duration::from_millis(30);
        let gen5 = cached_bl.record_user_set(60, false);
        state.run_task(
            SliderQueue {
                backlight_op: Some(BacklightOp::Set {
                    value: 60,
                    schedule_sync: false,
                }),
                sync_backlight: Some(60),
                ..Default::default()
            },
            gen5,
            &keep_warm,
            &cached_bl,
            &mut ops,
        );
        assert_eq!(ops.writes_bl, vec![55, 45, 80, 60]);
        assert_eq!(ops.syncs_bl, vec![55, 80]);

        // 6. Idle auto-shutdown respects keep_warm=false and DAEMON_IDLE_SECS.
        let t_idle = t2 + Duration::from_millis(30) + Duration::from_secs(DAEMON_IDLE_SECS);
        ops.now = t_idle;
        keep_warm.store(true, Ordering::Release);
        state.run_task(
            SliderQueue::default(),
            cached_bl.abs_gen(),
            &keep_warm,
            &cached_bl,
            &mut ops,
        );
        assert_eq!(ops.clear_calls, 0);
        keep_warm.store(false, Ordering::Release);
        state.run_task(
            SliderQueue::default(),
            cached_bl.abs_gen(),
            &keep_warm,
            &cached_bl,
            &mut ops,
        );
        assert_eq!(ops.clear_calls, 1);

        // 7. stop_daemon clears pending_bl_sync and returns before executing remaining work.
        ops.mtk_mode = true;
        state.pending_bl_sync = Some((
            90,
            t_idle + Duration::from_millis(100),
            DeviceTarget::default(),
        ));
        ops.now = t_idle + Duration::from_millis(10);
        state.run_task(
            SliderQueue {
                stop_daemon: true,
                volume: Some(33),
                ..Default::default()
            },
            cached_bl.abs_gen(),
            &keep_warm,
            &cached_bl,
            &mut ops,
        );
        assert_eq!(state.pending_bl_sync, None);
        assert_eq!(ops.clear_calls, 2);
        assert!(ops.writes_vol.is_empty());
    }

    #[test]
    fn backlight_cache_rejects_stale_status_probes_and_stale_worker_steps() {
        let fake = Arc::new(FakeAdbTransport::new(vec![], vec![], vec![]));
        let dev = Arc::new(make_test_controller(fake));
        dev.daemon_hub.worker_started.store(true, Ordering::Release);

        // 0. Empty cache + stale probe (step queued mid-probe) returns None instead of leaking stale HW reading.
        let probe_on_empty = dev.daemon_hub.begin_backlight_probe();
        dev.queue_step_backlight(5);
        assert_eq!(
            dev.daemon_hub.cache_backlight_if_fresh(30, probe_on_empty),
            None
        );
        assert_eq!(dev.daemon_hub.cached_bl.load(), None);
        // Drain the queued step via stop_daemon so cache returns to clean idle state.
        {
            let mut q = dev.daemon_hub.queue.lock().unwrap();
            q.stop_daemon = true;
            let _ = dev.daemon_hub.dequeue_locked(&mut q);
        }
        assert!(!dev.daemon_hub.cached_bl.is_busy());

        // 1. Fresh probe at idle populates the cache.
        let p0 = dev.daemon_hub.begin_backlight_probe();
        assert_eq!(dev.daemon_hub.cache_backlight_if_fresh(30, p0), Some(30));
        assert_eq!(dev.daemon_hub.cached_bl.load(), Some(30));

        // 2. Background query_status starts at idle, then user drags slider to 85 mid-flight.
        //    When the slow probe finishes with stale 30, cache & returned level both stay 85.
        let probe_before_drag = dev.daemon_hub.begin_backlight_probe();
        dev.queue_backlight(85, false);
        assert_eq!(
            dev.daemon_hub
                .cache_backlight_if_fresh(30, probe_before_drag),
            Some(85)
        );
        assert_eq!(dev.daemon_hub.cached_bl.load(), Some(85));

        // 3. Drag 85 followed by hotkey step +5 preserves exact user order -> 90 (single write,
        //    delayed sync scheduled) and rejects probes started before step OR while queued.
        let probe_while_drag_queued = dev.daemon_hub.begin_backlight_probe();
        dev.queue_step_backlight(5);
        let probe_before_worker_commit = dev.daemon_hub.begin_backlight_probe();
        assert_eq!(
            dev.daemon_hub
                .cache_backlight_if_fresh(30, probe_while_drag_queued),
            Some(90)
        );

        let mut state = SliderLoopState::new(Instant::now());
        let mut ops = FakeSliderBackend::new(Instant::now(), true, None);
        let (task, task_abs_gen) = dev
            .daemon_hub
            .dequeue_locked(&mut dev.daemon_hub.queue.lock().unwrap());
        state.run_task(
            task,
            task_abs_gen,
            &dev.daemon_hub.keep_warm,
            &dev.daemon_hub.cached_bl,
            &mut ops,
        );
        assert_eq!(ops.writes_bl, vec![90]);
        assert_eq!(dev.daemon_hub.cached_bl.load(), Some(90));
        assert_eq!(state.pending_bl_sync.as_ref().map(|(v, _, _)| *v), Some(90));
        assert_eq!(
            dev.daemon_hub
                .cache_backlight_if_fresh(30, probe_before_worker_commit),
            Some(90)
        );

        // 4. Stale worker step popped at an older abs_gen before a newer UI drag (22) must NOT
        //    overwrite the cache AND must NOT issue a stale hardware write.
        let stale_abs_gen = dev.daemon_hub.cached_bl.abs_gen();
        dev.queue_backlight(22, false);
        state.run_task(
            SliderQueue {
                backlight_op: Some(BacklightOp::Step(StepChain::single(10))),
                ..Default::default()
            },
            stale_abs_gen,
            &dev.daemon_hub.keep_warm,
            &dev.daemon_hub.cached_bl,
            &mut ops,
        );
        assert_eq!(dev.daemon_hub.cached_bl.load(), Some(22));
        assert_eq!(ops.writes_bl, vec![90]);
    }

    #[test]
    fn pure_step_coalescing_preserves_boundary_clamping_order() {
        let run_batch = |initial: i32, deltas: &[i32]| -> (i32, Vec<i32>) {
            let fake = Arc::new(FakeAdbTransport::new(vec![], vec![], vec![]));
            let dev = Arc::new(make_test_controller(fake));
            dev.daemon_hub.worker_started.store(true, Ordering::Release);

            let p0 = dev.daemon_hub.begin_backlight_probe();
            assert_eq!(
                dev.daemon_hub.cache_backlight_if_fresh(initial, p0),
                Some(initial)
            );
            for &d in deltas {
                dev.queue_step_backlight(d);
            }
            let (task, gen) = dev
                .daemon_hub
                .dequeue_locked(&mut dev.daemon_hub.queue.lock().unwrap());
            let mut state = SliderLoopState::new(Instant::now());
            let mut ops = FakeSliderBackend::new(Instant::now(), true, None);
            state.run_task(
                task,
                gen,
                &dev.daemon_hub.keep_warm,
                &dev.daemon_hub.cached_bl,
                &mut ops,
            );
            (dev.daemon_hub.cached_bl.load().unwrap(), ops.writes_bl)
        };

        // Upper-bound counterexamples:
        // 100 -> +5 (100) -> -5 (95) must NOT cancel out to 100.
        assert_eq!(run_batch(100, &[5, -5]), (95, vec![95]));
        // 98 -> +5 (100) -> -10 (90) must NOT fold to 98 - 5 = 93.
        assert_eq!(run_batch(98, &[5, -10]), (90, vec![90]));
        assert_eq!(run_batch(98, &[5, -5, -5]), (90, vec![90]));

        // Lower-bound counterexamples:
        // 1 -> -5 (1) -> +5 (6), and 3 -> -5 (1) -> +10 (11).
        assert_eq!(run_batch(1, &[-5, 5]), (6, vec![6]));
        assert_eq!(run_batch(3, &[-5, 10]), (11, vec![11]));

        // Exhaustive check over every starting backlight 0..=100 across multi-step sequences.
        let sequences: &[&[i32]] = &[
            &[5, -5],
            &[-5, 5],
            &[5, -10],
            &[-5, 10],
            &[5, 5, -5, -5, 5],
            &[60, 60, -25, 10],
            &[-80, -80, 15, -5],
            &[100, -10, 5],
            &[-100, 10, -5],
        ];
        for seq in sequences {
            let mut chain = StepChain::single(seq[0]);
            for &d in &seq[1..] {
                chain = chain.then(d);
            }
            for start in 0..=100 {
                let expected = seq
                    .iter()
                    .fold(start, |acc, &d| (acc + d).clamp(MIN_BACKLIGHT, 100));
                assert_eq!(
                    chain.apply(start),
                    expected,
                    "StepChain mismatch for start={} seq={:?}",
                    start,
                    seq
                );
            }
        }
    }

    #[test]
    fn concurrent_step_enqueued_before_worker_commit_never_loses_a_step() {
        // Case 1: Cached backlight = 22. Worker pops +10, then +5 arrives before worker commits.
        // Both steps must execute in order: 22 -> 32 -> 37 (hardware, cache, and pending sync).
        let fake = Arc::new(FakeAdbTransport::new(vec![], vec![], vec![]));
        let dev = Arc::new(make_test_controller(fake));
        dev.daemon_hub.worker_started.store(true, Ordering::Release);

        let p0 = dev.daemon_hub.begin_backlight_probe();
        assert_eq!(dev.daemon_hub.cache_backlight_if_fresh(22, p0), Some(22));

        dev.queue_step_backlight(10);
        let (task1, gen1) = dev
            .daemon_hub
            .dequeue_locked(&mut dev.daemon_hub.queue.lock().unwrap());

        // Second step arrives after worker dequeued task1, before task1 runs/commits.
        dev.queue_step_backlight(5);

        let mut state = SliderLoopState::new(Instant::now());
        let mut ops = FakeSliderBackend::new(Instant::now(), true, None);
        state.run_task(
            task1,
            gen1,
            &dev.daemon_hub.keep_warm,
            &dev.daemon_hub.cached_bl,
            &mut ops,
        );
        assert_eq!(ops.writes_bl, vec![32]);
        assert_eq!(dev.daemon_hub.cached_bl.load(), Some(32));

        let (task2, gen2) = dev
            .daemon_hub
            .dequeue_locked(&mut dev.daemon_hub.queue.lock().unwrap());
        state.run_task(
            task2,
            gen2,
            &dev.daemon_hub.keep_warm,
            &dev.daemon_hub.cached_bl,
            &mut ops,
        );
        assert_eq!(ops.writes_bl, vec![32, 37]);
        assert_eq!(dev.daemon_hub.cached_bl.load(), Some(37));
        assert_eq!(state.pending_bl_sync.as_ref().map(|(v, _, _)| *v), Some(37));

        // Case 2: Empty cache + slow fallback read (22); +5 arrives mid-fallback read.
        // Task 1 commits 32, task 2 reads 32 from cache (no second fallback read) and writes 37.
        let fake2 = Arc::new(FakeAdbTransport::new(vec![], vec![], vec![]));
        let dev2 = Arc::new(make_test_controller(fake2));
        dev2.daemon_hub.worker_started.store(true, Ordering::Release);
        dev2.queue_step_backlight(10);
        let (t1, g1) = dev2
            .daemon_hub
            .dequeue_locked(&mut dev2.daemon_hub.queue.lock().unwrap());

        let mut state2 = SliderLoopState::new(Instant::now());
        let mut ops2 = FakeSliderBackend::new(Instant::now(), true, Some(22));
        let dev2_cb = Arc::clone(&dev2);
        ops2.on_fallback_read = Some(Box::new(move || {
            dev2_cb.queue_step_backlight(5);
        }));
        state2.run_task(
            t1,
            g1,
            &dev2.daemon_hub.keep_warm,
            &dev2.daemon_hub.cached_bl,
            &mut ops2,
        );
        let (t2, g2) = dev2
            .daemon_hub
            .dequeue_locked(&mut dev2.daemon_hub.queue.lock().unwrap());
        state2.run_task(
            t2,
            g2,
            &dev2.daemon_hub.keep_warm,
            &dev2.daemon_hub.cached_bl,
            &mut ops2,
        );
        assert_eq!(ops2.fallback_reads, 1);
        assert_eq!(ops2.writes_bl, vec![32, 37]);
        assert_eq!(dev2.daemon_hub.cached_bl.load(), Some(37));
        assert_eq!(state2.pending_bl_sync.as_ref().map(|(v, _, _)| *v), Some(37));
    }

    #[test]
    fn probe_started_while_backlight_write_is_queued_or_in_flight_cannot_clobber_cache() {
        let fake = Arc::new(FakeAdbTransport::new(vec![], vec![], vec![]));
        let dev = Arc::new(make_test_controller(fake));
        dev.daemon_hub.worker_started.store(true, Ordering::Release);

        // Seed cache with initial 30.
        let p0 = dev.daemon_hub.begin_backlight_probe();
        assert_eq!(dev.daemon_hub.cache_backlight_if_fresh(30, p0), Some(30));

        // 1. User drags to 85; probe starts while write is still queued and later observes old 30.
        dev.queue_backlight(85, false);
        let probe_while_queued = dev.daemon_hub.begin_backlight_probe();
        assert_eq!(probe_while_queued.idle_epoch, None);

        let (task, gen) = dev
            .daemon_hub
            .dequeue_locked(&mut dev.daemon_hub.queue.lock().unwrap());

        // 2. While hardware write_backlight(85) is in-flight (before hardware actually switches),
        //    a concurrent query_status starts, reads old 30, and attempts to commit it.
        let mut state = SliderLoopState::new(Instant::now());
        let mut ops = FakeSliderBackend::new(Instant::now(), true, None);
        let dev_cb = Arc::clone(&dev);
        let mid_write_probe_result = Arc::new(Mutex::new(None));
        let res_cb = Arc::clone(&mid_write_probe_result);
        ops.on_write_bl = Some(Box::new(move |_| {
            let p_mid = dev_cb.daemon_hub.begin_backlight_probe();
            let got = dev_cb.daemon_hub.cache_backlight_if_fresh(30, p_mid);
            *res_cb.lock().unwrap() = Some((p_mid.idle_epoch, got));
        }));

        state.run_task(
            task,
            gen,
            &dev.daemon_hub.keep_warm,
            &dev.daemon_hub.cached_bl,
            &mut ops,
        );

        assert_eq!(ops.writes_bl, vec![85]);
        assert_eq!(*mid_write_probe_result.lock().unwrap(), Some((None, Some(85))));
        assert_eq!(
            dev.daemon_hub
                .cache_backlight_if_fresh(30, probe_while_queued),
            Some(85)
        );
        assert_eq!(dev.daemon_hub.cached_bl.load(), Some(85));

        // 3. Once the hardware write completes and queue is drained, a subsequent fresh probe
        //    (e.g., user adjusted brightness via TV remote to 70) is accepted cleanly.
        let fresh_after_write = dev.daemon_hub.begin_backlight_probe();
        assert!(fresh_after_write.idle_epoch.is_some());
        assert_eq!(
            dev.daemon_hub
                .cache_backlight_if_fresh(70, fresh_after_write),
            Some(70)
        );
        assert_eq!(dev.daemon_hub.cached_bl.load(), Some(70));
    }
}
