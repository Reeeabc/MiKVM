mod deploy;
mod source;

use crate::adb_proto::{self, AdbProtoErr};
use crate::config::{AppConfig, DeviceStatus, PcSource, SignalSource};
use std::io::{BufRead, BufReader, Write};
use std::os::windows::process::CommandExt;
use std::path::PathBuf;
use std::process::{Child, ChildStdin, ChildStdout, Command, Stdio};
use std::sync::atomic::{AtomicBool, AtomicI32, AtomicU8, Ordering};
use std::sync::{Arc, Condvar, Mutex};
use std::time::{Duration, Instant};
use windows_sys::Win32::System::Threading::CREATE_NO_WINDOW;

const DAEMON_IDLE_SECS: u64 = 25;
// Keep display boundaries. A full window dump also contains stale LAST ANR snapshots.
pub(crate) const FOCUS_PROBE: &str = "dumpsys window displays | grep -E '^[[:space:]]*(Display:|Display #|mCurrentFocus=|mFocusedApp=|WINDOW MANAGER )'";

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum Focus {
    TV,
    External,
}

/// Use the TV panel (Android display 0), never a secondary/virtual display.
/// Some firmwares omit the header. Accept a single unlabelled pair in that case.
pub(crate) fn parse_focus(out: &str) -> Option<Focus> {
    let mut labelled = false;
    let mut primary = true;
    let mut focus = None;
    let mut fields = 0u8;
    let mut historical = false;
    for line in out.lines().map(str::trim) {
        if line.starts_with("WINDOW MANAGER ") {
            historical = line.contains("LAST ANR");
            continue;
        }
        if historical {
            continue;
        }
        if line.starts_with("Display:") || line.starts_with("Display #") {
            if !labelled {
                focus = None;
                fields = 0;
                labelled = true;
            }
            primary = line.split_once("mDisplayId=").map(|(_, id)| id)
                .or_else(|| line.strip_prefix("Display #"))
                .and_then(|s| s.split(|c: char| !c.is_ascii_digit()).next())
                == Some("0");
            continue;
        }
        if !primary {
            continue;
        }
        let (field, value) = if let Some(v) = line.strip_prefix("mCurrentFocus=") {
            (1, v)
        } else if let Some(v) = line.strip_prefix("mFocusedApp=") {
            (2, v)
        } else {
            continue;
        };
        if fields & field != 0 {
            return None;
        }
        fields |= field;
        let value = value.trim();
        if value.is_empty() || value.eq_ignore_ascii_case("null") {
            continue;
        }
        if value.to_ascii_lowercase().contains("externalsourceactivity") {
            focus = Some(Focus::External);
        } else if focus.is_none() && (value.starts_with("Window{") || value.starts_with("ActivityRecord{")) {
            focus = Some(Focus::TV);
        }
    }
    focus
}
/// Minimum backlight floor (1%) so dragging the slider or stepping down never blacks out the panel.
pub const MIN_BACKLIGHT: i32 = 1;

struct PersistentShell {
    child: Child,
    stdin: ChildStdin,
}

struct DaemonProc {
    child: Child,
    stdin: ChildStdin,
    stdout: BufReader<ChildStdout>,
}

impl DaemonProc {
    fn send_cmd(&mut self, cmd: &str) -> Option<String> {
        if self.stdin.write_all(cmd.as_bytes()).is_err()
            || self.stdin.write_all(b"\n").is_err()
            || self.stdin.flush().is_err()
        {
            return None;
        }
        let mut line = String::new();
        match self.stdout.read_line(&mut line) {
            Ok(n) if n > 0 => Some(line.trim().to_string()),
            _ => None,
        }
    }

    fn shutdown(mut self) {
        let _ = self.stdin.write_all(b"Q\n");
        let _ = self.stdin.flush();
        drop(self.stdin);
        let deadline = Instant::now() + Duration::from_millis(350);
        loop {
            if !matches!(self.child.try_wait(), Ok(None)) {
                break;
            }
            if Instant::now() >= deadline {
                let _ = self.child.kill();
                let _ = self.child.wait();
                break;
            }
            std::thread::sleep(Duration::from_millis(15));
        }
    }
}

#[derive(Default)]
struct SliderQueue {
    backlight: Option<i32>,
    volume: Option<i32>,
    sync_backlight: Option<i32>,
    warm: bool,
    step_bl_delta: i32,
    stop_daemon: bool,
}

