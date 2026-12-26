mod server_log;

use crate::adb::DeviceController;
use std::collections::VecDeque;
use std::io::{Read, Write};
use std::net::{Shutdown, TcpListener, TcpStream};
use std::os::windows::process::CommandExt;
use std::path::PathBuf;
use std::process::{Child, Command, Stdio};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Condvar, Mutex};
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};
use windows_sys::Win32::System::Threading::CREATE_NO_WINDOW;

const FALLBACK_SCRCPY_VERSION: &str = "3.3.1";
const REMOTE_SERVER_PATH: &str = "/data/local/tmp/scrcpy-server.jar";
const TCP_WRITE_TIMEOUT_MS: u64 = 1200;
const MAX_WRITE_QUEUE_LEN: usize = 256;
const MAX_MOTION_STEPS_PER_CMD: usize = 128;

// Cached `(server_jar_path, file_size, detected_version)` so repeated connects have 0ms overhead.
static CACHED_SERVER_VER: Mutex<Option<(PathBuf, u64, String)>> = Mutex::new(None);

fn is_valid_version_token(s: &str) -> bool {
    !s.is_empty()
        && s.len() <= 32
        && s.as_bytes()[0].is_ascii_digit()
        && s.bytes()
            .all(|b| b.is_ascii_alphanumeric() || b == b'.' || b == b'-' || b == b'_')
}

fn parse_scrcpy_cli_version(out: &str) -> Option<String> {
    let first = out.lines().next()?.trim();
    let mut parts = first.split_whitespace();
    if !parts.next()?.eq_ignore_ascii_case("scrcpy") {
        return None;
    }
    let ver = parts.next()?.trim();
    if is_valid_version_token(ver) {
        Some(ver.to_string())
    } else {
        None
    }
}

fn parse_server_mismatch_version(out: &str) -> Option<String> {
    let marker = "The server version (";
    let start = out.find(marker)? + marker.len();
    let rest = &out[start..];
    let end = rest.find(')')?;
    let ver = rest[..end].trim();
    if is_valid_version_token(ver) {
        Some(ver.to_string())
    } else {
        None
    }
}

fn probe_scrcpy_version_on_device(dev: &Arc<DeviceController>, tv_addr: &str) -> Option<String> {
    let cmd = format!(
        "CLASSPATH={} app_process / com.genymobile.scrcpy.Server 0.0.0 2>&1",
        REMOTE_SERVER_PATH
    );
    let (_, out, err) = dev.shell_at(tv_addr, &cmd, 2500);
    parse_server_mismatch_version(&out).or_else(|| parse_server_mismatch_version(&err))
}

fn detect_scrcpy_server_version(
    dev: &Arc<DeviceController>,
    tv_addr: &str,
    server_jar_path: &PathBuf,
    local_size: u64,
    force_device_probe: bool,
) -> String {
    if !force_device_probe {
        if let Ok(g) = CACHED_SERVER_VER.lock() {
            if let Some((ref p, sz, ref v)) = *g {
                if p == server_jar_path && sz == local_size {
                    return v.clone();
                }
            }
        }
        // Fast local detection via sibling `scrcpy.exe --version` (~15ms, works for any scrcpy release)
        if let Some(dir) = server_jar_path.parent() {
            let cli = dir.join("scrcpy.exe");
            if cli.exists() {
                if let Ok(out) = Command::new(&cli)
                    .arg("--version")
                    .stdin(Stdio::null())
                    .stdout(Stdio::piped())
                    .stderr(Stdio::piped())
                    .creation_flags(CREATE_NO_WINDOW)
                    .output()
                {
                    let text = String::from_utf8_lossy(&out.stdout);
                    if let Some(ver) = parse_scrcpy_cli_version(&text) {
                        if let Ok(mut g) = CACHED_SERVER_VER.lock() {
                            *g = Some((server_jar_path.clone(), local_size, ver.clone()));
                        }
                        return ver;
                    }
                }
            }
        }
    }

    // Universal fallback: ask deployed `scrcpy-server.jar` directly (works even without scrcpy.exe!)
    if let Some(ver) = probe_scrcpy_version_on_device(dev, tv_addr) {
        if let Ok(mut g) = CACHED_SERVER_VER.lock() {
            *g = Some((server_jar_path.clone(), local_size, ver.clone()));
        }
        return ver;
    }

    FALLBACK_SCRCPY_VERSION.to_string()
}

// ControlMessage types (verified from scrcpy-server 5.0.1 classes.dex)
const TYPE_INJECT_KEYCODE: u8 = 0;
const TYPE_SET_CLIPBOARD: u8 = 9;
const TYPE_UHID_CREATE: u8 = 12;
const TYPE_UHID_INPUT: u8 = 13;
const TYPE_UHID_DESTROY: u8 = 14;

// DeviceMessage types (verified from scrcpy-server 5.0.1 classes.dex)
const DEV_TYPE_CLIPBOARD: u8 = 0;
const DEV_TYPE_ACK_CLIPBOARD: u8 = 1;
const DEV_TYPE_UHID_OUTPUT: u8 = 2;

const UHID_MOUSE_ID: u16 = 1;
const CLIPBOARD_MAX_BYTES: usize = 262_130;

// Official 67-byte HID relative mouse descriptor extracted from scrcpy 5.0.1:
// 5 buttons (1 byte) + X (i8) + Y (i8) + VWheel (i8) + HWheel (i8) = 5-byte HID report
const HID_MOUSE_REPORT_DESC: [u8; 67] = [
    0x05, 0x01, 0x09, 0x02, 0xA1, 0x01, 0x09, 0x01, 0xA1, 0x00, 0x05, 0x09, 0x19, 0x01, 0x29, 0x05,
    0x15, 0x00, 0x25, 0x01, 0x95, 0x05, 0x75, 0x01, 0x81, 0x02, 0x95, 0x01, 0x75, 0x03, 0x81, 0x01,
    0x05, 0x01, 0x09, 0x30, 0x09, 0x31, 0x09, 0x38, 0x15, 0x81, 0x25, 0x7F, 0x75, 0x08, 0x95, 0x03,
    0x81, 0x06, 0x05, 0x0C, 0x0A, 0x38, 0x02, 0x15, 0x81, 0x25, 0x7F, 0x75, 0x08, 0x95, 0x01, 0x81,
    0x06, 0xC0, 0xC0,
];

pub const ACTION_DOWN: u8 = 0;
pub const ACTION_UP: u8 = 1;

pub const MOUSE_BTN_LEFT: u8 = 1 << 0;
pub const MOUSE_BTN_RIGHT: u8 = 1 << 1;

