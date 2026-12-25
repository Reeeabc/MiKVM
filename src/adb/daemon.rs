//! On-demand `MiTVDaemon.jar` process lifecycle, shadow kill handle (`daemon_child`),
//! address-scoped rootless negative-cache backoff, and coalescing slider worker (`DaemonSliderHub`).

use super::transport::{wait_child_bounded, DeviceState};
use super::{DeviceController, MIN_BACKLIGHT};
use std::io::{BufRead, BufReader, Write};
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

#[derive(Default, Debug, PartialEq, Eq)]
struct SliderQueue {
    backlight: Option<i32>,
    volume: Option<i32>,
    sync_backlight: Option<i32>,
    warm: bool,
    step_bl_delta: i32,
    stop_daemon: bool,
}

impl SliderQueue {
    fn has_work(&self) -> bool {
        self.backlight.is_some()
            || self.volume.is_some()
            || self.sync_backlight.is_some()
            || self.step_bl_delta != 0
            || self.warm
            || self.stop_daemon
    }
}

fn compute_slider_idle_wait(
    pending_bl_sync: Option<(i32, Instant)>,
    daemon_alive: bool,
    keep_warm: bool,
    last_activity: Instant,
) -> Duration {
    if let Some((_, at)) = pending_bl_sync {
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
    fn clear_daemon(&mut self);
    fn warm_daemon(&mut self);
    fn read_backlight_fallback(&mut self) -> Option<i32>;
    fn write_backlight(&mut self, val: i32) -> bool;
    fn write_volume(&mut self, val: i32);
    fn sync_backlight(&mut self, val: i32);
}

/// Single-owner lock-free cache pairing a 56-bit monotonic write epoch with an 8-bit
/// backlight value (`0..=100`, or `BL_UNSET = 0xFF`).
///
/// Authoritative writes (UI slider drag, hotkey step, and worker step commit) advance the epoch
/// via CAS. Background status probes snapshot `epoch()` before querying the TV and commit via
/// `store_probe_if_fresh()`, atomically rejecting stale readouts with zero TOCTOU window.
pub(super) struct BacklightCache {
    packed: AtomicU64,
}

impl BacklightCache {
    const BL_UNSET: u8 = 0xFF;
    const EPOCH_MASK: u64 = 0x00FF_FFFF_FFFF_FFFF;

    fn new() -> Self {
        Self {
            packed: AtomicU64::new(Self::BL_UNSET as u64),
        }
    }

    fn unpack(raw: u64) -> (u64, Option<i32>) {
        let epoch = raw >> 8;
        let byte = (raw & 0xFF) as u8;
        let val = if byte <= 100 { Some(byte as i32) } else { None };
        (epoch, val)
    }

    fn pack(epoch: u64, val: Option<i32>) -> u64 {
        let byte = match val {
            Some(v) if (0..=100).contains(&v) => v as u8,
            _ => Self::BL_UNSET,
        };
        ((epoch & Self::EPOCH_MASK) << 8) | (byte as u64)
    }

    fn epoch(&self) -> u64 {
        self.packed.load(Ordering::Acquire) >> 8
    }

    fn load(&self) -> Option<i32> {
        Self::unpack(self.packed.load(Ordering::Acquire)).1
    }

    fn record_user_write(&self, val: i32) -> u64 {
        let clamped = val.clamp(0, 100);
        let mut cur = self.packed.load(Ordering::Acquire);
        loop {
            let next_epoch = (cur >> 8).wrapping_add(1) & Self::EPOCH_MASK;
            let next = Self::pack(next_epoch, Some(clamped));
            match self.packed.compare_exchange_weak(
                cur,
                next,
                Ordering::AcqRel,
                Ordering::Acquire,
            ) {
                Ok(_) => return next_epoch,
                Err(actual) => cur = actual,
            }
        }
    }

    fn bump_epoch(&self) -> u64 {
        let mut cur = self.packed.load(Ordering::Acquire);
        loop {
            let (_, cur_val) = Self::unpack(cur);
            let next_epoch = (cur >> 8).wrapping_add(1) & Self::EPOCH_MASK;
            let next = Self::pack(next_epoch, cur_val);
            match self.packed.compare_exchange_weak(
                cur,
                next,
                Ordering::AcqRel,
                Ordering::Acquire,
            ) {
                Ok(_) => return next_epoch,
                Err(actual) => cur = actual,
            }
        }
    }

    /// Commits a worker-computed backlight value only if no newer UI write/step superseded
    /// `expected_epoch`. Advances the epoch on success so in-flight status probes sampled
    /// before the worker finished writing cannot clobber the committed value.
    fn commit_worker_write(&self, expected_epoch: u64, val: i32) -> Option<u64> {
        let clamped = val.clamp(0, 100);
        let mut cur = self.packed.load(Ordering::Acquire);
        loop {
            let (cur_epoch, _) = Self::unpack(cur);
            if cur_epoch != expected_epoch {
                return None;
            }
            let next_epoch = cur_epoch.wrapping_add(1) & Self::EPOCH_MASK;
            let next = Self::pack(next_epoch, Some(clamped));
            match self.packed.compare_exchange_weak(
                cur,
                next,
                Ordering::AcqRel,
                Ordering::Acquire,
            ) {
                Ok(_) => return Some(next_epoch),
                Err(actual) => cur = actual,
            }
        }
    }

    /// Commits a background probe reading only if the write epoch still equals `probe_epoch`.
    /// Returns the authoritative backlight level (`val` when fresh, or the newer cached
    /// user value when superseded by a concurrent drag/hotkey step).
    fn store_probe_if_fresh(&self, val: i32, probe_epoch: u64) -> i32 {
        let clamped = val.clamp(0, 100);
        let mut cur = self.packed.load(Ordering::Acquire);
        loop {
            let (cur_epoch, cur_val) = Self::unpack(cur);
            if cur_epoch != probe_epoch {
                return cur_val.unwrap_or(clamped);
            }
            let next = Self::pack(cur_epoch, Some(clamped));
            match self.packed.compare_exchange_weak(
                cur,
                next,
                Ordering::AcqRel,
                Ordering::Acquire,
            ) {
                Ok(_) => return clamped,
                Err(actual) => cur = actual,
            }
        }
    }
}

struct SliderLoopState {
    last_activity: Instant,
    pending_bl_sync: Option<(i32, Instant)>,
    last_bl_used_mtk: bool,
}

impl SliderLoopState {
    fn new(now: Instant) -> Self {
        Self {
            last_activity: now,
            pending_bl_sync: None,
            last_bl_used_mtk: false,
        }
    }

    fn run_task(
        &mut self,
        task: SliderQueue,
        mut task_epoch: u64,
        keep_warm: &AtomicBool,
        cached_bl: &BacklightCache,
        ops: &mut impl SliderBackend,
    ) {
        if task.stop_daemon {
            ops.clear_daemon();
            self.pending_bl_sync = None;
            return;
        }

        if task.warm {
            ops.warm_daemon();
            self.last_activity = ops.now();
        }

        if task.step_bl_delta != 0 {
            let cur = cached_bl
                .load()
                .or_else(|| ops.read_backlight_fallback())
                .unwrap_or(50);
            let next = (cur + task.step_bl_delta).clamp(MIN_BACKLIGHT, 100);
            if let Some(new_epoch) = cached_bl.commit_worker_write(task_epoch, next) {
                task_epoch = new_epoch;
            }
            self.last_bl_used_mtk = ops.write_backlight(next);
            if self.last_bl_used_mtk {
                self.pending_bl_sync =
                    Some((next, ops.now() + Duration::from_millis(STEP_BL_SYNC_DELAY_MS)));
            } else {
                self.pending_bl_sync = None;
            }
            self.last_activity = ops.now();
        }

        if let Some(v) = task.backlight {
            // Cancel any stale hotkey-scheduled sync so an older level cannot overwrite a live drag.
            self.pending_bl_sync = None;
            let _ = cached_bl.commit_worker_write(task_epoch, v);
            self.last_bl_used_mtk = ops.write_backlight(v);
            self.last_activity = ops.now();
        }

        if let Some(v) = task.volume {
            ops.write_volume(v);
            self.last_activity = ops.now();
        }

        if let Some(v) = task.sync_backlight {
            self.pending_bl_sync = None;
            if self.last_bl_used_mtk {
                ops.sync_backlight(v);
            }
            self.last_activity = ops.now();
        } else if let Some((v, at)) = self.pending_bl_sync {
            if ops.now() >= at {
                self.pending_bl_sync = None;
                ops.sync_backlight(v);
                self.last_activity = ops.now();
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
/// rootless backoff cache, and the coalescing backlight/volume worker queue.
pub(super) struct DaemonSliderHub {
    daemon: Mutex<Option<DaemonProc>>,
    daemon_child: Mutex<Option<Arc<Mutex<Option<Child>>>>>,
    daemon_alive: AtomicBool,
    daemon_backoff: Mutex<Option<(String, Instant)>>,
    keep_warm: AtomicBool,
    daemon_fail_logged: AtomicBool,
    cached_bl: BacklightCache,
    queue: Mutex<SliderQueue>,
    cv: Condvar,
    worker_started: AtomicBool,
}

impl DaemonSliderHub {
    pub(super) fn new() -> Self {
        Self {
            daemon: Mutex::new(None),
            daemon_child: Mutex::new(None),
            daemon_alive: AtomicBool::new(false),
            daemon_backoff: Mutex::new(None),
            keep_warm: AtomicBool::new(false),
            daemon_fail_logged: AtomicBool::new(false),
            cached_bl: BacklightCache::new(),
            queue: Mutex::new(SliderQueue::default()),
            cv: Condvar::new(),
            worker_started: AtomicBool::new(false),
        }
    }

    pub(super) fn backlight_epoch(&self) -> u64 {
        self.cached_bl.epoch()
    }

    pub(super) fn cache_backlight_if_fresh(&self, val: i32, probe_epoch: u64) -> i32 {
        self.cached_bl.store_probe_if_fresh(val, probe_epoch)
    }

    fn is_backed_off(&self, addr: &str, now: Instant) -> bool {
        if let Ok(g) = self.daemon_backoff.lock() {
            if let Some((ref backed_addr, until)) = *g {
                return backed_addr.eq_ignore_ascii_case(addr.trim()) && now < until;
            }
        }
        false
    }

    fn record_unavailable(&self, addr: &str, now: Instant) {
        if let Ok(mut g) = self.daemon_backoff.lock() {
            *g = Some((
                addr.trim().to_string(),
                now + Duration::from_secs(DAEMON_FAIL_BACKOFF_SECS),
            ));
        }
    }

    fn clear_backoff(&self) {
        if let Ok(mut g) = self.daemon_backoff.lock() {
            *g = None;
        }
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
        dev.daemon_hub.keep_warm.store(warm, Ordering::Release);
        if warm {
            Self::ensure_worker(dev);
            if let Ok(mut q) = dev.daemon_hub.queue.lock() {
                q.warm = true;
            }
            dev.daemon_hub.cv.notify_one();
        } else {
            dev.daemon_hub.cv.notify_one();
        }
    }

    pub(super) fn queue_backlight(dev: &Arc<DeviceController>, val: i32, commit_sync: bool) {
        let v = val.clamp(MIN_BACKLIGHT, 100);
        Self::ensure_worker(dev);
        if let Ok(mut q) = dev.daemon_hub.queue.lock() {
            dev.daemon_hub.cached_bl.record_user_write(v);
            q.backlight = Some(v);
            if commit_sync {
                q.sync_backlight = Some(v);
            }
        } else {
            dev.daemon_hub.cached_bl.record_user_write(v);
        }
        dev.daemon_hub.cv.notify_one();
    }

    pub(super) fn queue_volume(dev: &Arc<DeviceController>, val: i32) {
        let v = val.clamp(0, 100);
        Self::ensure_worker(dev);
        if let Ok(mut q) = dev.daemon_hub.queue.lock() {
            q.volume = Some(v);
        }
        dev.daemon_hub.cv.notify_one();
    }

    pub(super) fn queue_step_backlight(dev: &Arc<DeviceController>, delta: i32) {
        Self::ensure_worker(dev);
        if let Ok(mut q) = dev.daemon_hub.queue.lock() {
            dev.daemon_hub.cached_bl.bump_epoch();
            q.step_bl_delta += delta;
        } else {
            dev.daemon_hub.cached_bl.bump_epoch();
        }
        dev.daemon_hub.cv.notify_one();
    }

    /// Reads backlight & volume in ~15ms if `MiTVDaemon` is already warm.
    pub(super) fn try_query_warm_status(&self, probe_epoch: u64) -> (Option<i32>, Option<i32>) {
        if let Ok(mut g) = self.daemon.lock() {
            if let Some(ref mut d) = *g {
                if let Some(resp) = d.send_cmd("G") {
                    let (bl, vol) = parse_daemon_get_reply(&resp);
                    let bl = bl.map(|b| self.cached_bl.store_probe_if_fresh(b, probe_epoch));
                    return (bl, vol);
                } else {
                    self.clear_daemon_locked(&mut g);
                }
            }
        }
        (None, None)
    }

    fn start_daemon_locked(&self, dev: &DeviceController, guard: &mut Option<DaemonProc>) -> bool {
        if let Some(ref d) = *guard {
            if d.is_running() {
                return true;
            }
        }
        // Always clear `daemon_alive` when dropping an exited child so the idle timer never spins at 1ms.
        self.clear_daemon_locked(guard);
        let adb_path = dev.adb_path();
        if !adb_path.exists() {
            return false;
        }
        // Lock order preserved: `self.daemon` -> `cfg.lock()` via `dev.tv_address()`.
        let addr = dev.tv_address();
        if self.is_backed_off(&addr, Instant::now()) {
            return false;
        }
        if dev.transport.query_state(&addr, 600) != DeviceState::Device {
            return false;
        }
        dev.ensure_jars_deployed();
        let mut child = match Command::new(adb_path)
            .args([
                "-s",
                &addr,
                "shell",
                "su 1000 -c 'CLASSPATH=/data/local/tmp/MiTVDaemon.jar /system/bin/app_process /data/local/tmp MiTVDaemon'",
            ])
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::null())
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

        let child_arc = Arc::new(Mutex::new(Some(child)));
        if let Ok(mut ch) = self.daemon_child.lock() {
            *ch = Some(Arc::clone(&child_arc));
        }

        let ready_line = rx
            .recv_timeout(Duration::from_millis(DAEMON_READY_TIMEOUT_MS))
            .unwrap_or_default();
        if ready_line.trim() == "READY" {
            self.clear_backoff();
            self.daemon_fail_logged.store(false, Ordering::Relaxed);
            *guard = Some(DaemonProc {
                child: child_arc,
                stdin,
                lines_rx: rx,
            });
            self.daemon_alive.store(true, Ordering::Release);
            true
        } else {
            drop(stdin);
            kill_shared_child(&self.daemon_child);
            // Negative-cache daemon unavailability for this device address so rootless sliders
            // never re-spawn `su 1000` / wait READY timeout on every 35ms tick.
            self.record_unavailable(&addr, Instant::now());
            if !self.daemon_fail_logged.swap(true, Ordering::Relaxed) {
                diag_log!(
                    "ADB",
                    "MiTVDaemon unavailable (rootless or failed), backing off {}s; first_line='{}'",
                    DAEMON_FAIL_BACKOFF_SECS,
                    ready_line.trim()
                );
            }
            false
        }
    }

    fn daemon_cmd(&self, dev: &DeviceController, cmd: &str) -> Option<String> {
        let mut guard = self.daemon.lock().ok()?;
        if !self.start_daemon_locked(dev, &mut guard) {
            return None;
        }
        if let Some(ref mut d) = *guard {
            if let Some(resp) = d.send_cmd(cmd) {
                return Some(resp);
            }
        }
        // Retry once after restarting dead/timed-out pipe
        self.clear_daemon_locked(&mut guard);
        if self.start_daemon_locked(dev, &mut guard) {
            if let Some(ref mut d) = *guard {
                if let Some(resp) = d.send_cmd(cmd) {
                    return Some(resp);
                }
            }
            self.clear_daemon_locked(&mut guard);
        }
        None
    }

    /// Writes hardware backlight (1..=100). Returns `true` if written via TV-side MTK register
    /// (requiring delayed system PQ settings sync), `false` if handled rootlessly via DDC/CI or failed.
    fn write_backlight_fast(&self, dev: &DeviceController, v: i32) -> bool {
        let v = v.clamp(MIN_BACKLIGHT, 100);
        if let Some(resp) = self.daemon_cmd(dev, &format!("B {}", v)) {
            if resp.starts_with("OK") {
                return true;
            }
        }
        // Rootless DDC/CI path (instant hardware brightness on DP/HDMI without Root!)
        let hint = dev.tv_monitor_hint();
        if crate::ddc::set_brightness(&hint, v) {
            return false;
        }
        // Fallback if MiTVDaemon & DDC/CI both unavailable (rooted MTK direct tool).
        // Skip spawning `su 1000` on every slider tick when rootless backoff is active for this device.
        let addr = dev.tv_address();
        if !self.is_backed_off(&addr, Instant::now()) && dev.ensure_connected() {
            let cmd = format!(
                "su 1000 -c 'CLASSPATH=/data/local/tmp/MtkDirectTool.jar /system/bin/app_process /data/local/tmp MtkDirectTool set g_disp__disp_back_light {} 3' >/dev/null 2>&1",
                v
            );
            let (rc, _, _) = dev.shell(&cmd, 3000);
            if rc == 0 {
                return true;
            }
            self.record_unavailable(&addr, Instant::now());
        }
        false
    }

    fn write_volume_fast(&self, dev: &DeviceController, v: i32) {
        if let Some(resp) = self.daemon_cmd(dev, &format!("V {}", v)) {
            if resp.starts_with("OK") {
                return;
            }
        }
        // Fast rootless Binder fallback (~68ms, works without Root!)
        let cmd = format!(
            "cmd media_session volume --stream 3 --set {} --show >/dev/null 2>&1",
            v
        );
        let (code, _, _) = dev.shell(&cmd, 2000);
        if code != 0 && dev.ensure_connected() {
            let _ = dev.shell(&cmd, 2500);
        }
    }

    fn sync_backlight_settings(&self, dev: &DeviceController, v: i32) {
        let cmd = format!(
            "am broadcast -a com.xiaomi.mitv.action.PIC_MODE_CHANGED --ei picmode 7 >/dev/null 2>&1; \
             settings put global picture_backlight {0}; settings put global xiaomi_picture_backlight {0}",
            v
        );
        let _ = dev.shell(&cmd, 3000);
    }

    fn slider_worker_loop(&self, dev: &DeviceController) {
        struct LiveSliderBackend<'a> {
            hub: &'a DaemonSliderHub,
            dev: &'a DeviceController,
        }

        impl SliderBackend for LiveSliderBackend<'_> {
            fn clear_daemon(&mut self) {
                if let Ok(mut g) = self.hub.daemon.lock() {
                    self.hub.clear_daemon_locked(&mut g);
                }
            }

            fn warm_daemon(&mut self) {
                if let Ok(mut g) = self.hub.daemon.lock() {
                    if g.is_none() {
                        let _ = self.hub.start_daemon_locked(self.dev, &mut g);
                    }
                }
            }

            fn read_backlight_fallback(&mut self) -> Option<i32> {
                if let Some(resp) = self.hub.daemon_cmd(self.dev, "G") {
                    if let (Some(bl), _) = parse_daemon_get_reply(&resp) {
                        return Some(bl);
                    }
                }
                let hint = self.dev.tv_monitor_hint();
                crate::ddc::get_brightness(&hint)
            }

            fn write_backlight(&mut self, val: i32) -> bool {
                self.hub.write_backlight_fast(self.dev, val)
            }

            fn write_volume(&mut self, val: i32) {
                self.hub.write_volume_fast(self.dev, val);
            }

            fn sync_backlight(&mut self, val: i32) {
                self.hub.sync_backlight_settings(self.dev, val);
            }
        }

        let mut state = SliderLoopState::new(Instant::now());
        let mut backend = LiveSliderBackend { hub: self, dev };

        loop {
            let (task, task_epoch) = {
                let mut q = match self.queue.lock() {
                    Ok(g) => g,
                    Err(_) => return,
                };
                if !q.has_work() {
                    let wait_dur = compute_slider_idle_wait(
                        state.pending_bl_sync,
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
                (std::mem::take(&mut *q), self.cached_bl.epoch())
            };

            state.run_task(task, task_epoch, &self.keep_warm, &self.cached_bl, &mut backend);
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
        write_bl_latency: Duration,
        mtk_mode: bool,
        fallback_bl: Option<i32>,
        writes_bl: Vec<i32>,
        writes_vol: Vec<i32>,
        syncs_bl: Vec<i32>,
        warm_calls: usize,
        clear_calls: usize,
    }

    impl FakeSliderBackend {
        fn new(now: Instant, mtk_mode: bool, fallback_bl: Option<i32>) -> Self {
            Self {
                now,
                write_bl_latency: Duration::ZERO,
                mtk_mode,
                fallback_bl,
                writes_bl: Vec::new(),
                writes_vol: Vec::new(),
                syncs_bl: Vec::new(),
                warm_calls: 0,
                clear_calls: 0,
            }
        }
    }

    impl SliderBackend for FakeSliderBackend {
        fn now(&self) -> Instant {
            self.now
        }
        fn clear_daemon(&mut self) {
            self.clear_calls += 1;
        }
        fn warm_daemon(&mut self) {
            self.warm_calls += 1;
        }
        fn read_backlight_fallback(&mut self) -> Option<i32> {
            self.fallback_bl
        }
        fn write_backlight(&mut self, val: i32) -> bool {
            self.writes_bl.push(val);
            self.now += self.write_bl_latency;
            self.mtk_mode
        }
        fn write_volume(&mut self, val: i32) {
            self.writes_vol.push(val);
        }
        fn sync_backlight(&mut self, val: i32) {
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
    fn slider_queue_coalesces_steps_drag_and_volume_and_clamps_bounds() {
        let fake = Arc::new(FakeAdbTransport::new(vec![], vec![], vec![]));
        let dev = Arc::new(make_test_controller(fake));
        // Prevent worker thread from draining queue while asserting coalescing semantics.
        dev.daemon_hub.worker_started.store(true, Ordering::Release);

        dev.queue_backlight(0, false);
        dev.queue_backlight(150, false);
        dev.queue_backlight(42, true);
        dev.queue_volume(-10);
        dev.queue_volume(130);
        dev.queue_volume(67);
        dev.queue_step_backlight(5);
        dev.queue_step_backlight(5);
        dev.queue_step_backlight(-3);

        let q = std::mem::take(&mut *dev.daemon_hub.queue.lock().unwrap());
        assert_eq!(q.backlight, Some(42));
        assert_eq!(q.sync_backlight, Some(42));
        assert_eq!(q.volume, Some(67));
        assert_eq!(q.step_bl_delta, 7);
        assert_eq!(dev.daemon_hub.cached_bl.load(), Some(42));

        // MIN_BACKLIGHT floor applies on 0%
        dev.queue_backlight(0, false);
        let q2 = std::mem::take(&mut *dev.daemon_hub.queue.lock().unwrap());
        assert_eq!(q2.backlight, Some(MIN_BACKLIGHT));
        assert_eq!(q2.sync_backlight, None);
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
        let ep1 = cached_bl.bump_epoch();
        state.run_task(
            SliderQueue {
                step_bl_delta: 15,
                ..Default::default()
            },
            ep1,
            &keep_warm,
            &cached_bl,
            &mut ops,
        );
        let t_after_write = t0 + Duration::from_millis(600);
        assert_eq!(cached_bl.load(), Some(55));
        assert_eq!(ops.writes_bl, vec![55]);
        assert!(ops.syncs_bl.is_empty());
        assert_eq!(
            state.pending_bl_sync,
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
            cached_bl.epoch(),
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
            cached_bl.epoch(),
            &keep_warm,
            &cached_bl,
            &mut ops,
        );
        assert_eq!(ops.syncs_bl, vec![55]);
        assert_eq!(state.pending_bl_sync, None);

        // 4. Another hotkey step schedules pending_bl_sync, then live slider drag cancels it.
        let t2 = t_sync + Duration::from_millis(50);
        ops.now = t2;
        let ep4 = cached_bl.bump_epoch();
        state.run_task(
            SliderQueue {
                step_bl_delta: -10,
                ..Default::default()
            },
            ep4,
            &keep_warm,
            &cached_bl,
            &mut ops,
        );
        assert!(state.pending_bl_sync.is_some());
        ops.now = t2 + Duration::from_millis(10);
        let ep_drag = cached_bl.record_user_write(80);
        state.run_task(
            SliderQueue {
                backlight: Some(80),
                ..Default::default()
            },
            ep_drag,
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
            cached_bl.epoch(),
            &keep_warm,
            &cached_bl,
            &mut ops,
        );
        assert_eq!(ops.syncs_bl, vec![55, 80]);

        ops.mtk_mode = false;
        ops.now = t2 + Duration::from_millis(30);
        let ep5 = cached_bl.record_user_write(60);
        state.run_task(
            SliderQueue {
                backlight: Some(60),
                sync_backlight: Some(60),
                ..Default::default()
            },
            ep5,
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
            cached_bl.epoch(),
            &keep_warm,
            &cached_bl,
            &mut ops,
        );
        assert_eq!(ops.clear_calls, 0);
        keep_warm.store(false, Ordering::Release);
        state.run_task(
            SliderQueue::default(),
            cached_bl.epoch(),
            &keep_warm,
            &cached_bl,
            &mut ops,
        );
        assert_eq!(ops.clear_calls, 1);

        // 7. stop_daemon clears pending_bl_sync and returns before executing remaining work.
        ops.mtk_mode = true;
        state.pending_bl_sync = Some((90, t_idle + Duration::from_millis(100)));
        ops.now = t_idle + Duration::from_millis(10);
        state.run_task(
            SliderQueue {
                stop_daemon: true,
                volume: Some(33),
                ..Default::default()
            },
            cached_bl.epoch(),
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

        // 1. Fresh probe at matching epoch populates the cache.
        let ep0 = dev.daemon_hub.backlight_epoch();
        assert_eq!(dev.daemon_hub.cache_backlight_if_fresh(30, ep0), 30);
        assert_eq!(dev.daemon_hub.cached_bl.load(), Some(30));

        // 2. Background query_status starts at ep0, then user drags slider to 85 mid-flight.
        //    When the slow probe finishes with stale 30, cache & returned level both stay 85.
        let probe_before_drag = dev.daemon_hub.backlight_epoch();
        dev.queue_backlight(85, false);
        assert_eq!(
            dev.daemon_hub
                .cache_backlight_if_fresh(30, probe_before_drag),
            85
        );
        assert_eq!(dev.daemon_hub.cached_bl.load(), Some(85));

        // 3. Hotkey step queued while another probe is in-flight invalidates both probes started
        //    before the hotkey AND probes started between enqueue and worker commit.
        let probe_before_step = dev.daemon_hub.backlight_epoch();
        dev.queue_step_backlight(5);
        let probe_before_worker_commit = dev.daemon_hub.backlight_epoch();
        assert_eq!(
            dev.daemon_hub
                .cache_backlight_if_fresh(30, probe_before_step),
            85
        );

        let mut state = SliderLoopState::new(Instant::now());
        let mut ops = FakeSliderBackend::new(Instant::now(), true, None);
        let task = std::mem::take(&mut *dev.daemon_hub.queue.lock().unwrap());
        // Coalesced batch had both backlight=85 and step_bl_delta=+5: worker runs step (90) then
        // explicit drag (85), so the cache must reflect the final written value (85).
        state.run_task(
            task,
            probe_before_worker_commit,
            &dev.daemon_hub.keep_warm,
            &dev.daemon_hub.cached_bl,
            &mut ops,
        );
        assert_eq!(ops.writes_bl, vec![90, 85]);
        assert_eq!(dev.daemon_hub.cached_bl.load(), Some(85));
        assert_eq!(
            dev.daemon_hub
                .cache_backlight_if_fresh(30, probe_before_worker_commit),
            85
        );

        // 4. Stale worker step popped at an older epoch cannot overwrite a newer UI drag.
        let stale_worker_epoch = dev.daemon_hub.backlight_epoch();
        dev.queue_backlight(22, false);
        state.run_task(
            SliderQueue {
                step_bl_delta: 10,
                ..Default::default()
            },
            stale_worker_epoch,
            &dev.daemon_hub.keep_warm,
            &dev.daemon_hub.cached_bl,
            &mut ops,
        );
        assert_eq!(dev.daemon_hub.cached_bl.load(), Some(22));
    }
}