pub struct DeviceController {
    adb_path: PathBuf,
    assets_dir: PathBuf,
    cfg: Arc<Mutex<AppConfig>>,
    shell: Mutex<Option<PersistentShell>>,
    daemon: Mutex<Option<DaemonProc>>,
    daemon_alive: AtomicBool,
    jars_verified: Mutex<Option<String>>,
    deploying_jars: Mutex<()>,
    keep_warm: AtomicBool,
    daemon_fail_logged: AtomicBool,
    cached_bl: AtomicI32,
    last_ext_src: AtomicU8,
    queue: Mutex<SliderQueue>,
    cv: Condvar,
    worker_started: AtomicBool,
}

fn encode_ext_source(src: SignalSource) -> u8 {
    match src {
        SignalSource::Dp => 1,
        SignalSource::Hdmi1 => 2,
        SignalSource::Hdmi2 => 3,
        _ => 0,
    }
}

fn decode_ext_source(code: u8) -> Option<SignalSource> {
    match code {
        1 => Some(SignalSource::Dp),
        2 => Some(SignalSource::Hdmi1),
        3 => Some(SignalSource::Hdmi2),
        _ => None,
    }
}

fn map_input_id_to_source(input_id: i32, dp: i32, h1: i32, h2: i32) -> Option<SignalSource> {
    if input_id == dp {
        Some(SignalSource::Dp)
    } else if input_id == h1 {
        Some(SignalSource::Hdmi1)
    } else if input_id == h2 {
        Some(SignalSource::Hdmi2)
    } else {
        None
    }
}

impl DeviceController {
    pub fn new(adb_path: PathBuf, assets_dir: PathBuf, cfg: Arc<Mutex<AppConfig>>) -> Self {
        Self {
            adb_path,
            assets_dir,
            cfg,
            shell: Mutex::new(None),
            daemon: Mutex::new(None),
            daemon_alive: AtomicBool::new(false),
            jars_verified: Mutex::new(None),
            deploying_jars: Mutex::new(()),
            keep_warm: AtomicBool::new(false),
            daemon_fail_logged: AtomicBool::new(false),
            cached_bl: AtomicI32::new(-1),
            last_ext_src: AtomicU8::new(0),
            queue: Mutex::new(SliderQueue::default()),
            cv: Condvar::new(),
            worker_started: AtomicBool::new(false),
        }
    }

    fn remember_external_source(&self, src: SignalSource) {
        let code = encode_ext_source(src);
        if code != 0 {
            self.last_ext_src.store(code, Ordering::Release);
        }
    }

    fn last_external_source(&self) -> Option<SignalSource> {
        decode_ext_source(self.last_ext_src.load(Ordering::Acquire))
    }

    /// Resolves the target PC return source using `PcSource` (`Auto` follows the last observed
    /// external input from the TV or user click, falling back to DP if unknown).
    pub fn resolve_pc_source(&self) -> SignalSource {
        let pc_src = self
            .cfg
            .lock()
            .map(|c| c.pc_source)
            .unwrap_or(PcSource::Auto);
        pc_src.resolve(self.last_external_source())
    }

    /// Resolves the PC return source, probing `mitv.tvplayer.hdmi.last.source` once on the TV
    /// if `PcSource::Auto` has not observed any external source yet (background thread safe).
    pub fn resolve_pc_source_or_query(&self) -> SignalSource {
        let (pc_src, dp, h1, h2) = self
            .cfg
            .lock()
            .map(|c| (c.pc_source, c.dp_input, c.hdmi1_input, c.hdmi2_input))
            .unwrap_or((PcSource::Auto, 29, 23, 24));
        if pc_src != PcSource::Auto {
            return pc_src.resolve(None);
        }
        if let Some(known) = self.last_external_source() {
            return known;
        }
        let (_, out, _) = self.shell("settings get global mitv.tvplayer.hdmi.last.source", 1800);
        if let Ok(id) = out.trim().parse::<i32>() {
            if let Some(src) = map_input_id_to_source(id, dp, h1, h2) {
                self.remember_external_source(src);
                return src;
            }
        }
        SignalSource::Dp
    }

    fn ensure_worker(self: &Arc<Self>) {
        if self.worker_started.swap(true, Ordering::AcqRel) {
            return;
        }
        let dev = Arc::clone(self);
        std::thread::spawn(move || dev.slider_worker_loop());
    }

    fn reset_jar_cache(&self) {
        if let Ok(mut g) = self.jars_verified.lock() {
            *g = None;
        }
        self.daemon_fail_logged.store(false, Ordering::Relaxed);
        self.stop_daemon_now();
    }