enum WriteCmd {
    MouseMove(i32, i32),
    MouseBurst(i32, i32),
    PrimedMouseBurst {
        prime_dx: i32,
        prime_dy: i32,
        dx: i32,
        dy: i32,
    },
    MouseButton {
        mask: u8,
        down: bool,
    },
    Keycode {
        action: u8,
        keycode: i32,
        repeat: i32,
        metastate: i32,
    },
    TapKeycode(i32),
    ReleaseAllInputs,
    Clipboard {
        text: String,
        paste: bool,
    },
    Shutdown,
}

#[derive(Default)]
struct WriteQueueState {
    items: VecDeque<WriteCmd>,
    closed: bool,
}

struct WriteQueue {
    state: Mutex<WriteQueueState>,
    cv: Condvar,
}

impl WriteQueue {
    fn new() -> Self {
        Self {
            state: Mutex::new(WriteQueueState {
                items: VecDeque::with_capacity(64),
                closed: false,
            }),
            cv: Condvar::new(),
        }
    }

    fn is_release_event(cmd: &WriteCmd) -> bool {
        matches!(
            cmd,
            WriteCmd::ReleaseAllInputs
                | WriteCmd::MouseButton { down: false, .. }
                | WriteCmd::Keycode {
                    action: ACTION_UP,
                    ..
                }
        )
    }

    /// Enqueues a write command without EVER blocking on TCP I/O.
    /// Consecutive `MouseMove` deltas coalesce in place to keep latency ultra-low.
    /// Critical release events evict an older motion command rather than dropping and sticking inputs.
    fn push(&self, cmd: WriteCmd) -> bool {
        let Ok(mut st) = self.state.lock() else {
            return false;
        };
        if st.closed {
            return false;
        }
        if let WriteCmd::MouseMove(dx, dy) = cmd {
            if let Some(WriteCmd::MouseMove(ref mut pdx, ref mut pdy)) = st.items.back_mut() {
                *pdx = pdx.saturating_add(dx);
                *pdy = pdy.saturating_add(dy);
                return true;
            }
        }
        if st.items.len() >= MAX_WRITE_QUEUE_LEN {
            if Self::is_release_event(&cmd) {
                if let Some(pos) = st
                    .items
                    .iter()
                    .position(|c| matches!(c, WriteCmd::MouseMove(_, _)))
                {
                    st.items.remove(pos);
                }
                // Always retain release events even if the queue is saturated with non-motion cmds.
            } else {
                return false;
            }
        }
        st.items.push_back(cmd);
        self.cv.notify_one();
        true
    }

    fn request_shutdown(&self) {
        if let Ok(mut st) = self.state.lock() {
            if !st.closed {
                st.closed = true;
                st.items.clear();
                st.items.push_back(WriteCmd::Shutdown);
                self.cv.notify_one();
            }
        }
    }

    fn pop_blocking(&self) -> Option<WriteCmd> {
        let mut st = self.state.lock().ok()?;
        loop {
            if let Some(cmd) = st.items.pop_front() {
                return Some(cmd);
            }
            if st.closed {
                return None;
            }
            st = self.cv.wait(st).ok()?;
        }
    }
}

/// Coordinates exact-once disconnect notifications across both the writer and reader threads,
/// preventing write errors from silently swallowing `on_disconnect()` (`WM_CONTROL_EXITED`).
struct DisconnectNotifier {
    alive: AtomicBool,
    closed_by_user: AtomicBool,
    on_disconnect: Box<dyn Fn() + Send + Sync>,
}

impl DisconnectNotifier {
    fn new<F: Fn() + Send + Sync + 'static>(on_disconnect: F) -> Self {
        Self {
            alive: AtomicBool::new(true),
            closed_by_user: AtomicBool::new(false),
            on_disconnect: Box::new(on_disconnect),
        }
    }

    fn is_alive(&self) -> bool {
        self.alive.load(Ordering::Acquire)
    }

    fn is_closed_by_user(&self) -> bool {
        self.closed_by_user.load(Ordering::Acquire)
    }

    fn notify_unexpected_disconnect(&self, reason: &str) {
        if self.alive.swap(false, Ordering::AcqRel) {
            let user_closed = self.closed_by_user.load(Ordering::Acquire);
            diag_log!(
                "SCRCPY",
                "channel disconnected reason={} user_closed={}",
                reason,
                user_closed
            );
            if !user_closed {
                (self.on_disconnect)();
            }
        }
    }

    fn mark_user_closed(&self) -> bool {
        self.closed_by_user.store(true, Ordering::Release);
        self.alive.swap(false, Ordering::AcqRel)
    }
}

pub struct ScrcpyControlClient {
    dev: Arc<DeviceController>,
    tv_addr: String,
    local_port: u16,
    server_child: Arc<Mutex<Option<Child>>>,
    socket: Arc<TcpStream>,
    queue: Arc<WriteQueue>,
    notifier: Arc<DisconnectNotifier>,
    writer_done: Arc<(Mutex<bool>, Condvar)>,
    teardown_started: AtomicBool,
}

