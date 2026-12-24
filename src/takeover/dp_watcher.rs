use super::state::{current_mode, WM_DP_RETURNED};
use crate::adb::{parse_focus, DeviceController, Focus, FOCUS_PROBE};
use std::io::{BufRead, BufReader, Write};
use std::os::windows::process::CommandExt;
use std::path::PathBuf;
use std::process::{Child, ChildStdin, Command, Stdio};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{mpsc, Arc, Mutex};
use std::time::{Duration, Instant};
use windows_sys::Win32::Foundation::{HWND, WPARAM};
use windows_sys::Win32::System::Threading::CREATE_NO_WINDOW;
use windows_sys::Win32::UI::WindowsAndMessaging::PostMessageW;

const PROBE_LINE_TIMEOUT_MS: u64 = 3000;

#[derive(Default)]
struct ReturnDetector {
    saw_tv: bool,
    previous_external: bool,
}

impl ReturnDetector {
    fn returned(&mut self, focus: Option<Focus>) -> bool {
        self.saw_tv |= focus == Some(Focus::TV);
        let external = focus == Some(Focus::External);
        let returned = external && (self.saw_tv || self.previous_external);
        self.previous_external = external;
        returned
    }
}

pub(super) struct DpWatchHandle {
    stop: Arc<AtomicBool>,
    child: Arc<Mutex<Option<Child>>>,
}

impl DpWatchHandle {
    /// Signals the watcher to stop immediately without blocking the UI thread,
    /// killing and reaping any active `adb shell` child asynchronously.
    pub(super) fn cancel_async(&self) {
        self.stop.store(true, Ordering::Release);
        let slot = Arc::clone(&self.child);
        std::thread::spawn(move || kill_watch_child(&slot));
    }

    /// Bounded synchronous cancellation used strictly on process exit.
    pub(super) fn cancel_sync(&self) {
        self.stop.store(true, Ordering::Release);
        kill_watch_child(&self.child);
    }
}

struct PersistentWatchShell {
    stdin: ChildStdin,
    lines_rx: mpsc::Receiver<String>,
}

fn kill_watch_child(slot: &Arc<Mutex<Option<Child>>>) {
    if let Ok(mut g) = slot.lock() {
        if let Some(mut ch) = g.take() {
            let _ = ch.kill();
            let _ = ch.wait();
        }
    }
}

