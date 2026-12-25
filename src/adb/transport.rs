//! Internal ADB transport seam (`AdbTransport`) with `LiveAdbTransport` (direct 5037 + bounded
//! `adb.exe` fallback) and test-only `FakeAdbTransport`.

use crate::adb_proto::{self, AdbProtoErr};
use std::io::Read;
use std::os::windows::process::CommandExt;
use std::path::{Path, PathBuf};
use std::process::{Child, Command, Stdio};
use std::sync::{mpsc, Mutex};
use std::time::{Duration, Instant};
use windows_sys::Win32::System::Threading::CREATE_NO_WINDOW;

const MAX_ADB_OUTPUT_BYTES: u64 = 4 * 1024 * 1024;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) enum DeviceState {
    Device,
    Unauthorized,
    Offline,
    Unknown,
}

impl DeviceState {
    pub(super) fn as_str(self) -> &'static str {
        match self {
            DeviceState::Device => "device",
            DeviceState::Unauthorized => "unauthorized",
            DeviceState::Offline => "offline",
            DeviceState::Unknown => "unknown",
        }
    }
}

pub(super) fn parse_device_state(out: &str, err: &str) -> DeviceState {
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

pub(super) fn connect_succeeded_text(out: &str, err: &str) -> bool {
    let combined = format!("{} {}", out, err).to_ascii_lowercase();
    combined.contains("connected to") || combined.contains("already connected")
}

pub(super) fn wait_child_bounded(child: &mut Child, timeout_ms: u64) -> Option<i32> {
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

/// Internal seam separating ADB transport execution from `DeviceController` business logic.
/// Two adapters exist: `LiveAdbTransport` (production 5037 + `adb.exe`) and `FakeAdbTransport` (tests).
pub(super) trait AdbTransport: Send + Sync {
    fn query_state(&self, addr: &str, timeout_ms: u64) -> DeviceState;
    fn connect_raw(&self, addr: &str, timeout_ms: u64) -> (String, String);
    fn disconnect_raw(&self, addr: &str, timeout_ms: u64);
    fn shell_at(&self, addr: &str, cmd: &str, timeout_ms: u64) -> (i32, String, String);
    fn run_adb(&self, args: &[&str], timeout_ms: u64) -> (i32, String, String);
}

pub(super) struct LiveAdbTransport {
    adb_path: PathBuf,
    starting_server: Mutex<()>,
}

impl LiveAdbTransport {
    pub(super) fn new(adb_path: PathBuf) -> Self {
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

#[cfg(test)]
pub(super) struct FakeAdbTransport {
    states: Mutex<std::collections::VecDeque<DeviceState>>,
    connects: Mutex<std::collections::VecDeque<(String, String)>>,
    shells: Mutex<std::collections::VecDeque<(i32, String, String)>>,
    pub(super) shell_cmds: Mutex<Vec<String>>,
    pub(super) disconnects: Mutex<Vec<String>>,
}

#[cfg(test)]
impl FakeAdbTransport {
    pub(super) fn new(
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

#[cfg(test)]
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

#[cfg(test)]
mod tests {
    use super::*;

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
}