impl ScrcpyControlClient {
    pub fn connect<FClip, FExit>(
        dev: &Arc<DeviceController>,
        server_jar_path: PathBuf,
        tv_addr: String,
        on_clipboard: FClip,
        on_disconnect: FExit,
    ) -> Result<Arc<Self>, String>
    where
        FClip: Fn(String) + Send + 'static,
        FExit: Fn() + Send + Sync + 'static,
    {
        let adb_path = dev.adb_path();
        if !server_jar_path.exists() {
            return Err(
                "未找到 scrcpy-server：请确保同级 scrcpy/ 目录下存在 scrcpy-server 文件"
                    .to_string(),
            );
        }
        if !adb_path.exists() {
            return Err("未找到 adb.exe：请检查 scrcpy/ 目录".to_string());
        }

        // 1. Deploy scrcpy-server.jar only if missing or size differs
        let local_size = dev.ensure_server_deployed(&tv_addr, &server_jar_path, REMOTE_SERVER_PATH)?;

        // 2. Pick a free ephemeral local TCP port and set up adb forward
        let local_port = TcpListener::bind("127.0.0.1:0")
            .and_then(|l| l.local_addr())
            .map(|a| a.port())
            .map_err(|e| format!("无法分配本地端口: {}", e))?;

        let nanos = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .map(|d| d.subsec_nanos())
            .unwrap_or(12345);
        let scid = (nanos ^ std::process::id().wrapping_mul(2654435761)) & 0x7FFF_FFFF;
        let scid_hex = format!("{:08x}", scid);
        let local_spec = format!("tcp:{}", local_port);
        let remote_spec = format!("localabstract:scrcpy_{}", scid_hex);

        let (fwd_rc, _, fwd_err) = dev.run_adb(&["-s", &tv_addr, "forward", &local_spec, &remote_spec], 3000);
        if fwd_rc != 0 {
            return Err(format!("adb forward 失败: {}", fwd_err.trim()));
        }

        // 3. Auto-detect exact scrcpy-server version and launch control-only server (retry once via
        //    on-device version probe if sibling scrcpy.exe version ever disagrees with scrcpy-server)
        let mut server_ver =
            detect_scrcpy_server_version(dev, &tv_addr, &server_jar_path, local_size, false);
        diag_log!("SCRCPY", "connect addr={} ver={} port={}", tv_addr, server_ver, local_port);
        let mut stream_opt: Option<TcpStream> = None;
        let mut child_opt: Option<Child> = None;

        for attempt in 0..2 {
            let shell_cmd = format!(
                "CLASSPATH={} app_process / com.genymobile.scrcpy.Server {} scid={} log_level=warn video=false audio=false control=true tunnel_forward=true send_device_meta=false send_dummy_byte=true cleanup=false clipboard_autosync=true",
                REMOTE_SERVER_PATH, server_ver, scid_hex
            );
            let mut child = Command::new(adb_path)
                .args(["-s", &tv_addr, "shell", &shell_cmd])
                .stdin(Stdio::null())
                .stdout(Stdio::null())
                .stderr(Stdio::null())
                .creation_flags(CREATE_NO_WINDOW)
                .spawn()
                .map_err(|e| {
                    let _ = dev.run_adb(&["-s", &tv_addr, "forward", "--remove", &local_spec], 1500);
                    format!("无法启动 scrcpy-server: {}", e)
                })?;

            // 4. Handshake: retry connecting until dummy byte 0x00 arrives from server
            let deadline = Instant::now() + Duration::from_millis(4500);
            let mut exited_early = false;

            while Instant::now() < deadline {
                if let Ok(Some(_)) = child.try_wait() {
                    exited_early = true;
                    break;
                }
                if let Ok(mut st) = TcpStream::connect(("127.0.0.1", local_port)) {
                    let _ = st.set_nodelay(true);
                    let _ = st.set_read_timeout(Some(Duration::from_millis(250)));
                    let mut dummy = [0u8; 1];
                    // Once scrcpy-server accepts the sole control socket, TimedOut/WouldBlock on
                    // the 250ms read slice means the server is still initializing — keep `st` open
                    // instead of dropping it and killing the server.
                    let mut accepted = false;
                    while Instant::now() < deadline {
                        if let Ok(Some(_)) = child.try_wait() {
                            exited_early = true;
                            break;
                        }
                        match st.read(&mut dummy) {
                            Ok(1) if dummy[0] == 0 => {
                                let _ = st.set_read_timeout(None);
                                stream_opt = Some(st);
                                accepted = true;
                                break;
                            }
                            Err(ref e)
                                if matches!(
                                    e.kind(),
                                    std::io::ErrorKind::TimedOut | std::io::ErrorKind::WouldBlock
                                ) =>
                            {
                                continue;
                            }
                            _ => break,
                        }
                    }
                    if accepted || exited_early {
                        break;
                    }
                }
                std::thread::sleep(Duration::from_millis(40));
            }

            if stream_opt.is_some() {
                child_opt = Some(child);
                break;
            }

            let _ = child.kill();
            let _ = child.wait();

            if exited_early && attempt == 0 {
                let probed =
                    detect_scrcpy_server_version(dev, &tv_addr, &server_jar_path, local_size, true);
                if probed != server_ver {
                    server_ver = probed;
                    continue;
                }
                let _ = dev.run_adb(&["-s", &tv_addr, "forward", "--remove", &local_spec], 1500);
                log_server_failure(dev, &tv_addr);
                return Err("scrcpy-server 异常退出，请确认电视 ADB 正常连接".to_string());
            }
            break;
        }

        let (Some(mut stream), Some(child)) = (stream_opt, child_opt) else {
            let _ = dev.run_adb(&["-s", &tv_addr, "forward", "--remove", &local_spec], 1500);
            log_server_failure(dev, &tv_addr);
            return Err("连接 scrcpy-server 控制通道超时".to_string());
        };

        // 5. Set bounded write timeout BEFORE registering UHID mouse so stalled ADB loopback
        //    sockets fail fast (1.2s) instead of hanging in TCP Zero-Window Probing for minutes!
        let _ = stream.set_write_timeout(Some(Duration::from_millis(TCP_WRITE_TIMEOUT_MS)));
        let uhid_pkt = build_uhid_create_packet();
        if stream.write_all(&uhid_pkt).is_err() {
            let _ = stream.shutdown(Shutdown::Both);
            let mut ch = child;
            let _ = ch.kill();
            let _ = ch.wait();
            let _ = dev.run_adb(&["-s", &tv_addr, "forward", "--remove", &local_spec], 1500);
            return Err("初始化电视虚拟 UHID 鼠标失败".to_string());
        }

        let socket = Arc::new(stream);
        let queue = Arc::new(WriteQueue::new());
        let notifier = Arc::new(DisconnectNotifier::new(on_disconnect));
        let server_child = Arc::new(Mutex::new(Some(child)));
        let writer_done = Arc::new((Mutex::new(false), Condvar::new()));

        let client = Arc::new(Self {
            dev: Arc::clone(dev),
            tv_addr,
            local_port,
            server_child,
            socket: Arc::clone(&socket),
            queue: Arc::clone(&queue),
            notifier: Arc::clone(&notifier),
            writer_done: Arc::clone(&writer_done),
            teardown_started: AtomicBool::new(false),
        });

        // 6. Spawn dedicated non-blocking TCP writer thread (keeps WH_KEYBOARD_LL / WH_MOUSE_LL 100% I/O-free!)
        {
            let sock_w = Arc::clone(&socket);
            let q_w = Arc::clone(&queue);
            let notif_w = Arc::clone(&notifier);
            let done_w = Arc::clone(&writer_done);
            std::thread::spawn(move || {
                device_writer_loop(sock_w, q_w, notif_w);
                let (lock, cv) = &*done_w;
                if let Ok(mut done) = lock.lock() {
                    *done = true;
                    cv.notify_all();
                }
            });
        }

        // 7. Spawn background reader thread for device messages (clipboard / disconnect)
        {
            let sock_r = Arc::clone(&socket);
            let notif_r = Arc::clone(&notifier);
            let q_r = Arc::clone(&queue);
            std::thread::spawn(move || {
                device_reader_loop(sock_r, q_r, notif_r, on_clipboard);
            });
        }

        Ok(client)
    }

    pub fn tv_address(&self) -> &str {
        &self.tv_addr
    }

    pub fn controls(&self, addr: &str) -> bool {
        self.tv_addr.trim().eq_ignore_ascii_case(addr.trim())
    }

    pub fn is_alive(&self) -> bool {
        self.notifier.is_alive()
    }

    /// Sends relative mouse movement asynchronously (100% non-blocking; coalesces bursts).
    pub fn send_mouse_move(&self, dx: i32, dy: i32) {
        if (dx == 0 && dy == 0) || !self.notifier.is_alive() {
            return;
        }
        let _ = self.queue.push(WriteCmd::MouseMove(dx, dy));
    }