/// Optimized DP Watcher: reuses a single persistent `adb shell` stream instead of spawning
/// ~5500 short-lived `adb.exe` processes per hour during long multi-screen sessions, with
/// bounded per-probe read timeouts and immediate external child termination on stop.
pub(super) fn spawn_dp_return_watcher(
    dev: Arc<DeviceController>,
    adb_path: PathBuf,
    addr: String,
    host_hwnd: usize,
    watch_gen: u32,
) -> DpWatchHandle {
    let stop = Arc::new(AtomicBool::new(false));
    let child_slot: Arc<Mutex<Option<Child>>> = Arc::new(Mutex::new(None));
    let handle = DpWatchHandle {
        stop: Arc::clone(&stop),
        child: Arc::clone(&child_slot),
    };

    std::thread::spawn(move || {
        // Initial settle sleep in slices so immediate cancellation never spawns `adb.exe`.
        let mut init_slept = 0;
        while init_slept < 500 && !stop.load(Ordering::Acquire) {
            std::thread::sleep(Duration::from_millis(100));
            init_slept += 100;
        }
        if stop.load(Ordering::Acquire) || !current_mode().is_session_active() {
            return;
        }

        let mut detector = ReturnDetector::default();
        let probe = format!("{FOCUS_PROBE}; echo __MK_END__\n");

        let spawn_shell = |slot: &Arc<Mutex<Option<Child>>>| -> Option<PersistentWatchShell> {
            if stop.load(Ordering::Acquire) {
                return None;
            }
            let mut ch = Command::new(&adb_path)
                .args(["-s", &addr, "shell"])
                .stdin(Stdio::piped())
                .stdout(Stdio::piped())
                .stderr(Stdio::null())
                .creation_flags(CREATE_NO_WINDOW)
                .spawn()
                .ok()?;
            let stdin = ch.stdin.take()?;
            let stdout = ch.stdout.take()?;

            let mut g = slot.lock().ok()?;
            if stop.load(Ordering::Acquire) {
                let _ = ch.kill();
                let _ = ch.wait();
                return None;
            }
            if let Some(mut old) = g.replace(ch) {
                let _ = old.kill();
                let _ = old.wait();
            }
            drop(g);

            let (tx, rx) = mpsc::channel::<String>();
            std::thread::spawn(move || {
                let mut rdr = BufReader::new(stdout);
                let mut line = String::new();
                loop {
                    line.clear();
                    match rdr.read_line(&mut line) {
                        Ok(0) | Err(_) => break,
                        Ok(_) => {
                            if tx.send(line.clone()).is_err() {
                                break;
                            }
                        }
                    }
                }
            });

            Some(PersistentWatchShell { stdin, lines_rx: rx })
        };

        let mut shell_slot = spawn_shell(&child_slot);
        let mut fallback_ticks: u32 = 0;

        while !stop.load(Ordering::Acquire) && current_mode().is_session_active() {
            // Periodically re-establish the persistent shell if it dropped earlier
            if shell_slot.is_none() && fallback_ticks >= 3 {
                fallback_ticks = 0;
                shell_slot = spawn_shell(&child_slot);
            }

            let mut out = String::new();
            let mut used_persistent = false;

            if let Some(ref mut ps) = shell_slot {
                if ps.stdin.write_all(probe.as_bytes()).is_ok() && ps.stdin.flush().is_ok() {
                    let deadline = Instant::now() + Duration::from_millis(PROBE_LINE_TIMEOUT_MS);
                    loop {
                        let rem = deadline.saturating_duration_since(Instant::now());
                        if rem.is_zero() || stop.load(Ordering::Acquire) {
                            break;
                        }
                        match ps.lines_rx.recv_timeout(rem.min(Duration::from_millis(250))) {
                            Ok(line) => {
                                if line.trim() == "__MK_END__" {
                                    used_persistent = true;
                                    break;
                                }
                                out.push_str(&line);
                            }
                            Err(mpsc::RecvTimeoutError::Timeout) => continue,
                            Err(mpsc::RecvTimeoutError::Disconnected) => break,
                        }
                    }
                }
            }

            let focus = if used_persistent {
                fallback_ticks = 0;
                parse_focus(&out)
            } else {
                // Clean up dead/timed-out pipe and fall back once to single adb call
                shell_slot = None;
                kill_watch_child(&child_slot);
                if stop.load(Ordering::Acquire) || !current_mode().is_session_active() {
                    break;
                }
                fallback_ticks = fallback_ticks.saturating_add(1);
                dev.query_focus()
            };

            if stop.load(Ordering::Acquire) || !current_mode().is_session_active() {
                break;
            }
            if detector.returned(focus) {
                unsafe {
                    // lParam = 0 marks a dp_watcher return (validated against watch_gen)
                    PostMessageW(host_hwnd as HWND, WM_DP_RETURNED, watch_gen as WPARAM, 0);
                }
                break;
            }

            let sleep_ms = if detector.saw_tv { 1100 } else { 450 };
            let mut slept = 0;
            while slept < sleep_ms && !stop.load(Ordering::Acquire) {
                let step = (sleep_ms - slept).min(150);
                std::thread::sleep(Duration::from_millis(step));
                slept += step;
            }
        }

        drop(shell_slot);
        kill_watch_child(&child_slot);
    });

    handle
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn missing_focus_is_not_evidence_of_a_source_change() {
        let mut detector = ReturnDetector::default();
        assert!(!detector.returned(Some(Focus::External)));
        assert!(!detector.returned(None));
        assert!(!detector.returned(Some(Focus::External)));
        assert!(detector.returned(Some(Focus::External)));
        let mut detector = ReturnDetector::default();
        assert!(!detector.returned(Some(Focus::TV)));
        assert!(!detector.returned(None));
        assert!(detector.returned(Some(Focus::External)));
    }
}
