mod deploy;
mod source;

pub(crate) use source::{parse_focus, Focus, FOCUS_PROBE};

use crate::adb_proto::{self, AdbProtoErr};
use crate::config::{AppConfig, DeviceStatus, PcSource, SignalSource};
use std::io::{BufRead, BufReader, Read, Write};
use std::os::windows::process::CommandExt;
use std::path::{Path, PathBuf};
use std::process::{Child, ChildStdin, Command, Stdio};
use std::sync::atomic::{AtomicBool, AtomicI32, AtomicU64, AtomicU8, Ordering};
use std::sync::{mpsc, Arc, Condvar, Mutex};
use std::time::{Duration, Instant};
use windows_sys::Win32::System::Threading::CREATE_NO_WINDOW;

const DAEMON_IDLE_SECS: u64 = 25;
const DAEMON_READY_TIMEOUT_MS: u64 = 2500;
const DAEMON_CMD_TIMEOUT_MS: u64 = 1200;
const PERSISTENT_SHELL_WRITE_TIMEOUT_MS: u64 = 1200;
const MAX_ADB_OUTPUT_BYTES: u64 = 4 * 1024 * 1024;
const FAST_SHELL_QUEUE_CAP: usize = 32;

/// Minimum backlight floor (1%) so dragging the slider or stepping down never blacks out the panel.
pub const MIN_BACKLIGHT: i32 = 1;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum DeviceState {
    Device,
    Unauthorized,
    Offline,
    Unknown,
}

impl DeviceState {
    fn as_str(self) -> &'static str {
        match self {
            DeviceState::Device => "device",
            DeviceState::Unauthorized => "unauthorized",
            DeviceState::Offline => "offline",
            DeviceState::Unknown => "unknown",
        }
    }
}

fn parse_device_state(out: &str, err: &str) -> DeviceState {
    let out_trim = out.trim().to_ascii_lowercase();
    if out_trim == "device" {
        return DeviceState::Device;
    }
    let combined = format!("{} {}", out_trim, err.trim().to_ascii_lowercase());
    if combined.contains("unauthorized") {
        DeviceState::Unauthorized
    } else if combined.contains("offline") {
        DeviceState::Offline
    } else {
        DeviceState::Unknown
    }
}

fn connect_succeeded_text(out: &str, err: &str) -> bool {
    let combined = format!("{} {}", out, err).to_ascii_lowercase();
    combined.contains("connected to") || combined.contains("already connected")
}

/// Internal seam separating ADB transport execution from `DeviceController` business logic.
/// Two adapters exist: `LiveAdbTransport` (production 5037 + `adb.exe`) and `FakeAdbTransport` (tests).
trait AdbTransport: Send + Sync {
    fn query_state(&self, addr: &str, timeout_ms: u64) -> DeviceState;
    fn connect_raw(&self, addr: &str, timeout_ms: u64) -> (String, String);
    fn disconnect_raw(&self, addr: &str, timeout_ms: u64);
    fn shell_at(&self, addr: &str, cmd: &str, timeout_ms: u64) -> (i32, String, String);
    fn run_adb(&self, args: &[&str], timeout_ms: u64) -> (i32, String, String);
}

struct LiveAdbTransport {
    adb_path: PathBuf,
    starting_server: Mutex<()>,
}

impl LiveAdbTransport {
    fn new(adb_path: PathBuf) -> Self {
        Self {
            adb_path,
            starting_server: Mutex::new(()),
        }
    }

    /// Starts the local ADB server with `Stdio::null()` so the long-lived `adb fork-server server`
    /// grandchild never inherits piped stdout/stderr handles from a subsequent `run_adb` call.
    fn ensure_server_started_null(&self) -> bool {
        if !self.adb_path.exists() {
            return false;
        }
        let Ok(_guard) = self.starting_server.lock() else {
            return false;
        };
        let Ok(mut child) = Command::new(&self.adb_path)
            .arg("start-server")
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .creation_flags(CREATE_NO_WINDOW)
            .spawn()
        else {
            return false;
        };
        wait_child_bounded(&mut child, 4000) == Some(0)
    }
}

fn wait_child_bounded(child: &mut Child, timeout_ms: u64) -> Option<i32> {
    let deadline = Instant::now() + Duration::from_millis(timeout_ms);
    loop {
        match child.try_wait() {
            Ok(Some(status)) => return status.code(),
            Ok(None) => {
                if Instant::now() >= deadline {
                    let _ = child.kill();
                    let _ = child.wait();
                    return None;
                }
                std::thread::sleep(Duration::from_millis(12));
            }
            Err(_) => return None,
        }
    }
}