    /// Sends an entire multi-packet relative mouse move in ONE single TCP write on the writer thread.
    pub fn send_mouse_burst(&self, dx: i32, dy: i32) {
        if (dx == 0 && dy == 0) || !self.notifier.is_alive() {
            return;
        }
        let _ = self.queue.push(WriteCmd::MouseBurst(dx, dy));
    }

    /// Sends a velocity-primed single-frame burst in ONE TCP write on the writer thread:
    /// Packet 1 = `(prime_dx, prime_dy)` pins the cursor to the edge AND primes Android's
    /// VelocityControl (eliminating the 1x->3x non-linear cliff after >200ms idle!),
    /// followed immediately by `(dx, dy)` packets that scale linearly at exact `acceleration` (3.0x),
    /// achieving +/-1px accuracy across the entire TV screen in a single VSync frame!
    pub fn send_primed_mouse_burst(
        &self,
        prime_dx: i32,
        prime_dy: i32,
        dx: i32,
        dy: i32,
    ) {
        if !self.notifier.is_alive() {
            return;
        }
        let _ = self.queue.push(WriteCmd::PrimedMouseBurst {
            prime_dx,
            prime_dy,
            dx,
            dy,
        });
    }

    pub fn send_mouse_button(&self, mask: u8, down: bool) {
        if !self.notifier.is_alive() {
            return;
        }
        let _ = self.queue.push(WriteCmd::MouseButton { mask, down });
    }

    pub fn send_keycode(&self, action: u8, keycode: i32, repeat: i32, metastate: i32) {
        if !self.notifier.is_alive() {
            return;
        }
        let _ = self.queue.push(WriteCmd::Keycode {
            action,
            keycode,
            repeat,
            metastate,
        });
    }

    /// Sends a quick down+up tap for a single Android keycode (e.g. Back / Home / Menu / Vol).
    pub fn tap_keycode(&self, keycode: i32) {
        if !self.notifier.is_alive() {
            return;
        }
        let _ = self.queue.push(WriteCmd::TapKeycode(keycode));
    }

    /// Releases all currently held mouse buttons and Android keys so leaving TV focus never causes stuck keys!
    pub fn release_all_inputs(&self) {
        if !self.notifier.is_alive() {
            return;
        }
        let _ = self.queue.push(WriteCmd::ReleaseAllInputs);
    }

    pub fn set_tv_clipboard(&self, text: &str, paste: bool) {
        if !self.notifier.is_alive() || text.is_empty() {
            return;
        }
        let _ = self.queue.push(WriteCmd::Clipboard {
            text: text.to_string(),
            paste,
        });
    }

    fn run_teardown(
        was_alive: bool,
        socket: Arc<TcpStream>,
        child_slot: Arc<Mutex<Option<Child>>>,
        writer_done: Arc<(Mutex<bool>, Condvar)>,
        dev: Arc<DeviceController>,
        tv_addr: String,
        local_port: u16,
        forward_timeout_ms: u64,
    ) {
        if was_alive {
            // Wait up to 180ms for the writer thread to finish flushing release + UHID_DESTROY
            let (lock, cv) = &*writer_done;
            let deadline = Instant::now() + Duration::from_millis(180);
            if let Ok(mut done) = lock.lock() {
                while !*done {
                    let rem = deadline.saturating_duration_since(Instant::now());
                    if rem.is_zero() {
                        break;
                    }
                    match cv.wait_timeout(done, rem) {
                        Ok((g, _)) => done = g,
                        Err(_) => break,
                    }
                }
            }
        }
        let _ = socket.shutdown(Shutdown::Both);

        if let Ok(mut cg) = child_slot.lock() {
            if let Some(mut ch) = cg.take() {
                let _ = ch.kill();
                let _ = ch.wait();
            }
        }

        let local_spec = format!("tcp:{}", local_port);
        if let Ok(mut fwd) = Command::new(dev.adb_path())
            .args(["-s", &tv_addr, "forward", "--remove", &local_spec])
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .creation_flags(CREATE_NO_WINDOW)
            .spawn()
        {
            let deadline = Instant::now() + Duration::from_millis(forward_timeout_ms);
            loop {
                match fwd.try_wait() {
                    Ok(Some(_)) | Err(_) => break,
                    Ok(None) => {
                        if Instant::now() >= deadline {
                            let _ = fwd.kill();
                            let _ = fwd.wait();
                            break;
                        }
                        std::thread::sleep(Duration::from_millis(20));
                    }
                }
            }
        }
    }

    /// Non-blocking teardown safe to call directly on the UI thread (<0.1ms):
    /// signals the writer thread to release inputs & destroy UHID, then finishes socket shutdown,
    /// child kill, and `adb forward --remove` asynchronously on a short-lived background thread.
    pub fn close(&self) {
        if self.teardown_started.swap(true, Ordering::AcqRel) {
            return;
        }
        let was_alive = self.notifier.mark_user_closed();
        self.queue.request_shutdown();

        let socket = Arc::clone(&self.socket);
        let child_slot = Arc::clone(&self.server_child);
        let writer_done = Arc::clone(&self.writer_done);
        let dev = Arc::clone(&self.dev);
        let tv_addr = self.tv_addr.clone();
        let local_port = self.local_port;

        std::thread::spawn(move || {
            Self::run_teardown(
                was_alive,
                socket,
                child_slot,
                writer_done,
                dev,
                tv_addr,
                local_port,
                2000,
            );
        });
    }

    /// Bounded synchronous teardown used strictly on process exit so `adb forward --remove`
    /// and UHID cleanup complete before `ExitProcess` terminates detached threads.
    pub fn close_sync(&self) {
        if self.teardown_started.swap(true, Ordering::AcqRel) {
            return;
        }
        let was_alive = self.notifier.mark_user_closed();
        self.queue.request_shutdown();
        Self::run_teardown(
            was_alive,
            Arc::clone(&self.socket),
            Arc::clone(&self.server_child),
            Arc::clone(&self.writer_done),
            Arc::clone(&self.dev),
            self.tv_addr.clone(),
            self.local_port,
            600,
        );
    }
}

impl Drop for ScrcpyControlClient {
    fn drop(&mut self) {
        // If `close()` or `close_sync()` already owns teardown, never truncate the socket or
        // block the UI thread in `child.wait()` before the writer flushes input releases.
        if self.teardown_started.load(Ordering::Acquire) {
            return;
        }
        self.notifier.mark_user_closed();
        self.queue.request_shutdown();
        let _ = self.socket.shutdown(Shutdown::Both);
        if let Ok(mut cg) = self.server_child.lock() {
            if let Some(mut ch) = cg.take() {
                let _ = ch.kill();
                let _ = ch.wait();
            }
        }
    }
}