    pub fn set_keep_warm(self: &Arc<Self>, warm: bool) {
        self.keep_warm.store(warm, Ordering::Release);
        if warm {
            self.ensure_worker();
            if let Ok(mut q) = self.queue.lock() {
                q.warm = true;
            }
            self.cv.notify_one();
        } else {
            self.cv.notify_one();
        }
    }

    pub fn stop_daemon_now(&self) {
        if let Ok(mut q) = self.queue.lock() {
            q.stop_daemon = true;
            q.warm = false;
        }
        self.cv.notify_one();
        // Never block the UI thread indefinitely if a background worker holds `self.daemon`
        // across a slow ADB pipe; fall back to the queued stop signal on contention.
        if let Ok(mut g) = self.daemon.try_lock() {
            if let Some(d) = g.take() {
                self.daemon_alive.store(false, Ordering::Release);
                d.shutdown();
            }
        }
    }

    pub fn queue_backlight(self: &Arc<Self>, val: i32, commit_sync: bool) {
        let v = val.clamp(MIN_BACKLIGHT, 100);
        self.cached_bl.store(v, Ordering::Relaxed);
        self.ensure_worker();
        if let Ok(mut q) = self.queue.lock() {
            q.backlight = Some(v);
            if commit_sync {
                q.sync_backlight = Some(v);
            }
        }
        self.cv.notify_one();
    }

    pub fn queue_volume(self: &Arc<Self>, val: i32) {
        let v = val.clamp(0, 100);
        self.ensure_worker();
        if let Ok(mut q) = self.queue.lock() {
            q.volume = Some(v);
        }
        self.cv.notify_one();
    }

    pub fn queue_step_backlight(self: &Arc<Self>, delta: i32) {
        self.ensure_worker();
        if let Ok(mut q) = self.queue.lock() {
            q.step_bl_delta += delta;
        }
        self.cv.notify_one();
    }

    pub(crate) fn tv_address(&self) -> String {
        self.cfg.lock().map(|c| c.tv_address.clone()).unwrap_or_default()
    }

    fn tv_monitor_hint(&self) -> String {
        self.cfg
            .lock()
            .map(|c| c.tv_monitor_hint.clone())
            .unwrap_or_else(|_| "Mi Monitor".to_string())
    }

    pub fn run_adb(&self, args: &[&str], timeout_ms: u64) -> (i32, String, String) {
        if !self.adb_path.exists() {
            diag_log!("ADB", "adb.exe not found at {}", self.adb_path.display());
            return (-1, String::new(), "adb.exe not found".to_string());
        }
        let mut child = match Command::new(&self.adb_path)
            .args(args)
            .stdin(Stdio::null())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .creation_flags(CREATE_NO_WINDOW)
            .spawn()
        {
            Ok(c) => c,
            Err(e) => {
                diag_log!("ADB", "spawn failed ({:?}): {}", args.first(), e);
                return (-1, String::new(), e.to_string());
            }
        };

        let mut stdout = child.stdout.take();
        let mut stderr = child.stderr.take();
        let out_handle = std::thread::spawn(move || {
            let mut buf = Vec::new();
            if let Some(ref mut s) = stdout {
                let _ = std::io::Read::read_to_end(s, &mut buf);
            }
            String::from_utf8_lossy(&buf).into_owned()
        });
        let err_handle = std::thread::spawn(move || {
            let mut buf = Vec::new();
            if let Some(ref mut s) = stderr {
                let _ = std::io::Read::read_to_end(s, &mut buf);
            }
            String::from_utf8_lossy(&buf).into_owned()
        });

        let deadline = Instant::now() + Duration::from_millis(timeout_ms);
        let mut timed_out = false;
        let code = loop {
            match child.try_wait() {
                Ok(Some(status)) => break status.code().unwrap_or(-1),
                Ok(None) => {
                    if Instant::now() >= deadline {
                        timed_out = true;
                        let _ = child.kill();
                        let _ = child.wait();
                        break -1;
                    }
                    std::thread::sleep(Duration::from_millis(12));
                }
                Err(_) => break -1,
            }
        };

        let out_str = out_handle.join().unwrap_or_default();
        let err_str = err_handle.join().unwrap_or_default();
        if timed_out {
            diag_log!(
                "ADB",
                "command timed out ({}ms): {:?}",
                timeout_ms,
                args.iter().take(4).collect::<Vec<_>>()
            );
        }
        (code, out_str, err_str)
    }

    pub fn shell(&self, cmd: &str, timeout_ms: u64) -> (i32, String, String) {
        self.shell_at(&self.tv_address(), cmd, timeout_ms)
    }