fn run_adb_process(adb_path: &Path, args: &[&str], timeout_ms: u64) -> (i32, String, String) {
    if !adb_path.exists() {
        diag_log!("ADB", "adb.exe not found at {}", adb_path.display());
        return (-1, String::new(), "adb.exe not found".to_string());
    }
    let mut child = match Command::new(adb_path)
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

    let (out_tx, out_rx) = mpsc::sync_channel::<String>(1);
    let (err_tx, err_rx) = mpsc::sync_channel::<String>(1);
    let mut stdout = child.stdout.take();
    let mut stderr = child.stderr.take();
    std::thread::spawn(move || {
        let mut buf = Vec::new();
        if let Some(ref mut s) = stdout {
            let _ = s.take(MAX_ADB_OUTPUT_BYTES).read_to_end(&mut buf);
        }
        let _ = out_tx.send(String::from_utf8_lossy(&buf).into_owned());
    });
    std::thread::spawn(move || {
        let mut buf = Vec::new();
        if let Some(ref mut s) = stderr {
            let _ = s.take(MAX_ADB_OUTPUT_BYTES).read_to_end(&mut buf);
        }
        let _ = err_tx.send(String::from_utf8_lossy(&buf).into_owned());
    });

    let wait_res = wait_child_bounded(&mut child, timeout_ms);
    let (code, timed_out) = match wait_res {
        Some(c) => (c, false),
        None => (-1, true),
    };

    // Bounded pipe drain prevents hanging permanently if a Windows grandchild (e.g. fork-server)
    // inherited the stdout/stderr write handle.
    let drain_timeout = if timed_out {
        Duration::from_millis(80)
    } else {
        Duration::from_millis(250)
    };
    let out_str = out_rx.recv_timeout(drain_timeout).unwrap_or_default();
    let err_str = err_rx.recv_timeout(drain_timeout).unwrap_or_default();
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

impl AdbTransport for LiveAdbTransport {
    fn query_state(&self, addr: &str, timeout_ms: u64) -> DeviceState {
        match adb_proto::get_state(addr, timeout_ms) {
            Ok(st) => parse_device_state(&st, ""),
            Err(AdbProtoErr::Fail(msg)) => parse_device_state("", &msg),
            Err(AdbProtoErr::Timeout) => DeviceState::Unknown,
            Err(AdbProtoErr::ServerUnavailable) => {
                if self.ensure_server_started_null() {
                    match adb_proto::get_state(addr, timeout_ms) {
                        Ok(st) => return parse_device_state(&st, ""),
                        Err(AdbProtoErr::Fail(msg)) => return parse_device_state("", &msg),
                        Err(AdbProtoErr::Timeout) => return DeviceState::Unknown,
                        Err(_) => {}
                    }
                }
                let (_, out, err) = self.run_adb(&["-s", addr, "get-state"], timeout_ms);
                parse_device_state(&out, &err)
            }
            Err(_) => {
                let (_, out, err) = self.run_adb(&["-s", addr, "get-state"], timeout_ms);
                parse_device_state(&out, &err)
            }
        }
    }

    fn connect_raw(&self, addr: &str, timeout_ms: u64) -> (String, String) {
        match adb_proto::connect(addr, timeout_ms) {
            Ok(out) => (out, String::new()),
            Err(AdbProtoErr::Fail(msg)) => (String::new(), msg),
            Err(AdbProtoErr::Timeout) => {
                diag_log!("ADB", "5037 connect {} timed out ({}ms)", addr, timeout_ms);
                (String::new(), "timeout".to_string())
            }
            Err(AdbProtoErr::ServerUnavailable) => {
                if self.ensure_server_started_null() {
                    match adb_proto::connect(addr, timeout_ms) {
                        Ok(out) => return (out, String::new()),
                        Err(AdbProtoErr::Fail(msg)) => return (String::new(), msg),
                        Err(AdbProtoErr::Timeout) => return (String::new(), "timeout".to_string()),
                        Err(_) => {}
                    }
                }
                let (_, out, err) = self.run_adb(&["connect", addr], timeout_ms);
                (out, err)
            }
            Err(_) => {
                let (_, out, err) = self.run_adb(&["connect", addr], timeout_ms);
                (out, err)
            }
        }
    }

    fn disconnect_raw(&self, addr: &str, timeout_ms: u64) {
        // When the local ADB server isn't running (`ServerUnavailable`), there are no
        // connections to disconnect; never fall back to piped `adb.exe disconnect`,
        // which would cold-start `adb fork-server` with inherited stdout/stderr pipes.
        if matches!(adb_proto::disconnect(addr, timeout_ms), Err(AdbProtoErr::Io(_))) {
            let _ = self.run_adb(&["disconnect", addr], timeout_ms);
        }
    }

    fn shell_at(&self, addr: &str, cmd: &str, timeout_ms: u64) -> (i32, String, String) {
        if !addr.is_empty() {
            let mut tried_start = false;
            loop {
                match adb_proto::shell_v2(addr, cmd, timeout_ms) {
                    Ok(res) => return res,
                    Err(AdbProtoErr::Fail(msg)) => {
                        let lower = msg.to_ascii_lowercase();
                        if lower.contains("not found")
                            || lower.contains("offline")
                            || lower.contains("closed")
                            || lower.contains("unauthorized")
                        {
                            return (-1, String::new(), msg);
                        }
                        // Older adb server without shell,v2 support -> fall back to adb.exe
                        break;
                    }
                    Err(AdbProtoErr::Timeout) => {
                        diag_log!("ADB", "5037 shell timed out ({}ms)", timeout_ms);
                        return (-1, String::new(), "timeout".to_string());
                    }
                    Err(AdbProtoErr::IncompleteShell(reason)) => {
                        diag_log!("ADB", "5037 shell interrupted: {}", reason);
                        return (-1, String::new(), reason);
                    }
                    Err(AdbProtoErr::ServerUnavailable) if !tried_start => {
                        tried_start = true;
                        if self.ensure_server_started_null() {
                            continue;
                        }
                        break;
                    }
                    Err(AdbProtoErr::ServerUnavailable) | Err(AdbProtoErr::Io(_)) => break,
                }
            }
        }
        self.run_adb(&["-s", addr, "shell", cmd], timeout_ms)
    }

    fn run_adb(&self, args: &[&str], timeout_ms: u64) -> (i32, String, String) {
        run_adb_process(&self.adb_path, args, timeout_ms)
    }
}

struct PersistentShell {
    id: u64,
    child: Arc<Mutex<Option<Child>>>,
    stdin: ChildStdin,
    gen: u64,
}

impl PersistentShell {
    fn is_running(&self) -> bool {
        self.child
            .lock()
            .ok()
            .and_then(|mut g| g.as_mut().map(|c| matches!(c.try_wait(), Ok(None))))
            .unwrap_or(false)
    }

    fn kill_and_wait(self) {
        drop(self.stdin);
        let child_opt = self.child.lock().ok().and_then(|mut g| g.take());
        if let Some(mut child) = child_opt {
            let _ = child.kill();
            let _ = child.wait();
        }
    }
}

struct TrackedChild {
    gen: u64,
    id: u64,
    child: Arc<Mutex<Option<Child>>>,
}

fn kill_tracked_child(handle: Option<Arc<Mutex<Option<Child>>>>) -> bool {
    if let Some(child_arc) = handle {
        if let Ok(mut cg) = child_arc.lock() {
            if let Some(mut child) = cg.take() {
                let _ = child.kill();
                let _ = child.wait();
                return true;
            }
        }
    }
    false
}

/// Kills and reaps the tracked shell child ONLY when its creation generation is strictly older
/// than `before_gen`, preventing a delayed async stop from killing a newly started generation.
fn kill_shared_child_before_gen(slot: &Mutex<Option<TrackedChild>>, before_gen: u64) -> bool {
    let handle = slot.lock().ok().and_then(|mut g| {
        if g.as_ref().is_some_and(|t| t.gen < before_gen) {
            g.take().map(|t| t.child)
        } else {
            None
        }
    });
    kill_tracked_child(handle)
}

/// Kills and reaps the tracked shell child ONLY when its unique instance id equals `target_id`.
fn kill_shared_child_by_id(slot: &Mutex<Option<TrackedChild>>, target_id: u64) -> bool {
    let handle = slot.lock().ok().and_then(|mut g| {
        if g.as_ref().is_some_and(|t| t.id == target_id) {
            g.take().map(|t| t.child)
        } else {
            None
        }
    });
    kill_tracked_child(handle)
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum PersistentWriteErr {
    Timeout,
    Io,
}

struct WatchdogState {
    active: Option<(u64, u64, Instant)>,
    next_token: u64,
    last_timed_out_token: u64,
    shutdown: bool,
}

struct WatchdogInner {
    state: Mutex<WatchdogState>,
    cv: Condvar,
    timeout: Duration,
}

/// Lightweight reusable single-thread watchdog that stays parked on a Condvar (0% idle CPU)
/// and fires `on_timeout(target_id)` if an armed persistent-shell stdin write stalls past `timeout`.
struct ShellWriteWatchdog {
    inner: Arc<WatchdogInner>,
}

impl ShellWriteWatchdog {
    fn new(timeout: Duration, on_timeout: Arc<dyn Fn(u64) + Send + Sync>) -> Self {
        let inner = Arc::new(WatchdogInner {
            state: Mutex::new(WatchdogState {
                active: None,
                next_token: 0,
                last_timed_out_token: 0,
                shutdown: false,
            }),
            cv: Condvar::new(),
            timeout,
        });
        let loop_inner = Arc::clone(&inner);
        std::thread::spawn(move || {
            let mut st = match loop_inner.state.lock() {
                Ok(g) => g,
                Err(_) => return,
            };
            loop {
                if st.shutdown {
                    return;
                }
                let Some((token, target_id, deadline)) = st.active else {
                    st = match loop_inner.cv.wait(st) {
                        Ok(g) => g,
                        Err(_) => return,
                    };
                    continue;
                };
                let now = Instant::now();
                if now < deadline {
                    st = match loop_inner.cv.wait_timeout(st, deadline - now) {
                        Ok((g, _)) => g,
                        Err(_) => return,
                    };
                    continue;
                }
                st.active = None;
                st.last_timed_out_token = token;
                // Release watchdog lock before invoking kill/wait so disarm() never stalls.
                drop(st);
                on_timeout(target_id);
                st = match loop_inner.state.lock() {
                    Ok(g) => g,
                    Err(_) => return,
                };
            }
        });
        Self { inner }
    }

    fn arm(&self, target_id: u64) -> u64 {
        let Ok(mut st) = self.inner.state.lock() else {
            return 0;
        };
        st.next_token = st.next_token.wrapping_add(1).max(1);
        let token = st.next_token;
        st.active = Some((token, target_id, Instant::now() + self.inner.timeout));
        self.inner.cv.notify_one();
        token
    }

    fn disarm(&self, token: u64) -> bool {
        let Ok(mut st) = self.inner.state.lock() else {
            return false;
        };
        if st.active.is_some_and(|(t, _, _)| t == token) {
            st.active = None;
        }
        st.last_timed_out_token == token
    }
}

impl Drop for ShellWriteWatchdog {
    fn drop(&mut self) {
        if let Ok(mut st) = self.inner.state.lock() {
            st.shutdown = true;
            st.active = None;
            self.inner.cv.notify_one();
        }
    }
}

fn write_line_with_watchdog<W: Write>(
    writer: &mut W,
    line: &str,
    watchdog: &ShellWriteWatchdog,
    target_id: u64,
) -> Result<(), PersistentWriteErr> {
    let token = watchdog.arm(target_id);
    let io_ok = writer.write_all(line.as_bytes()).is_ok() && writer.flush().is_ok();
    let timed_out = watchdog.disarm(token);
    if timed_out {
        Err(PersistentWriteErr::Timeout)
    } else if io_ok {
        Ok(())
    } else {
        Err(PersistentWriteErr::Io)
    }
}

const DAEMON_FAIL_BACKOFF_SECS: u64 = 60;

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

#[derive(Default)]
struct SliderQueue {
    backlight: Option<i32>,
    volume: Option<i32>,
    sync_backlight: Option<i32>,
    warm: bool,
    step_bl_delta: i32,
    stop_daemon: bool,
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

pub struct DeviceController {
    adb_path: PathBuf,
    assets_dir: PathBuf,
    cfg: Arc<Mutex<AppConfig>>,
    transport: Arc<dyn AdbTransport>,
    shell: Mutex<Option<PersistentShell>>,
    shell_child: Mutex<Option<TrackedChild>>,
    shell_child_seq: AtomicU64,
    shell_enabled: AtomicBool,
    shell_gen: AtomicU64,
    fast_cmd_tx: Mutex<Option<mpsc::SyncSender<(u64, String)>>>,
    daemon: Mutex<Option<DaemonProc>>,
    daemon_child: Mutex<Option<Arc<Mutex<Option<Child>>>>>,
    daemon_alive: AtomicBool,
    daemon_backoff: Mutex<Option<(String, Instant)>>,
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
        let transport: Arc<dyn AdbTransport> = Arc::new(LiveAdbTransport::new(adb_path.clone()));
        Self::with_transport(adb_path, assets_dir, cfg, transport)
    }

    fn with_transport(
        adb_path: PathBuf,
        assets_dir: PathBuf,
        cfg: Arc<Mutex<AppConfig>>,
        transport: Arc<dyn AdbTransport>,
    ) -> Self {
        Self {
            adb_path,
            assets_dir,
            cfg,
            transport,
            shell: Mutex::new(None),
            shell_child: Mutex::new(None),
            shell_child_seq: AtomicU64::new(0),
            shell_enabled: AtomicBool::new(false),
            shell_gen: AtomicU64::new(0),
            fast_cmd_tx: Mutex::new(None),
            daemon: Mutex::new(None),
            daemon_child: Mutex::new(None),
            daemon_alive: AtomicBool::new(false),
            daemon_backoff: Mutex::new(None),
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
        self.clear_daemon_backoff();
        self.daemon_fail_logged.store(false, Ordering::Relaxed);
        self.stop_daemon_now();
    }

    fn is_daemon_backed_off(&self, addr: &str, now: Instant) -> bool {
        if let Ok(g) = self.daemon_backoff.lock() {
            if let Some((ref backed_addr, until)) = *g {
                return backed_addr.eq_ignore_ascii_case(addr.trim()) && now < until;
            }
        }
        false
    }

    fn record_daemon_unavailable(&self, addr: &str, now: Instant) {
        if let Ok(mut g) = self.daemon_backoff.lock() {
            *g = Some((
                addr.trim().to_string(),
                now + Duration::from_secs(DAEMON_FAIL_BACKOFF_SECS),
            ));
        }
    }

    fn clear_daemon_backoff(&self) {
        if let Ok(mut g) = self.daemon_backoff.lock() {
            *g = None;
        }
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

    fn clear_daemon_locked(&self, guard: &mut Option<DaemonProc>) {
        self.daemon_alive.store(false, Ordering::Release);
        if let Ok(mut ch) = self.daemon_child.lock() {
            *ch = None;
        }
        if let Some(d) = guard.take() {
            d.shutdown();
        }
    }

    pub fn stop_daemon_now(&self) {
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
        self.transport.run_adb(args, timeout_ms)
    }

    pub fn shell(&self, cmd: &str, timeout_ms: u64) -> (i32, String, String) {
        self.shell_at(&self.tv_address(), cmd, timeout_ms)
    }

    pub(crate) fn shell_at(&self, addr: &str, cmd: &str, timeout_ms: u64) -> (i32, String, String) {
        self.transport.shell_at(addr, cmd, timeout_ms)
    }

    fn query_device_state(&self, addr: &str, timeout_ms: u64) -> DeviceState {
        self.transport.query_state(addr, timeout_ms)
    }

    fn adb_connect_raw(&self, addr: &str, timeout_ms: u64) -> (String, String) {
        self.transport.connect_raw(addr, timeout_ms)
    }

    fn adb_disconnect_raw(&self, addr: &str, timeout_ms: u64) {
        self.transport.disconnect_raw(addr, timeout_ms);
    }

    pub(crate) fn disconnect_addr(&self, addr: &str) {
        self.adb_disconnect_raw(addr, 1000);
    }

    pub(crate) fn is_device_online(&self, addr: &str) -> bool {
        !addr.trim().is_empty() && self.query_device_state(addr, 600) == DeviceState::Device
    }

    /// Polls `get-state` briefly after `adb connect` so wireless ADB has time to finish
    /// its asynchronous handshake from `offline` -> `device` instead of failing at 0ms.
    fn wait_until_device(&self, addr: &str, max_wait_ms: u64) -> DeviceState {
        let deadline = Instant::now() + Duration::from_millis(max_wait_ms);
        loop {
            let rem_ms = deadline.saturating_duration_since(Instant::now()).as_millis() as u64;
            let st = self.query_device_state(addr, rem_ms.clamp(250, 1000));
            if matches!(st, DeviceState::Device | DeviceState::Unauthorized)
                || Instant::now() >= deadline
            {
                return st;
            }
            std::thread::sleep(Duration::from_millis(120));
        }
    }

    /// Lightweight one-shot ADB probe used by LAN scanning: disconnects failed/unauthorized
    /// candidates so unreachable or proxy-intercepted IPs never accumulate as zombies in ADB server.
    pub(crate) fn probe_adb_addr(&self, addr: &str) -> bool {
        if self.query_device_state(addr, 800) == DeviceState::Device {
            return true;
        }
        let (out, err) = self.adb_connect_raw(addr, 2000);
        if connect_succeeded_text(&out, &err) {
            let st = self.wait_until_device(addr, 450);
            if st == DeviceState::Device {
                return true;
            }
            self.adb_disconnect_raw(addr, 800);
            diag_log!("ADB", "probe {} post-state={} (disconnected)", addr, st.as_str());
            return false;
        }
        let combined = format!("{} {}", out, err).to_ascii_lowercase();
        if combined.contains("authenticate") || combined.contains("timeout") {
            self.adb_disconnect_raw(addr, 800);
        }
        false
    }

    pub fn test_connect(&self, addr: &str) -> bool {
        if self.query_device_state(addr, 1500) == DeviceState::Device {
            return true;
        }
        let (out, err) = self.adb_connect_raw(addr, 3500);
        if connect_succeeded_text(&out, &err) {
            let st2 = self.wait_until_device(addr, 800);
            if st2 == DeviceState::Device {
                return true;
            }
            // Stale half-open / `offline` socket in ADB server: disconnect and retry once cleanly.
            // Never disconnect-retry on `unauthorized`, which would dismiss/re-prompt the TV pairing dialog.
            if st2 != DeviceState::Unauthorized {
                diag_log!(
                    "ADB",
                    "connect {} post-state={}, retrying after disconnect",
                    addr,
                    st2.as_str()
                );
                self.adb_disconnect_raw(addr, 1200);
                let (out2, err2) = self.adb_connect_raw(addr, 3000);
                if connect_succeeded_text(&out2, &err2) {
                    let st3 = self.wait_until_device(addr, 800);
                    if st3 == DeviceState::Device {
                        return true;
                    }
                    diag_log!("ADB", "connect {} retry post-state={}", addr, st3.as_str());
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
        if self.query_device_state(&addr, 1500) == DeviceState::Device {
            let (rc, echo_out, _) = self.shell_at(&addr, "echo ok", 2000);
            if rc == 0 && echo_out.trim() == "ok" {
                return true;
            }
        }
        self.adb_disconnect_raw(&addr, 1500);
        let (out, err) = self.adb_connect_raw(&addr, 3500);
        if connect_succeeded_text(&out, &err) {
            return self.wait_until_device(&addr, 800) == DeviceState::Device;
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
        if let Some(ref d) = *guard {
            if d.is_running() {
                return true;
            }
        }
        // Always clear `daemon_alive` when dropping an exited child so the idle timer never spins at 1ms.
        self.clear_daemon_locked(guard);
        if !self.adb_path.exists() {
            return false;
        }
        let addr = self.tv_address();
        if self.is_daemon_backed_off(&addr, Instant::now()) {
            return false;
        }
        if self.query_device_state(&addr, 600) != DeviceState::Device {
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
            self.clear_daemon_backoff();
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
            self.record_daemon_unavailable(&addr, Instant::now());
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
        // Retry once after restarting dead/timed-out pipe
        self.clear_daemon_locked(&mut guard);
        if self.start_daemon_locked(&mut guard) {
            if let Some(ref mut d) = *guard {
                if let Some(resp) = d.send_cmd(cmd) {
                    return Some(resp);
                }
            }
            self.clear_daemon_locked(&mut guard);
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
                    let wait_dur = compute_slider_idle_wait(
                        pending_bl_sync,
                        self.daemon_alive.load(Ordering::Acquire),
                        self.keep_warm.load(Ordering::Acquire),
                        last_activity,
                    );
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
                    self.clear_daemon_locked(&mut g);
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
                        if let (Some(bl), _) = parse_daemon_get_reply(&resp) {
                            cur = bl;
                            self.cached_bl.store(bl, Ordering::Relaxed);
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
                // Cancel any stale hotkey-scheduled sync so an older level cannot overwrite a live drag.
                pending_bl_sync = None;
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
                    self.clear_daemon_locked(&mut g);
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
        // Fallback if MiTVDaemon & DDC/CI both unavailable (rooted MTK direct tool).
        // Skip spawning `su 1000` on every slider tick when rootless backoff is active for this device.
        let addr = self.tv_address();
        if !self.is_daemon_backed_off(&addr, Instant::now()) && self.ensure_connected() {
            let cmd = format!(
                "su 1000 -c 'CLASSPATH=/data/local/tmp/MtkDirectTool.jar /system/bin/app_process /data/local/tmp MtkDirectTool set g_disp__disp_back_light {} 3' >/dev/null 2>&1",
                v
            );
            let (rc, _, _) = self.shell(&cmd, 3000);
            if rc == 0 {
                return true;
            }
            self.record_daemon_unavailable(&addr, Instant::now());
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
                    let (bl, vol) = parse_daemon_get_reply(&resp);
                    if let Some(bl) = bl {
                        st.backlight = Some(bl);
                        self.cached_bl.store(bl, Ordering::Relaxed);
                    }
                    if let Some(vol) = vol {
                        st.volume = Some(vol);
                    }
                    got_fast = st.backlight.is_some() && st.volume.is_some();
                } else {
                    self.clear_daemon_locked(&mut g);
                }
            }
        }

        let mut cmd = source::status_probe();
        if !got_fast {
            cmd.push_str("; \
             echo BL=$(su 1000 -c 'CLASSPATH=/data/local/tmp/MtkDirectTool.jar /system/bin/app_process /data/local/tmp MtkDirectTool get g_disp__disp_back_light' 2>/dev/null | grep -oE '[0-9]+$' | tail -n 1); \
             echo VOL=$(cmd media_session volume --stream 3 --get 2>/dev/null | grep -oE 'volume is [0-9]+' | grep -oE '[0-9]+')");
        }

        let (rc, out, err) = self.shell(&cmd, 4500);
        if rc != 0 {
            if rc < 0 {
                // Local ADB server had a stale `device` cache while the live transport failed.
                diag_log!("ADB", "query_status transport failure rc={} err={}", rc, err.trim());
                st.connected = false;
            }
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

    fn clear_persistent_shell_locked(&self, guard: &mut Option<PersistentShell>) {
        if let Some(ps) = guard.take() {
            if let Ok(mut ch) = self.shell_child.lock() {
                if ch.as_ref().is_some_and(|t| t.id == ps.id) {
                    *ch = None;
                }
            }
            ps.kill_and_wait();
        }
    }

    fn ensure_persistent_shell_locked(&self, guard: &mut Option<PersistentShell>, expected_gen: u64) -> bool {
        if !self.shell_enabled.load(Ordering::Acquire)
            || self.shell_gen.load(Ordering::Acquire) != expected_gen
        {
            return false;
        }
        if let Some(ref ps) = *guard {
            if ps.gen == expected_gen && ps.is_running() {
                return true;
            }
        }
        self.clear_persistent_shell_locked(guard);
        let addr = self.tv_address();
        if addr.is_empty() || !self.adb_path.exists() {
            return false;
        }
        if let Ok(mut child) = Command::new(&self.adb_path)
            .args(["-s", &addr, "shell"])
            .stdin(Stdio::piped())
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .creation_flags(CREATE_NO_WINDOW)
            .spawn()
        {
            if let Some(stdin) = child.stdin.take() {
                // Re-check lifecycle generation before publishing so a concurrent stop never leaks a child.
                if !self.shell_enabled.load(Ordering::Acquire)
                    || self.shell_gen.load(Ordering::Acquire) != expected_gen
                {
                    drop(stdin);
                    let _ = child.kill();
                    let _ = child.wait();
                    return false;
                }
                let child_id = self
                    .shell_child_seq
                    .fetch_add(1, Ordering::AcqRel)
                    .wrapping_add(1);
                let child_arc = Arc::new(Mutex::new(Some(child)));
                if let Ok(mut ch) = self.shell_child.lock() {
                    *ch = Some(TrackedChild {
                        gen: expected_gen,
                        id: child_id,
                        child: Arc::clone(&child_arc),
                    });
                }
                *guard = Some(PersistentShell {
                    id: child_id,
                    child: child_arc,
                    stdin,
                    gen: expected_gen,
                });
                return true;
            } else {
                let _ = child.kill();
                let _ = child.wait();
            }
        }
        false
    }

    fn dispatch_fast_cmd(
        &self,
        cmd_gen: u64,
        line_cmd: &str,
        watchdog: &ShellWriteWatchdog,
    ) -> bool {
        if !self.shell_enabled.load(Ordering::Acquire)
            || self.shell_gen.load(Ordering::Acquire) != cmd_gen
        {
            return false;
        }
        let mut sent = false;
        if let Ok(mut guard) = self.shell.lock() {
            if self.ensure_persistent_shell_locked(&mut guard, cmd_gen) {
                if let Some(ps) = guard.as_mut() {
                    let line = format!("{}\n", line_cmd);
                    match write_line_with_watchdog(&mut ps.stdin, &line, watchdog, ps.id) {
                        Ok(()) => {
                            sent = true;
                        }
                        Err(err) => {
                            diag_log!(
                                "ADB",
                                "persistent shell write {} (gen={}, id={}), tearing down and falling back to one-shot",
                                match err {
                                    PersistentWriteErr::Timeout => "timed out",
                                    PersistentWriteErr::Io => "failed",
                                },
                                cmd_gen,
                                ps.id
                            );
                            self.clear_persistent_shell_locked(&mut guard);
                        }
                    }
                }
            }
        }
        if !sent
            && self.shell_enabled.load(Ordering::Acquire)
            && self.shell_gen.load(Ordering::Acquire) == cmd_gen
        {
            let _ = self.shell(line_cmd, 2500);
            return true;
        }
        sent
    }

    fn ensure_fast_cmd_worker(self: &Arc<Self>) -> Option<mpsc::SyncSender<(u64, String)>> {
        let mut slot = self.fast_cmd_tx.lock().ok()?;
        if let Some(ref existing) = *slot {
            return Some(existing.clone());
        }
        let (tx, rx) = mpsc::sync_channel::<(u64, String)>(FAST_SHELL_QUEUE_CAP);
        let dev = Arc::clone(self);
        std::thread::spawn(move || {
            let kill_dev = Arc::clone(&dev);
            let watchdog = ShellWriteWatchdog::new(
                Duration::from_millis(PERSISTENT_SHELL_WRITE_TIMEOUT_MS),
                Arc::new(move |target_id| {
                    let _ = kill_shared_child_by_id(&kill_dev.shell_child, target_id);
                }),
            );
            while let Ok((cmd_gen, line_cmd)) = rx.recv() {
                let _ = dev.dispatch_fast_cmd(cmd_gen, &line_cmd, &watchdog);
            }
        });
        *slot = Some(tx.clone());
        Some(tx)
    }

    pub fn start_persistent_shell_async(self: &Arc<Self>) {
        // Flip lifecycle state synchronously on the caller thread so stop/start ordering is total
        // and pre-warm the fast-cmd worker thread off the low-level hook path.
        self.shell_enabled.store(true, Ordering::Release);
        let gen = self.shell_gen.fetch_add(1, Ordering::AcqRel).wrapping_add(1);
        let _ = self.ensure_fast_cmd_worker();
        let dev = Arc::clone(self);
        std::thread::spawn(move || {
            if let Ok(mut guard) = dev.shell.lock() {
                let _ = dev.ensure_persistent_shell_locked(&mut guard, gen);
            }
        });
    }

    fn stop_persistent_shell(&self) {
        // Mark disabled & bump generation FIRST, then kill only older generations WITHOUT waiting
        // for `self.shell` so a blocked `stdin.write_all` unblocks immediately!
        self.shell_enabled.store(false, Ordering::Release);
        let stop_gen = self.shell_gen.fetch_add(1, Ordering::AcqRel).wrapping_add(1);
        let _ = kill_shared_child_before_gen(&self.shell_child, stop_gen);
        if let Ok(mut guard) = self.shell.lock() {
            if guard.as_ref().is_some_and(|ps| ps.gen < stop_gen) {
                self.clear_persistent_shell_locked(&mut guard);
            }
        }
    }

    pub fn stop_persistent_shell_async(self: &Arc<Self>) {
        // Synchronously invalidate generation & disable before async kill/reap so queued worker
        // commands or a racing start thread can NEVER respawn an idle `adb.exe shell`, and carry
        // `stop_gen` so a delayed stop thread NEVER kills a newly started next-generation child.
        self.shell_enabled.store(false, Ordering::Release);
        let stop_gen = self.shell_gen.fetch_add(1, Ordering::AcqRel).wrapping_add(1);
        let dev = Arc::clone(self);
        std::thread::spawn(move || {
            let _ = kill_shared_child_before_gen(&dev.shell_child, stop_gen);
            if let Ok(mut guard) = dev.shell.lock() {
                if guard.as_ref().is_some_and(|ps| ps.gen < stop_gen) {
                    dev.clear_persistent_shell_locked(&mut guard);
                }
            }
        });
    }

    /// Dispatches fast key/voice shell commands through the bounded worker thread
    /// without spawning threads or blocking on I/O inside low-level hooks.
    fn send_shell_cmd_fast(self: &Arc<Self>, cmd: String) {
        if !self.shell_enabled.load(Ordering::Acquire) {
            return;
        }
        let gen = self.shell_gen.load(Ordering::Acquire);
        let tx = match self.fast_cmd_tx.try_lock() {
            Ok(slot) => slot.clone(),
            Err(_) => None,
        };
        if let Some(tx) = tx {
            let _ = tx.try_send((gen, cmd));
        }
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

#[cfg(test)]
mod tests {
    use super::*;
    use std::collections::VecDeque;

    struct FakeAdbTransport {
        states: Mutex<VecDeque<DeviceState>>,
        connects: Mutex<VecDeque<(String, String)>>,
        shells: Mutex<VecDeque<(i32, String, String)>>,
        shell_cmds: Mutex<Vec<String>>,
        disconnects: Mutex<Vec<String>>,
    }

    impl FakeAdbTransport {
        fn new(
            states: Vec<DeviceState>,
            connects: Vec<(&str, &str)>,
            shells: Vec<(i32, &str, &str)>,
        ) -> Self {
            Self {
                states: Mutex::new(states.into()),
                connects: Mutex::new(
                    connects
                        .into_iter()
                        .map(|(o, e)| (o.to_string(), e.to_string()))
                        .collect(),
                ),
                shells: Mutex::new(
                    shells
                        .into_iter()
                        .map(|(rc, o, e)| (rc, o.to_string(), e.to_string()))
                        .collect(),
                ),
                shell_cmds: Mutex::new(Vec::new()),
                disconnects: Mutex::new(Vec::new()),
            }
        }
    }

    impl AdbTransport for FakeAdbTransport {
        fn query_state(&self, _addr: &str, _timeout_ms: u64) -> DeviceState {
            self.states
                .lock()
                .unwrap()
                .pop_front()
                .unwrap_or(DeviceState::Unknown)
        }

        fn connect_raw(&self, _addr: &str, _timeout_ms: u64) -> (String, String) {
            self.connects
                .lock()
                .unwrap()
                .pop_front()
                .unwrap_or_else(|| (String::new(), "refused".to_string()))
        }

        fn disconnect_raw(&self, addr: &str, _timeout_ms: u64) {
            self.disconnects.lock().unwrap().push(addr.to_string());
        }

        fn shell_at(&self, _addr: &str, cmd: &str, _timeout_ms: u64) -> (i32, String, String) {
            self.shell_cmds.lock().unwrap().push(cmd.to_string());
            self.shells
                .lock()
                .unwrap()
                .pop_front()
                .unwrap_or((-1, String::new(), "eof".to_string()))
        }

        fn run_adb(&self, _args: &[&str], _timeout_ms: u64) -> (i32, String, String) {
            (-1, String::new(), "not used".to_string())
        }
    }

    fn make_test_controller(fake: Arc<FakeAdbTransport>) -> DeviceController {
        let mut cfg = AppConfig::load(std::env::temp_dir().join("mikvm_adb_unit_nonexistent.ini"));
        let _ = std::fs::remove_file(&cfg.path);
        cfg.tv_address = "192.168.1.200:5555".to_string();
        DeviceController::with_transport(
            PathBuf::from("nonexistent_adb.exe"),
            PathBuf::from("nonexistent_assets"),
            Arc::new(Mutex::new(cfg)),
            fake,
        )
    }

    #[test]
    fn parse_device_state_detects_unauthorized_in_stderr_or_fail() {
        assert_eq!(parse_device_state("device\n", ""), DeviceState::Device);
        assert_eq!(
            parse_device_state("", "device unauthorized.\nThis adb server's $ADB_VENDOR_KEYS"),
            DeviceState::Unauthorized
        );
        assert_eq!(parse_device_state("", "device offline"), DeviceState::Offline);
        assert_eq!(parse_device_state("", "device not found"), DeviceState::Unknown);
    }

    #[test]
    fn test_connect_waits_for_wireless_handshake_and_preserves_unauthorized_prompt() {
        // 1. Transitions offline -> device during handshake without disconnecting
        let fake_ok = Arc::new(FakeAdbTransport::new(
            vec![DeviceState::Offline, DeviceState::Offline, DeviceState::Device],
            vec![("connected to 192.168.1.200:5555", "")],
            vec![],
        ));
        let dev_ok = make_test_controller(Arc::clone(&fake_ok));
        assert!(dev_ok.test_connect("192.168.1.200:5555"));
        assert!(fake_ok.disconnects.lock().unwrap().is_empty());

        // 2. Unauthorized stops immediately without disconnect-retrying (preserves TV dialog)
        let fake_unauth = Arc::new(FakeAdbTransport::new(
            vec![DeviceState::Unknown, DeviceState::Unauthorized],
            vec![("connected to 192.168.1.200:5555", "")],
            vec![],
        ));
        let dev_unauth = make_test_controller(Arc::clone(&fake_unauth));
        assert!(!dev_unauth.test_connect("192.168.1.200:5555"));
        assert!(fake_unauth.disconnects.lock().unwrap().is_empty());
    }

    #[test]
    fn reconnect_force_waits_for_wireless_handshake_instead_of_0ms_fail() {
        let fake = Arc::new(FakeAdbTransport::new(
            vec![DeviceState::Offline, DeviceState::Offline, DeviceState::Device],
            vec![("connected to 192.168.1.200:5555", "")],
            vec![],
        ));
        let dev = make_test_controller(Arc::clone(&fake));
        assert!(dev.reconnect_force());
        assert_eq!(fake.disconnects.lock().unwrap().len(), 1);
    }

    #[test]
    fn probe_adb_addr_disconnects_auth_failure_and_timeout_zombies() {
        let fake = Arc::new(FakeAdbTransport::new(
            vec![DeviceState::Unknown, DeviceState::Unknown],
            vec![
                ("failed to authenticate to 192.168.1.50:5555", ""),
                ("", "timeout"),
            ],
            vec![],
        ));
        let dev = make_test_controller(Arc::clone(&fake));
        assert!(!dev.probe_adb_addr("192.168.1.50:5555"));
        assert!(!dev.probe_adb_addr("192.168.1.51:5555"));
        assert_eq!(
            *fake.disconnects.lock().unwrap(),
            vec!["192.168.1.50:5555", "192.168.1.51:5555"]
        );
    }

    #[test]
    fn query_status_clears_connected_when_live_shell_fails_on_stale_cache() {
        let fake = Arc::new(FakeAdbTransport::new(
            vec![DeviceState::Device],
            vec![],
            vec![(-1, "", "timeout")],
        ));
        let dev = make_test_controller(fake);
        let st = dev.query_status();
        assert!(!st.connected);
    }

    #[test]
    fn switch_source_confirms_live_focus_and_updates_auto_pc_source() {
        let fake = Arc::new(FakeAdbTransport::new(
            vec![],
            vec![],
            vec![
                (0, "Starting: Intent", ""),
                (
                    0,
                    "SRC=23\nDisplay #0:\nmCurrentFocus=Window{u0 com.xiaomi.mitv.tvplayer/.ExternalSourceActivity}",
                    "",
                ),
            ],
        ));
        let dev = make_test_controller(fake);
        assert_eq!(dev.resolve_pc_source(), SignalSource::Dp);
        dev.switch_source("192.168.1.200:5555", SignalSource::Hdmi1)
            .expect("HDMI1 switch should confirm");
        assert_eq!(dev.resolve_pc_source(), SignalSource::Hdmi1);
    }

    #[test]
    fn clearing_dead_daemon_resets_daemon_alive_and_prevents_1ms_idle_spin() {
        let fake = Arc::new(FakeAdbTransport::new(vec![], vec![], vec![]));
        let dev = make_test_controller(fake);
        dev.daemon_alive.store(true, Ordering::Release);
        {
            let mut g = dev.daemon.lock().unwrap();
            dev.clear_daemon_locked(&mut g);
        }
        assert!(!dev.daemon_alive.load(Ordering::Acquire));
        let old = Instant::now() - Duration::from_secs(DAEMON_IDLE_SECS + 10);
        assert_eq!(
            compute_slider_idle_wait(None, dev.daemon_alive.load(Ordering::Acquire), false, old),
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
        assert!(!dev.is_daemon_backed_off("192.168.1.200:5555", now));

        dev.record_daemon_unavailable("192.168.1.200:5555", now);
        assert!(dev.is_daemon_backed_off("192.168.1.200:5555", now + Duration::from_secs(10)));
        // Different TV address is NOT blocked by the old address's negative cache
        assert!(!dev.is_daemon_backed_off("192.168.1.201:5555", now + Duration::from_secs(10)));
        // Expired backoff allows retry
        assert!(!dev.is_daemon_backed_off(
            "192.168.1.200:5555",
            now + Duration::from_secs(DAEMON_FAIL_BACKOFF_SECS + 1)
        ));

        dev.reset_stale_connections();
        assert!(!dev.is_daemon_backed_off("192.168.1.200:5555", now + Duration::from_secs(1)));
    }

    #[test]
    fn persistent_shell_rejects_stale_generation_after_stop() {
        let fake = Arc::new(FakeAdbTransport::new(vec![], vec![], vec![]));
        let dev = Arc::new(make_test_controller(fake));
        dev.shell_enabled.store(true, Ordering::Release);
        let g1 = dev.shell_gen.fetch_add(1, Ordering::AcqRel).wrapping_add(1);
        dev.stop_persistent_shell();
        assert!(!dev.shell_enabled.load(Ordering::Acquire));
        let mut guard = dev.shell.lock().unwrap();
        assert!(!dev.ensure_persistent_shell_locked(&mut guard, g1));
        assert!(guard.is_none());
    }

    fn spawn_sleeping_stdin_child() -> Option<(Child, ChildStdin)> {
        let mut child = Command::new("powershell.exe")
            .args([
                "-NoProfile",
                "-NonInteractive",
                "-Command",
                "Start-Sleep -Seconds 20",
            ])
            .stdin(Stdio::piped())
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .creation_flags(CREATE_NO_WINDOW)
            .spawn()
            .ok()?;
        let stdin = child.stdin.take()?;
        Some((child, stdin))
    }

    #[test]
    fn persistent_shell_write_watchdog_times_out_kills_hung_child_and_falls_back_to_oneshot() {
        // Part 1: Deterministic blocking writer verifies watchdog fires on timeout with exact id.
        struct BlockingWriter {
            signal: Arc<(Mutex<bool>, Condvar)>,
        }
        impl Write for BlockingWriter {
            fn write(&mut self, _buf: &[u8]) -> std::io::Result<usize> {
                let (lock, cv) = &*self.signal;
                let mut unblocked = lock.lock().unwrap();
                while !*unblocked {
                    unblocked = cv.wait(unblocked).unwrap();
                }
                Err(std::io::Error::new(
                    std::io::ErrorKind::BrokenPipe,
                    "watchdog killed pipe",
                ))
            }
            fn flush(&mut self) -> std::io::Result<()> {
                Ok(())
            }
        }

        let signal = Arc::new((Mutex::new(false), Condvar::new()));
        let killed_ids = Arc::new(Mutex::new(Vec::<u64>::new()));
        let sig_cb = Arc::clone(&signal);
        let ids_cb = Arc::clone(&killed_ids);
        let mock_wd = ShellWriteWatchdog::new(
            Duration::from_millis(60),
            Arc::new(move |id| {
                ids_cb.lock().unwrap().push(id);
                let (lock, cv) = &*sig_cb;
                *lock.lock().unwrap() = true;
                cv.notify_all();
            }),
        );
        let mut writer = BlockingWriter { signal };
        let t0 = Instant::now();
        let res = write_line_with_watchdog(&mut writer, "cmd input keyevent 3\n", &mock_wd, 42);
        assert_eq!(res, Err(PersistentWriteErr::Timeout));
        assert!(t0.elapsed() < Duration::from_secs(2));
        assert_eq!(*killed_ids.lock().unwrap(), vec![42]);

        // Part 2: Real sleeping child whose stdin pipe fills and blocks write_all; watchdog kills
        // the hung child, clears PersistentShell, and dispatch_fast_cmd falls back to one-shot shell.
        let Some((child, stdin)) = spawn_sleeping_stdin_child() else {
            return;
        };
        let fake = Arc::new(FakeAdbTransport::new(
            vec![],
            vec![],
            vec![(0, "ok", "")],
        ));
        let dev = Arc::new(make_test_controller(Arc::clone(&fake)));
        dev.shell_enabled.store(true, Ordering::Release);
        let gen = dev.shell_gen.fetch_add(1, Ordering::AcqRel).wrapping_add(1);
        let child_id = dev
            .shell_child_seq
            .fetch_add(1, Ordering::AcqRel)
            .wrapping_add(1);
        let child_arc = Arc::new(Mutex::new(Some(child)));
        *dev.shell_child.lock().unwrap() = Some(TrackedChild {
            gen,
            id: child_id,
            child: Arc::clone(&child_arc),
        });
        *dev.shell.lock().unwrap() = Some(PersistentShell {
            id: child_id,
            child: child_arc,
            stdin,
            gen,
        });

        let kill_dev = Arc::clone(&dev);
        let real_wd = ShellWriteWatchdog::new(
            Duration::from_millis(120),
            Arc::new(move |target_id| {
                let _ = kill_shared_child_by_id(&kill_dev.shell_child, target_id);
            }),
        );
        // 64 KiB exceeds Windows' 4 KiB anonymous pipe buffer, deterministically blocking write_all.
        let big_cmd = format!("echo {}", "x".repeat(65_536));
        let started = Instant::now();
        assert!(dev.dispatch_fast_cmd(gen, &big_cmd, &real_wd));
        assert!(
            started.elapsed() < Duration::from_secs(3),
            "hung persistent shell write did not unblock via watchdog"
        );
        assert!(dev.shell.lock().unwrap().is_none());
        assert!(dev.shell_child.lock().unwrap().is_none());
        let fallback_cmds = fake.shell_cmds.lock().unwrap();
        assert_eq!(fallback_cmds.len(), 1);
        assert_eq!(fallback_cmds[0], big_cmd);
    }

    #[test]
    fn stale_stop_gen_does_not_kill_newer_persistent_shell_child() {
        let Some((child_new, stdin_new)) = spawn_sleeping_stdin_child() else {
            return;
        };
        let fake = Arc::new(FakeAdbTransport::new(vec![], vec![], vec![]));
        let dev = Arc::new(make_test_controller(fake));

        // Simulate gen=1 started, stop_persistent_shell_async bumped stop_gen=2,
        // and fast start_persistent_shell_async already spawned gen=3 before the old stop thread ran.
        dev.shell_enabled.store(true, Ordering::Release);
        dev.shell_gen.store(3, Ordering::Release);
        let child_id = dev
            .shell_child_seq
            .fetch_add(1, Ordering::AcqRel)
            .wrapping_add(1);
        let child_arc = Arc::new(Mutex::new(Some(child_new)));
        *dev.shell_child.lock().unwrap() = Some(TrackedChild {
            gen: 3,
            id: child_id,
            child: Arc::clone(&child_arc),
        });
        *dev.shell.lock().unwrap() = Some(PersistentShell {
            id: child_id,
            child: Arc::clone(&child_arc),
            stdin: stdin_new,
            gen: 3,
        });

        // Delayed old stop (stop_gen=2) and same-gen (3) must NOT kill gen=3 child!
        assert!(!kill_shared_child_before_gen(&dev.shell_child, 2));
        assert!(!kill_shared_child_before_gen(&dev.shell_child, 3));
        assert!(dev.shell_child.lock().unwrap().is_some());
        assert!(dev.shell.lock().unwrap().as_ref().unwrap().is_running());

        // Newer stop (stop_gen=4) MUST kill and reap gen=3 cleanly.
        assert!(kill_shared_child_before_gen(&dev.shell_child, 4));
        assert!(dev.shell_child.lock().unwrap().is_none());
        assert!(!dev.shell.lock().unwrap().as_ref().unwrap().is_running());

        // Clean up PersistentShell wrapper.
        let mut guard = dev.shell.lock().unwrap();
        dev.clear_persistent_shell_locked(&mut guard);
        assert!(guard.is_none());
    }
}