fn log_server_failure(dev: &DeviceController, tv_addr: &str) {
    if crate::diag::is_enabled() {
        let (_, out, _) = dev.shell_at(
            tv_addr,
            "logcat -d -t 80 -v brief -s scrcpy:W AndroidRuntime:E",
            1000,
        );
        for line in server_log::failure_lines(&out) {
            diag_log!("SCRCPY", "{}", line);
        }
    }
}

/// Appends bounded 127-step UHID relative mouse packets without integer overflow on extreme deltas.
fn append_uhid_mouse_motion(buf: &mut Vec<u8>, buttons: u8, mut dx: i32, mut dy: i32) {
    if dx == 0 && dy == 0 {
        return;
    }
    let max_delta = (dx.unsigned_abs() as u64).max(dy.unsigned_abs() as u64);
    let steps = (max_delta.div_ceil(127) as usize).clamp(1, MAX_MOTION_STEPS_PER_CMD);
    buf.reserve(steps * 10);
    for _ in 0..steps {
        if dx == 0 && dy == 0 {
            break;
        }
        let sx = dx.clamp(-127, 127) as i8;
        let sy = dy.clamp(-127, 127) as i8;
        dx -= sx as i32;
        dy -= sy as i32;
        buf.extend_from_slice(&build_uhid_mouse_packet(buttons, sx, sy, 0, 0));
    }
}

fn build_uhid_create_packet() -> Vec<u8> {
    let name = b"MiKVM Mouse";
    let mut buf = Vec::with_capacity(1 + 2 + 2 + 2 + 1 + name.len() + 2 + HID_MOUSE_REPORT_DESC.len());
    buf.push(TYPE_UHID_CREATE);
    buf.extend_from_slice(&UHID_MOUSE_ID.to_be_bytes());
    buf.extend_from_slice(&0u16.to_be_bytes()); // vendor_id
    buf.extend_from_slice(&0u16.to_be_bytes()); // product_id
    buf.push(name.len() as u8);
    buf.extend_from_slice(name);
    buf.extend_from_slice(&(HID_MOUSE_REPORT_DESC.len() as u16).to_be_bytes());
    buf.extend_from_slice(&HID_MOUSE_REPORT_DESC);
    buf
}

fn append_release_all(buf: &mut Vec<u8>, buttons: &mut u8, pressed_keys: &mut Vec<i32>) {
    if *buttons != 0 {
        *buttons = 0;
        buf.extend_from_slice(&build_uhid_mouse_packet(0, 0, 0, 0, 0));
    }
    for kc in pressed_keys.drain(..) {
        buf.extend_from_slice(&build_inject_keycode_packet(ACTION_UP, kc, 0, 0));
    }
}

fn device_writer_loop(
    socket: Arc<TcpStream>,
    queue: Arc<WriteQueue>,
    notifier: Arc<DisconnectNotifier>,
) {
    let mut buttons: u8 = 0;
    let mut pressed_keys: Vec<i32> = Vec::with_capacity(16);
    let mut pkt_buf: Vec<u8> = Vec::with_capacity(64);
    let mut clip_seq: u64 = 1;

    let write_bytes = |data: &[u8]| -> bool {
        if data.is_empty() {
            return true;
        }
        let mut s = &*socket;
        match s.write_all(data) {
            Ok(()) => true,
            Err(e) => {
                let reason = format!("write_err:{:?}", e.kind());
                let _ = socket.shutdown(Shutdown::Both);
                queue.request_shutdown();
                notifier.notify_unexpected_disconnect(&reason);
                false
            }
        }
    };

    while let Some(cmd) = queue.pop_blocking() {
        match cmd {
            WriteCmd::MouseMove(dx, dy) | WriteCmd::MouseBurst(dx, dy) => {
                if !notifier.is_alive() {
                    continue;
                }
                pkt_buf.clear();
                append_uhid_mouse_motion(&mut pkt_buf, buttons, dx, dy);
                if !write_bytes(&pkt_buf) {
                    break;
                }
            }
            WriteCmd::PrimedMouseBurst {
                prime_dx,
                prime_dy,
                dx,
                dy,
            } => {
                if !notifier.is_alive() {
                    continue;
                }
                pkt_buf.clear();
                append_uhid_mouse_motion(&mut pkt_buf, buttons, prime_dx, prime_dy);
                append_uhid_mouse_motion(&mut pkt_buf, buttons, dx, dy);
                if !write_bytes(&pkt_buf) {
                    break;
                }
            }
            WriteCmd::MouseButton { mask, down } => {
                if !notifier.is_alive() {
                    continue;
                }
                if down {
                    buttons |= mask;
                } else {
                    buttons &= !mask;
                }
                let pkt = build_uhid_mouse_packet(buttons, 0, 0, 0, 0);
                if !write_bytes(&pkt) {
                    break;
                }
            }
            WriteCmd::Keycode {
                action,
                keycode,
                repeat,
                metastate,
            } => {
                if !notifier.is_alive() {
                    continue;
                }
                if action == ACTION_DOWN {
                    if !pressed_keys.contains(&keycode) {
                        pressed_keys.push(keycode);
                    }
                } else {
                    pressed_keys.retain(|&k| k != keycode);
                }
                let pkt = build_inject_keycode_packet(action, keycode, repeat, metastate);
                if !write_bytes(&pkt) {
                    break;
                }
            }
            WriteCmd::TapKeycode(keycode) => {
                if !notifier.is_alive() {
                    continue;
                }
                let down = build_inject_keycode_packet(ACTION_DOWN, keycode, 0, 0);
                let up = build_inject_keycode_packet(ACTION_UP, keycode, 0, 0);
                let mut both = [0u8; 28];
                both[..14].copy_from_slice(&down);
                both[14..].copy_from_slice(&up);
                if !write_bytes(&both) {
                    break;
                }
            }
            WriteCmd::ReleaseAllInputs => {
                if !notifier.is_alive() {
                    continue;
                }
                pkt_buf.clear();
                append_release_all(&mut pkt_buf, &mut buttons, &mut pressed_keys);
                if !write_bytes(&pkt_buf) {
                    break;
                }
            }
            WriteCmd::Clipboard { text, paste } => {
                if !notifier.is_alive() || text.is_empty() {
                    continue;
                }
                let mut cut = text.len().min(CLIPBOARD_MAX_BYTES);
                while cut > 0 && !text.is_char_boundary(cut) {
                    cut -= 1;
                }
                let bytes = &text.as_bytes()[..cut];
                let seq = clip_seq;
                clip_seq = clip_seq.wrapping_add(1);
                let mut buf = Vec::with_capacity(1 + 8 + 1 + 4 + bytes.len());
                buf.push(TYPE_SET_CLIPBOARD);
                buf.extend_from_slice(&seq.to_be_bytes());
                buf.push(if paste { 1 } else { 0 });
                buf.extend_from_slice(&(bytes.len() as u32).to_be_bytes());
                buf.extend_from_slice(bytes);
                if !write_bytes(&buf) {
                    break;
                }
            }
            WriteCmd::Shutdown => {
                let _ = socket.set_write_timeout(Some(Duration::from_millis(150)));
                pkt_buf.clear();
                append_release_all(&mut pkt_buf, &mut buttons, &mut pressed_keys);
                pkt_buf.push(TYPE_UHID_DESTROY);
                pkt_buf.extend_from_slice(&UHID_MOUSE_ID.to_be_bytes());
                let mut s = &*socket;
                let _ = s.write_all(&pkt_buf);
                let _ = s.flush();
                let _ = socket.shutdown(Shutdown::Both);
                break;
            }
        }
    }
}