    pub(crate) fn shell_at(&self, addr: &str, cmd: &str, timeout_ms: u64) -> (i32, String, String) {
        if !addr.is_empty() {
            match adb_proto::shell_v2(addr, cmd, timeout_ms) {
                Ok(res) => return res,
                Err(AdbProtoErr::Fail(msg)) => {
                    let lower = msg.to_ascii_lowercase();
                    if lower.contains("not found") || lower.contains("offline") || lower.contains("closed") {
                        return (-1, String::new(), msg);
                    }
                    // Older adb server without shell,v2 support -> fall back to adb.exe
                }
                Err(AdbProtoErr::Timeout) => {
                    diag_log!("ADB", "5037 shell timed out ({}ms)", timeout_ms);
                    return (-1, String::new(), "timeout".to_string());
                }
                Err(AdbProtoErr::IncompleteShell(reason)) => {
                    diag_log!("ADB", "5037 shell interrupted: {}", reason);
                    return (-1, String::new(), reason);
                }
                Err(AdbProtoErr::ServerUnavailable) | Err(AdbProtoErr::Io(_)) => {
                    // ADB daemon not started yet or transient error -> fall back to adb.exe
                }
            }
        }
        self.run_adb(&["-s", addr, "shell", cmd], timeout_ms)
    }

    fn query_device_state(&self, addr: &str, timeout_ms: u64) -> String {
        match adb_proto::get_state(addr, timeout_ms) {
            Ok(st) => st,
            Err(AdbProtoErr::Fail(_)) => String::new(),
            Err(_) => self.run_adb(&["-s", addr, "get-state"], timeout_ms).1,
        }
    }

    fn adb_connect_raw(&self, addr: &str, timeout_ms: u64) -> (String, String) {
        match adb_proto::connect(addr, timeout_ms) {
            Ok(out) => (out, String::new()),
            Err(AdbProtoErr::Fail(msg)) => (String::new(), msg),
            Err(AdbProtoErr::Timeout) => {
                diag_log!("ADB", "5037 connect {} timed out ({}ms)", addr, timeout_ms);
                (String::new(), "timeout".to_string())
            }
            Err(_) => {
                let (_, out, err) = self.run_adb(&["connect", addr], timeout_ms);
                (out, err)
            }
        }
    }

    fn adb_disconnect_raw(&self, addr: &str, timeout_ms: u64) {
        if matches!(
            adb_proto::disconnect(addr, timeout_ms),
            Err(AdbProtoErr::ServerUnavailable) | Err(AdbProtoErr::Io(_))
        ) {
            let _ = self.run_adb(&["disconnect", addr], timeout_ms);
        }
    }

    pub(crate) fn disconnect_addr(&self, addr: &str) {
        self.adb_disconnect_raw(addr, 1000);
    }

    pub(crate) fn is_device_online(&self, addr: &str) -> bool {
        !addr.trim().is_empty() && self.query_device_state(addr, 600).trim() == "device"
    }

    /// Polls `get-state` briefly after `adb connect` so wireless ADB has time to finish
    /// its asynchronous handshake from `offline` -> `device` instead of failing at 0ms.
    fn wait_until_device(&self, addr: &str, max_wait_ms: u64) -> String {
        let deadline = Instant::now() + Duration::from_millis(max_wait_ms);
        loop {
            let rem_ms = deadline.saturating_duration_since(Instant::now()).as_millis() as u64;
            let st = self.query_device_state(addr, rem_ms.clamp(250, 1000));
            let trimmed = st.trim();
            if trimmed == "device" || trimmed == "unauthorized" || Instant::now() >= deadline {
                return st;
            }
            std::thread::sleep(Duration::from_millis(120));
        }
    }

    /// Lightweight one-shot ADB probe used by LAN scanning: disconnects failed candidates so
    /// unreachable or proxy-intercepted IPs never accumulate as `offline` zombies in ADB server.
    pub(crate) fn probe_adb_addr(&self, addr: &str) -> bool {
        if self.query_device_state(addr, 800).trim() == "device" {
            return true;
        }
        let (out, err) = self.adb_connect_raw(addr, 2000);
        let combined = format!("{} {}", out, err).to_ascii_lowercase();
        if combined.contains("connected to") || combined.contains("already connected") {
            let st = self.wait_until_device(addr, 450);
            if st.trim() == "device" {
                return true;
            }
            self.adb_disconnect_raw(addr, 800);
            diag_log!("ADB", "probe {} post-state={} (disconnected)", addr, st.trim());
            return false;
        }
        false
    }

    pub fn test_connect(&self, addr: &str) -> bool {
        let st = self.query_device_state(addr, 1500);
        if st.trim() == "device" {
            return true;
        }
        let (out, err) = self.adb_connect_raw(addr, 3500);
        let combined = format!("{} {}", out, err).to_ascii_lowercase();
        if combined.contains("connected to") || combined.contains("already connected") {
            let st2 = self.wait_until_device(addr, 800);
            if st2.trim() == "device" {
                return true;
            }
            // Stale half-open / `offline` socket in ADB server: disconnect and retry once cleanly.
            if st2.trim() != "unauthorized" {
                diag_log!(
                    "ADB",
                    "connect {} post-state={}, retrying after disconnect",
                    addr,
                    st2.trim()
                );
                self.adb_disconnect_raw(addr, 1200);
                let (out2, err2) = self.adb_connect_raw(addr, 3000);
                let combined2 = format!("{} {}", out2, err2).to_ascii_lowercase();
                if combined2.contains("connected to") || combined2.contains("already connected") {
                    let st3 = self.wait_until_device(addr, 800);
                    if st3.trim() == "device" {
                        return true;
                    }
                    diag_log!("ADB", "connect {} retry post-state={}", addr, st3.trim());
                }
            } else {
                diag_log!("ADB", "connect {} post-state=unauthorized", addr);
            }
            return false;
        }
        diag_log!(
            "ADB",
            "connect {} failed: {} {}",
            addr,
            out.trim(),
            err.trim()
        );
        false
    }

    pub fn ensure_connected(&self) -> bool {
        let addr = self.tv_address();
        self.test_connect(&addr)
    }

    /// Drops zombie persistent ADB pipes (e.g. after PC sleep/resume or Wi-Fi drop)
    /// so subsequent commands reconnect cleanly without hanging on dead sockets.
    pub fn reset_stale_connections(&self) {
        self.stop_persistent_shell();
        self.reset_jar_cache();
    }

    /// Forces a fresh wireless ADB session: if `get-state` is not `device`, runs `adb disconnect`
    /// first to clear Windows half-open/offline TCP sockets before reconnecting.
    pub fn reconnect_force(&self) -> bool {
        let addr = self.tv_address();
        if addr.is_empty() {
            return false;
        }
        let st = self.query_device_state(&addr, 1500);
        if st.trim() == "device" {
            let (rc, echo_out, _) = self.shell("echo ok", 2000);
            if rc == 0 && echo_out.trim() == "ok" {
                return true;
            }
        }
        self.adb_disconnect_raw(&addr, 1500);
        let (out, err) = self.adb_connect_raw(&addr, 3500);
        let combined = format!("{} {}", out, err).to_ascii_lowercase();
        if combined.contains("connected to") || combined.contains("already connected") {
            let st2 = self.query_device_state(&addr, 2000);
            return st2.trim() == "device";
        }
        diag_log!(
            "ADB",
            "reconnect_force {} failed: {} {}",
            addr,
            out.trim(),
            err.trim()
        );
        false
    }

    pub fn query_focus(&self) -> Option<Focus> {
        let (rc, out, _) = self.shell(FOCUS_PROBE, 2500);
        if rc == 0 { parse_focus(&out) } else { None }
    }