fn build_uhid_mouse_packet(buttons: u8, dx: i8, dy: i8, vwheel: i8, hwheel: i8) -> [u8; 10] {
    let mut pkt = [0u8; 10];
    pkt[0] = TYPE_UHID_INPUT;
    pkt[1..3].copy_from_slice(&UHID_MOUSE_ID.to_be_bytes());
    pkt[3..5].copy_from_slice(&5u16.to_be_bytes());
    pkt[5] = buttons;
    pkt[6] = dx as u8;
    pkt[7] = dy as u8;
    pkt[8] = vwheel as u8;
    pkt[9] = hwheel as u8;
    pkt
}

fn build_inject_keycode_packet(action: u8, keycode: i32, repeat: i32, metastate: i32) -> [u8; 14] {
    let mut pkt = [0u8; 14];
    pkt[0] = TYPE_INJECT_KEYCODE;
    pkt[1] = action;
    pkt[2..6].copy_from_slice(&keycode.to_be_bytes());
    pkt[6..10].copy_from_slice(&repeat.to_be_bytes());
    pkt[10..14].copy_from_slice(&metastate.to_be_bytes());
    pkt
}

fn device_reader_loop<FClip>(
    socket: Arc<TcpStream>,
    queue: Arc<WriteQueue>,
    notifier: Arc<DisconnectNotifier>,
    on_clipboard: FClip,
) where
    FClip: Fn(String),
{
    let mut reader = &*socket;
    let mut hdr = [0u8; 1];
    let mut reason = "read_eof";
    while notifier.is_alive() {
        if let Err(e) = reader.read_exact(&mut hdr) {
            reason = if e.kind() == std::io::ErrorKind::UnexpectedEof {
                "read_eof"
            } else {
                "read_err"
            };
            break;
        }
        match hdr[0] {
            DEV_TYPE_CLIPBOARD => {
                let mut len_buf = [0u8; 4];
                if reader.read_exact(&mut len_buf).is_err() {
                    reason = "read_clip_len_err";
                    break;
                }
                let len = u32::from_be_bytes(len_buf) as usize;
                if len > 512 * 1024 {
                    reason = "read_clip_oversize";
                    break;
                }
                let mut data = vec![0u8; len];
                if reader.read_exact(&mut data).is_err() {
                    reason = "read_clip_body_err";
                    break;
                }
                if let Ok(text) = String::from_utf8(data) {
                    if !text.is_empty() {
                        on_clipboard(text);
                    }
                }
            }
            DEV_TYPE_ACK_CLIPBOARD => {
                let mut seq_buf = [0u8; 8];
                if reader.read_exact(&mut seq_buf).is_err() {
                    reason = "read_ack_err";
                    break;
                }
            }
            DEV_TYPE_UHID_OUTPUT => {
                let mut info = [0u8; 4];
                if reader.read_exact(&mut info).is_err() {
                    reason = "read_uhid_hdr_err";
                    break;
                }
                let data_len = u16::from_be_bytes([info[2], info[3]]) as usize;
                let mut skip = vec![0u8; data_len];
                if reader.read_exact(&mut skip).is_err() {
                    reason = "read_uhid_body_err";
                    break;
                }
            }
            _ => {
                reason = "read_unknown_msg";
                break;
            }
        }
    }
    // On user-initiated close, leave socket shutdown to the writer thread (and `run_teardown`
    // bounded fallback) so pending release + UHID_DESTROY packets are never truncated if the
    // reader wakes up and exits the loop first.
    if !notifier.is_closed_by_user() {
        let _ = socket.shutdown(Shutdown::Both);
        queue.request_shutdown();
        notifier.notify_unexpected_disconnect(reason);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn version_token_validation() {
        assert!(is_valid_version_token("3.3.1"));
        assert!(is_valid_version_token("5.0.1"));
        assert!(is_valid_version_token("3.2-rc1"));
        assert!(!is_valid_version_token(""));
        assert!(!is_valid_version_token("v3.3.1"));
        assert!(!is_valid_version_token("3.3 1"));
    }

    #[test]
    fn parse_cli_and_mismatch_versions() {
        let cli = "scrcpy 5.0.1 <https://github.com/Genymobile/scrcpy>\n\nDependencies:";
        assert_eq!(parse_scrcpy_cli_version(cli).as_deref(), Some("5.0.1"));
        assert_eq!(parse_scrcpy_cli_version("scrcpy 3.3.1\n").as_deref(), Some("3.3.1"));
        assert_eq!(parse_scrcpy_cli_version("not scrcpy"), None);

        let mismatch = "ERROR: The server version (3.3.1) does not match the client (0.0.0)";
        assert_eq!(parse_server_mismatch_version(mismatch).as_deref(), Some("3.3.1"));
        assert_eq!(parse_server_mismatch_version("unrelated stderr"), None);
    }

    #[test]
    fn uhid_mouse_and_keycode_packets() {
        let m = build_uhid_mouse_packet(MOUSE_BTN_LEFT | MOUSE_BTN_RIGHT, -127, -1, 1, -2);
        assert_eq!(m[0], TYPE_UHID_INPUT);
        assert_eq!(&m[1..3], &UHID_MOUSE_ID.to_be_bytes());
        assert_eq!(&m[3..5], &5u16.to_be_bytes());
        assert_eq!(m[5], 0x03);
        assert_eq!(m[6], 0x81); // -127i8
        assert_eq!(m[7], 0xFF); // -1i8
        assert_eq!(m[8], 0x01);
        assert_eq!(m[9], 0xFE); // -2i8

        const TEST_CTRL_META: i32 = 0x0000_1000 | 0x0000_2000;
        let k = build_inject_keycode_packet(ACTION_DOWN, 66, 0, TEST_CTRL_META);
        assert_eq!(k[0], TYPE_INJECT_KEYCODE);
        assert_eq!(k[1], ACTION_DOWN);
        assert_eq!(i32::from_be_bytes([k[2], k[3], k[4], k[5]]), 66);
        assert_eq!(i32::from_be_bytes([k[6], k[7], k[8], k[9]]), 0);
        assert_eq!(
            i32::from_be_bytes([k[10], k[11], k[12], k[13]]),
            TEST_CTRL_META
        );
    }

    #[test]
    fn disconnect_notifier_fires_once_and_respects_user_close() {
        let count = Arc::new(std::sync::atomic::AtomicUsize::new(0));
        let c1 = Arc::clone(&count);
        let n = DisconnectNotifier::new(move || {
            c1.fetch_add(1, Ordering::SeqCst);
        });
        assert!(n.is_alive());
        n.notify_unexpected_disconnect("write_err");
        assert!(!n.is_alive());
        n.notify_unexpected_disconnect("read_eof");
        assert_eq!(count.load(Ordering::SeqCst), 1);

        let count2 = Arc::new(std::sync::atomic::AtomicUsize::new(0));
        let c2 = Arc::clone(&count2);
        let n2 = DisconnectNotifier::new(move || {
            c2.fetch_add(1, Ordering::SeqCst);
        });
        assert!(n2.mark_user_closed());
        assert!(!n2.is_alive());
        n2.notify_unexpected_disconnect("read_eof");
        assert_eq!(count2.load(Ordering::SeqCst), 0);
    }

    #[test]
    fn write_queue_coalesces_mouse_moves_and_bounds_depth() {
        let q = WriteQueue::new();
        assert!(q.push(WriteCmd::MouseMove(10, -5)));
        assert!(q.push(WriteCmd::MouseMove(7, 12)));
        assert!(q.push(WriteCmd::TapKeycode(4)));

        match q.pop_blocking() {
            Some(WriteCmd::MouseMove(dx, dy)) => {
                assert_eq!((dx, dy), (17, 7));
            }
            _ => panic!("expected coalesced MouseMove"),
        }
        assert!(matches!(q.pop_blocking(), Some(WriteCmd::TapKeycode(4))));

        // Pushing beyond MAX_WRITE_QUEUE_LEN must never block
        for _ in 0..MAX_WRITE_QUEUE_LEN {
            assert!(q.push(WriteCmd::TapKeycode(3)));
        }
        assert!(!q.push(WriteCmd::TapKeycode(3)));
        // Release events must never be dropped even when the queue is full
        assert!(q.push(WriteCmd::Keycode {
            action: ACTION_UP,
            keycode: 29,
            repeat: 0,
            metastate: 0,
        }));
        assert!(q.push(WriteCmd::MouseButton {
            mask: MOUSE_BTN_LEFT,
            down: false,
        }));
        assert!(q.push(WriteCmd::ReleaseAllInputs));
        q.request_shutdown();
        assert!(matches!(q.pop_blocking(), Some(WriteCmd::Shutdown)));
        assert!(q.pop_blocking().is_none());
    }

    #[test]
    fn uhid_mouse_motion_handles_extreme_deltas_without_overflow() {
        let mut buf = Vec::new();
        append_uhid_mouse_motion(&mut buf, MOUSE_BTN_LEFT, 255, -128);
        assert_eq!(buf.len(), 3 * 10);
        assert_eq!(buf[6] as i8, 127);
        assert_eq!(buf[7] as i8, -127);

        let mut extreme = Vec::new();
        append_uhid_mouse_motion(&mut extreme, 0, i32::MIN, i32::MAX);
        assert_eq!(extreme.len(), MAX_MOTION_STEPS_PER_CMD * 10);
    }

    #[test]
    fn writer_and_reader_loops_roundtrip_over_loopback_and_notify_disconnect_once() {
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let addr = listener.local_addr().unwrap();

        let server = std::thread::spawn(move || {
            let (mut srv, _) = listener.accept().unwrap();
            srv.set_read_timeout(Some(Duration::from_secs(2))).unwrap();
            // Send a TV clipboard message back to the client
            let clip = b"hello tv";
            let mut msg = vec![DEV_TYPE_CLIPBOARD];
            msg.extend_from_slice(&(clip.len() as u32).to_be_bytes());
            msg.extend_from_slice(clip);
            srv.write_all(&msg).unwrap();

            // Read all control packets emitted by writer until client shutdown
            let mut received = Vec::new();
            let _ = srv.read_to_end(&mut received);
            received
        });

        let client_sock = Arc::new(TcpStream::connect(addr).unwrap());
        let queue = Arc::new(WriteQueue::new());
        let disconnects = Arc::new(std::sync::atomic::AtomicUsize::new(0));
        let d_ref = Arc::clone(&disconnects);
        let notifier = Arc::new(DisconnectNotifier::new(move || {
            d_ref.fetch_add(1, Ordering::SeqCst);
        }));
        let received_clip = Arc::new(Mutex::new(Vec::<String>::new()));
        let c_ref = Arc::clone(&received_clip);

        let w_sock = Arc::clone(&client_sock);
        let w_q = Arc::clone(&queue);
        let w_n = Arc::clone(&notifier);
        let wt = std::thread::spawn(move || device_writer_loop(w_sock, w_q, w_n));

        let r_sock = Arc::clone(&client_sock);
        let r_q = Arc::clone(&queue);
        let r_n = Arc::clone(&notifier);
        let rt = std::thread::spawn(move || {
            device_reader_loop(r_sock, r_q, r_n, move |txt| {
                c_ref.lock().unwrap().push(txt);
            });
        });

        // Push a key press, then request clean shutdown (must emit ACTION_UP + UHID_DESTROY)
        assert!(queue.push(WriteCmd::Keycode {
            action: ACTION_DOWN,
            keycode: 29,
            repeat: 0,
            metastate: 0,
        }));
        assert!(queue.push(WriteCmd::MouseButton {
            mask: MOUSE_BTN_LEFT,
            down: true,
        }));
        // Give reader a moment to receive clipboard before closing
        for _ in 0..40 {
            if !received_clip.lock().unwrap().is_empty() {
                break;
            }
            std::thread::sleep(Duration::from_millis(10));
        }
        assert!(notifier.mark_user_closed());
        queue.request_shutdown();
        wt.join().unwrap();
        let _ = client_sock.shutdown(Shutdown::Both);
        rt.join().unwrap();

        let wire = server.join().unwrap();
        assert_eq!(*received_clip.lock().unwrap(), vec!["hello tv"]);
        assert_eq!(disconnects.load(Ordering::SeqCst), 0);
        // Must contain TYPE_INJECT_KEYCODE (0), TYPE_UHID_INPUT (13), and trailing TYPE_UHID_DESTROY (14)
        assert!(wire.contains(&TYPE_INJECT_KEYCODE));
        assert!(wire.contains(&TYPE_UHID_INPUT));
        assert_eq!(wire.get(wire.len().saturating_sub(3)), Some(&TYPE_UHID_DESTROY));
    }

    #[test]
    fn drop_after_async_close_preserves_writer_release_flush() {
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let addr = listener.local_addr().unwrap();

        let server = std::thread::spawn(move || {
            let (mut srv, _) = listener.accept().unwrap();
            srv.set_read_timeout(Some(Duration::from_secs(2))).unwrap();
            let mut received = Vec::new();
            let _ = srv.read_to_end(&mut received);
            received
        });

        let socket = Arc::new(TcpStream::connect(addr).unwrap());
        let queue = Arc::new(WriteQueue::new());
        let notifier = Arc::new(DisconnectNotifier::new(|| {}));
        let writer_done = Arc::new((Mutex::new(false), Condvar::new()));

        let w_sock = Arc::clone(&socket);
        let w_q = Arc::clone(&queue);
        let w_n = Arc::clone(&notifier);
        let w_done = Arc::clone(&writer_done);
        let wt = std::thread::spawn(move || {
            // Brief delay simulates real scheduling where caller drops Arc<ScrcpyControlClient>
            // immediately after `close()` returns, before the writer drains Shutdown.
            std::thread::sleep(Duration::from_millis(25));
            device_writer_loop(w_sock, w_q, w_n);
            let (lock, cv) = &*w_done;
            if let Ok(mut done) = lock.lock() {
                *done = true;
                cv.notify_all();
            }
        });

        let cfg = crate::config::AppConfig::defaults_with_path(PathBuf::new());
        let dummy_dev = Arc::new(DeviceController::new(
            PathBuf::new(),
            PathBuf::new(),
            Arc::new(Mutex::new(cfg)),
        ));
        let client = Arc::new(ScrcpyControlClient {
            dev: dummy_dev,
            tv_addr: "127.0.0.1:5555".to_string(),
            local_port: 0,
            server_child: Arc::new(Mutex::new(None)),
            socket,
            queue,
            notifier,
            writer_done,
            teardown_started: AtomicBool::new(false),
        });

        client.send_keycode(ACTION_DOWN, 29, 0, 0);
        client.close();
        drop(client); // Must NOT prematurely shut down the socket!

        wt.join().unwrap();
        let wire = server.join().unwrap();
        assert!(wire.contains(&TYPE_INJECT_KEYCODE));
        assert_eq!(wire.get(wire.len().saturating_sub(3)), Some(&TYPE_UHID_DESTROY));
    }

    #[test]
    fn clean_close_preserves_release_and_destroy_when_reader_exits_before_writer() {
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let addr = listener.local_addr().unwrap();
        let (initial_seen_tx, initial_seen_rx) = std::sync::mpsc::channel::<()>();
        let (send_ack_tx, send_ack_rx) = std::sync::mpsc::channel::<()>();

        let server = std::thread::spawn(move || {
            let (mut srv, _) = listener.accept().unwrap();
            srv.set_read_timeout(Some(Duration::from_secs(2))).unwrap();
            // Wait until the writer has actually emitted key-down (14B) + mouse-down (10B)
            let mut initial = [0u8; 24];
            srv.read_exact(&mut initial).unwrap();
            initial_seen_tx.send(()).unwrap();

            // Wake the reader loop right after client marks user_closed, before writer drains Shutdown
            send_ack_rx.recv().unwrap();
            let mut ack = [0u8; 9];
            ack[0] = DEV_TYPE_ACK_CLIPBOARD;
            srv.write_all(&ack).unwrap();

            let mut tail = Vec::new();
            let _ = srv.read_to_end(&mut tail);
            tail
        });

        let client_sock = Arc::new(TcpStream::connect(addr).unwrap());
        let queue = Arc::new(WriteQueue::new());
        let disconnects = Arc::new(std::sync::atomic::AtomicUsize::new(0));
        let d_ref = Arc::clone(&disconnects);
        let notifier = Arc::new(DisconnectNotifier::new(move || {
            d_ref.fetch_add(1, Ordering::SeqCst);
        }));

        let w_sock = Arc::clone(&client_sock);
        let w_q = Arc::clone(&queue);
        let w_n = Arc::clone(&notifier);
        let wt = std::thread::spawn(move || device_writer_loop(w_sock, w_q, w_n));

        let r_sock = Arc::clone(&client_sock);
        let r_q = Arc::clone(&queue);
        let r_n = Arc::clone(&notifier);
        let rt = std::thread::spawn(move || device_reader_loop(r_sock, r_q, r_n, |_| {}));

        assert!(queue.push(WriteCmd::Keycode {
            action: ACTION_DOWN,
            keycode: 29,
            repeat: 0,
            metastate: 0,
        }));
        assert!(queue.push(WriteCmd::MouseButton {
            mask: MOUSE_BTN_LEFT,
            down: true,
        }));
        initial_seen_rx.recv_timeout(Duration::from_secs(2)).unwrap();

        // Mark user close and force the reader thread to finish completely BEFORE writer gets Shutdown
        assert!(notifier.mark_user_closed());
        send_ack_tx.send(()).unwrap();
        rt.join().unwrap();

        // Now release writer shutdown and verify the peer receives every release + UHID_DESTROY packet
        queue.request_shutdown();
        wt.join().unwrap();
        let tail = server.join().unwrap();

        let mut expected = Vec::new();
        expected.extend_from_slice(&build_uhid_mouse_packet(0, 0, 0, 0, 0));
        expected.extend_from_slice(&build_inject_keycode_packet(ACTION_UP, 29, 0, 0));
        expected.push(TYPE_UHID_DESTROY);
        expected.extend_from_slice(&UHID_MOUSE_ID.to_be_bytes());

        assert_eq!(tail, expected);
        assert_eq!(disconnects.load(Ordering::SeqCst), 0);
    }

    #[test]
    fn unexpected_server_eof_notifies_disconnect_once_and_stops_writer() {
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let addr = listener.local_addr().unwrap();

        let server = std::thread::spawn(move || {
            let (srv, _) = listener.accept().unwrap();
            drop(srv);
        });

        let client_sock = Arc::new(TcpStream::connect(addr).unwrap());
        let queue = Arc::new(WriteQueue::new());
        let disconnects = Arc::new(std::sync::atomic::AtomicUsize::new(0));
        let d_ref = Arc::clone(&disconnects);
        let notifier = Arc::new(DisconnectNotifier::new(move || {
            d_ref.fetch_add(1, Ordering::SeqCst);
        }));

        let w_sock = Arc::clone(&client_sock);
        let w_q = Arc::clone(&queue);
        let w_n = Arc::clone(&notifier);
        let wt = std::thread::spawn(move || device_writer_loop(w_sock, w_q, w_n));

        let r_sock = Arc::clone(&client_sock);
        let r_q = Arc::clone(&queue);
        let r_n = Arc::clone(&notifier);
        let rt = std::thread::spawn(move || device_reader_loop(r_sock, r_q, r_n, |_| {}));

        server.join().unwrap();
        rt.join().unwrap();
        wt.join().unwrap();
        assert_eq!(disconnects.load(Ordering::SeqCst), 1);
    }
}