    fn start_daemon_locked(&self, guard: &mut Option<DaemonProc>) -> bool {
        if let Some(ref mut d) = *guard {
            if matches!(d.child.try_wait(), Ok(None)) {
                return true;
            }
        }
        *guard = None;
        if !self.adb_path.exists() {
            return false;
        }
        let addr = self.tv_address();
        if self.query_device_state(&addr, 600).trim() != "device" {
            return false;
        }
        self.ensure_jars_deployed();
        let mut child = match Command::new(&self.adb_path)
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
            return false;
        };
        let Some(stdout_raw) = child.stdout.take() else {
            let _ = child.kill();
            return false;
        };
        let mut stdout = BufReader::new(stdout_raw);
        let mut ready_line = String::new();
        if stdout.read_line(&mut ready_line).unwrap_or(0) > 0 && ready_line.trim() == "READY" {
            self.daemon_fail_logged.store(false, Ordering::Relaxed);
            *guard = Some(DaemonProc { child, stdin, stdout });
            self.daemon_alive.store(true, Ordering::Release);
            true
        } else {
            let _ = child.kill();
            let _ = child.wait();
            if !self.daemon_fail_logged.swap(true, Ordering::Relaxed) {
                diag_log!(
                    "ADB",
                    "MiTVDaemon unavailable (rootless or failed), first_line='{}'",
                    ready_line.trim()
                );
            }
            false
        }
    }

    fn daemon_cmd(&self, cmd: &str) -> Option<String> {
        let mut guard = self.daemon.lock().ok()?;
        if !self.start_daemon_locked(&mut guard) {
            return None;
        }
        if let Some(ref mut d) = *guard {
            if let Some(resp) = d.send_cmd(cmd) {
                return Some(resp);
            }
        }
        // Retry once after restarting dead pipe
        if let Some(d) = guard.take() {
            self.daemon_alive.store(false, Ordering::Release);
            d.shutdown();
        }
        if self.start_daemon_locked(&mut guard) {
            if let Some(ref mut d) = *guard {
                return d.send_cmd(cmd);
            }
        }
        None
    }

    fn slider_worker_loop(&self) {
        let mut last_activity = Instant::now();
        let mut pending_bl_sync: Option<(i32, Instant)> = None;
        let mut last_bl_used_mtk = false;

        loop {
            let task = {
                let mut q = match self.queue.lock() {
                    Ok(g) => g,
                    Err(_) => return,
                };
                let has_work = q.backlight.is_some()
                    || q.volume.is_some()
                    || q.sync_backlight.is_some()
                    || q.step_bl_delta != 0
                    || q.warm
                    || q.stop_daemon;

                if !has_work {
                    let daemon_alive = self.daemon_alive.load(Ordering::Acquire);

                    let wait_dur = if let Some((_, at)) = pending_bl_sync {
                        let now = Instant::now();
                        if now >= at {
                            Duration::from_millis(1)
                        } else {
                            at - now
                        }
                    } else if daemon_alive && !self.keep_warm.load(Ordering::Acquire) {
                        let elapsed = last_activity.elapsed();
                        let idle = Duration::from_secs(DAEMON_IDLE_SECS);
                        if elapsed >= idle {
                            Duration::from_millis(1)
                        } else {
                            idle - elapsed
                        }
                    } else {
                        Duration::from_secs(60)
                    };

                    let (guard_after, _) = match self.cv.wait_timeout(q, wait_dur) {
                        Ok(r) => r,
                        Err(_) => return,
                    };
                    q = guard_after;
                }

                std::mem::take(&mut *q)
            };

            if task.stop_daemon {
                if let Ok(mut g) = self.daemon.lock() {
                    if let Some(d) = g.take() {
                        self.daemon_alive.store(false, Ordering::Release);
                        d.shutdown();
                    }
                }
                pending_bl_sync = None;
                continue;
            }

            if task.warm {
                if let Ok(mut g) = self.daemon.lock() {
                    if g.is_none() {
                        let _ = self.start_daemon_locked(&mut g);
                    }
                }
                last_activity = Instant::now();
            }

            if task.step_bl_delta != 0 {
                let mut cur = self.cached_bl.load(Ordering::Relaxed);
                if !(0..=100).contains(&cur) {
                    if let Some(resp) = self.daemon_cmd("G") {
                        let mut parts = resp.split_whitespace();
                        if parts.next() == Some("G") {
                            if let Some(Ok(bl)) = parts.next().map(|s| s.parse::<i32>()) {
                                if (0..=100).contains(&bl) {
                                    cur = bl;
                                    self.cached_bl.store(bl, Ordering::Relaxed);
                                }
                            }
                        }
                    }
                }
                if !(0..=100).contains(&cur) {
                    let hint = self.tv_monitor_hint();
                    if let Some(bl) = crate::ddc::get_brightness(&hint) {
                        cur = bl;
                        self.cached_bl.store(bl, Ordering::Relaxed);
                    }
                }
                if !(0..=100).contains(&cur) {
                    cur = 50;
                }
                let next = (cur + task.step_bl_delta).clamp(MIN_BACKLIGHT, 100);
                self.cached_bl.store(next, Ordering::Relaxed);
                last_bl_used_mtk = self.write_backlight_fast(next);
                if last_bl_used_mtk {
                    pending_bl_sync = Some((next, Instant::now() + Duration::from_millis(450)));
                } else {
                    pending_bl_sync = None;
                }
                last_activity = Instant::now();
            }

            if let Some(v) = task.backlight {
                last_bl_used_mtk = self.write_backlight_fast(v);
                last_activity = Instant::now();
            }

            if let Some(v) = task.volume {
                self.write_volume_fast(v);
                last_activity = Instant::now();
            }

            if let Some(v) = task.sync_backlight {
                pending_bl_sync = None;
                if last_bl_used_mtk {
                    self.sync_backlight_settings(v);
                }
                last_activity = Instant::now();
            } else if let Some((v, at)) = pending_bl_sync {
                if Instant::now() >= at {
                    pending_bl_sync = None;
                    self.sync_backlight_settings(v);
                    last_activity = Instant::now();
                }
            }

            // Idle auto-shutdown when flyout is hidden & not in TV takeover
            if !self.keep_warm.load(Ordering::Acquire)
                && pending_bl_sync.is_none()
                && last_activity.elapsed() >= Duration::from_secs(DAEMON_IDLE_SECS)
            {
                if let Ok(mut g) = self.daemon.lock() {
                    if let Some(d) = g.take() {
                        self.daemon_alive.store(false, Ordering::Release);
                        d.shutdown();
                    }
                }
            }
        }
    }

    /// Writes hardware backlight (1..=100). Returns `true` if written via TV-side MTK register
    /// (requiring delayed system PQ settings sync), `false` if handled rootlessly via DDC/CI or failed.
    fn write_backlight_fast(&self, v: i32) -> bool {
        let v = v.clamp(MIN_BACKLIGHT, 100);
        if let Some(resp) = self.daemon_cmd(&format!("B {}", v)) {
            if resp.starts_with("OK") {
                return true;
            }
        }
        // Rootless DDC/CI path (instant hardware brightness on DP/HDMI without Root!)
        let hint = self.tv_monitor_hint();
        if crate::ddc::set_brightness(&hint, v) {
            return false;
        }
        // Fallback if MiTVDaemon & DDC/CI both unavailable (rooted MTK direct tool)
        if self.ensure_connected() {
            let cmd = format!(
                "su 1000 -c 'CLASSPATH=/data/local/tmp/MtkDirectTool.jar /system/bin/app_process /data/local/tmp MtkDirectTool set g_disp__disp_back_light {} 3' >/dev/null 2>&1",
                v
            );
            let (rc, _, _) = self.shell(&cmd, 3000);
            return rc == 0;
        }
        false
    }

    fn write_volume_fast(&self, v: i32) {
        if let Some(resp) = self.daemon_cmd(&format!("V {}", v)) {
            if resp.starts_with("OK") {
                return;
            }
        }
        // Fast rootless Binder fallback (~68ms, works without Root!)
        let cmd = format!("cmd media_session volume --stream 3 --set {} --show >/dev/null 2>&1", v);
        let (code, _, _) = self.shell(&cmd, 2000);
        if code != 0 && self.ensure_connected() {
            let _ = self.shell(&cmd, 2500);
        }
    }

    fn sync_backlight_settings(&self, v: i32) {
        let cmd = format!(
            "am broadcast -a com.xiaomi.mitv.action.PIC_MODE_CHANGED --ei picmode 7 >/dev/null 2>&1; \
             settings put global picture_backlight {0}; settings put global xiaomi_picture_backlight {0}",
            v
        );
        let _ = self.shell(&cmd, 3000);
    }

    pub fn query_status(&self) -> DeviceStatus {
        let mut st = DeviceStatus::default();
        if !self.ensure_connected() {
            return st;
        }
        st.connected = true;
        self.ensure_jars_deployed();

        // If daemon is already warm, read BL & VOL in ~15ms!
        let mut got_fast = false;
        if let Ok(mut g) = self.daemon.lock() {
            if let Some(ref mut d) = *g {
                if let Some(resp) = d.send_cmd("G") {
                    let mut parts = resp.split_whitespace();
                    if parts.next() == Some("G") {
                        if let Some(Ok(bl)) = parts.next().map(|s| s.parse::<i32>()) {
                            if (0..=100).contains(&bl) {
                                st.backlight = Some(bl);
                                self.cached_bl.store(bl, Ordering::Relaxed);
                            }
                        }
                        if let Some(Ok(vol)) = parts.next().map(|s| s.parse::<i32>()) {
                            if (0..=100).contains(&vol) {
                                st.volume = Some(vol);
                            }
                        }
                        got_fast = st.backlight.is_some() && st.volume.is_some();
                    }
                }
            }
        }

        let mut cmd = source::status_probe();
        if !got_fast {
            cmd.push_str("; \
             echo BL=$(su 1000 -c 'CLASSPATH=/data/local/tmp/MtkDirectTool.jar /system/bin/app_process /data/local/tmp MtkDirectTool get g_disp__disp_back_light' 2>/dev/null | grep -oE '[0-9]+$' | tail -n 1); \
             echo VOL=$(cmd media_session volume --stream 3 --get 2>/dev/null | grep -oE 'volume is [0-9]+' | grep -oE '[0-9]+')");
        }

        let (rc, out, _) = self.shell(&cmd, 4500);
        if rc != 0 {
            return st;
        }

        for raw in out.lines() {
            let line = raw.trim();
            if let Some(v) = line.strip_prefix("BL=") {
                if let Ok(n) = v.trim().parse::<i32>() {
                    if (0..=100).contains(&n) {
                        st.backlight = Some(n);
                        self.cached_bl.store(n, Ordering::Relaxed);
                    }
                }
            } else if let Some(v) = line.strip_prefix("VOL=") {
                if let Ok(n) = v.trim().parse::<i32>() {
                    if (0..=100).contains(&n) {
                        st.volume = Some(n);
                    }
                }
            }
        }

        let (dp, h1, h2) = self
            .cfg
            .lock()
            .map(|c| (c.dp_input, c.hdmi1_input, c.hdmi2_input))
            .unwrap_or((29, 23, 24));

        let last_ext = source::last_input(&out).and_then(|id| map_input_id_to_source(id, dp, h1, h2));
        if let Some(ext) = last_ext {
            self.remember_external_source(ext);
        }

        st.active_source = match parse_focus(&out) {
            Some(Focus::TV) => SignalSource::TvSystem,
            Some(Focus::External) => last_ext.unwrap_or(SignalSource::Unknown),
            None => SignalSource::Unknown,
        };

        // Rootless DDC/CI backlight readout fallback when TV is unrooted and displaying PC input
        if st.backlight.is_none() && st.active_source != SignalSource::TvSystem {
            let hint = self.tv_monitor_hint();
            if let Some(bl) = crate::ddc::get_brightness(&hint) {
                st.backlight = Some(bl);
                self.cached_bl.store(bl, Ordering::Relaxed);
            }
        }

        st
    }

    fn ensure_persistent_shell_locked(&self, guard: &mut Option<PersistentShell>) {
        if let Some(ref mut ps) = *guard {
            if matches!(ps.child.try_wait(), Ok(None)) {
                return;
            }
        }
        *guard = None;
        let addr = self.tv_address();
        if let Ok(mut child) = Command::new(&self.adb_path)
            .args(["-s", &addr, "shell"])
            .stdin(Stdio::piped())
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .creation_flags(CREATE_NO_WINDOW)
            .spawn()
        {
            if let Some(stdin) = child.stdin.take() {
                *guard = Some(PersistentShell { child, stdin });
            } else {
                let _ = child.kill();
                let _ = child.wait();
            }
        }
    }

    fn start_persistent_shell(&self) {
        if let Ok(mut guard) = self.shell.lock() {
            self.ensure_persistent_shell_locked(&mut guard);
        }
    }

    pub fn start_persistent_shell_async(self: &Arc<Self>) {
        let dev = Arc::clone(self);
        std::thread::spawn(move || dev.start_persistent_shell());
    }

    fn stop_persistent_shell(&self) {
        if let Ok(mut guard) = self.shell.lock() {
            if let Some(mut ps) = guard.take() {
                drop(ps.stdin);
                let _ = ps.child.kill();
                let _ = ps.child.wait();
            }
        }
    }

    pub fn stop_persistent_shell_async(self: &Arc<Self>) {
        let dev = Arc::clone(self);
        std::thread::spawn(move || dev.stop_persistent_shell());
    }

    fn send_shell_cmd_fast(self: &Arc<Self>, cmd: String) {
        let dev = Arc::clone(self);
        std::thread::spawn(move || {
            let mut sent = false;
            if let Ok(mut guard) = dev.shell.lock() {
                dev.ensure_persistent_shell_locked(&mut guard);
                if let Some(ps) = guard.as_mut() {
                    let line = format!("{}\n", cmd);
                    if ps.stdin.write_all(line.as_bytes()).is_ok() && ps.stdin.flush().is_ok() {
                        sent = true;
                    } else if let Some(mut failed) = guard.take() {
                        drop(failed.stdin);
                        let _ = failed.child.kill();
                        let _ = failed.child.wait();
                    }
                }
            }
            if !sent {
                let _ = dev.shell(&cmd, 2500);
            }
        });
    }

    pub fn send_tv_key_fast(self: &Arc<Self>, keycode: i32) {
        self.send_shell_cmd_fast(format!("cmd input keyevent {}", keycode));
    }

    pub fn trigger_voice_assistant(self: &Arc<Self>) {
        self.send_shell_cmd_fast(
            "am start-service -n com.xiaomi.voicecontrol/.VoiceControlService -a com.xiaomi.mitv.voice.ONBOARD_MIC_START >/dev/null 2>&1"
                .to_string(),
        );
    }
}
