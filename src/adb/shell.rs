//! Persistent fast-command ADB shell (`FastShellHub`), shadow kill handle (`TrackedChild`),
//! and single-thread Condvar stdin write watchdog (`ShellWriteWatchdog`).

use super::DeviceController;
use std::io::Write;
use std::os::windows::process::CommandExt;
use std::process::{Child, ChildStdin, Command, Stdio};
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{mpsc, Arc, Condvar, Mutex};
use std::time::{Duration, Instant};
use windows_sys::Win32::System::Threading::CREATE_NO_WINDOW;

const PERSISTENT_SHELL_WRITE_TIMEOUT_MS: u64 = 1200;
const FAST_SHELL_QUEUE_CAP: usize = 32;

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

/// Encapsulates the persistent `adb shell` pipe, its independent shadow kill handle (`shell_child`),
/// generation guards, and the bounded background worker for zero-block hook dispatch.
pub(super) struct FastShellHub {
    shell: Mutex<Option<PersistentShell>>,
    shell_child: Mutex<Option<TrackedChild>>,
    shell_child_seq: AtomicU64,
    shell_enabled: AtomicBool,
    shell_gen: AtomicU64,
    fast_cmd_tx: Mutex<Option<mpsc::SyncSender<(u64, String)>>>,
}

impl FastShellHub {
    pub(super) fn new() -> Self {
        Self {
            shell: Mutex::new(None),
            shell_child: Mutex::new(None),
            shell_child_seq: AtomicU64::new(0),
            shell_enabled: AtomicBool::new(false),
            shell_gen: AtomicU64::new(0),
            fast_cmd_tx: Mutex::new(None),
        }
    }

    fn clear_locked(&self, guard: &mut Option<PersistentShell>) {
        if let Some(ps) = guard.take() {
            if let Ok(mut ch) = self.shell_child.lock() {
                if ch.as_ref().is_some_and(|t| t.id == ps.id) {
                    *ch = None;
                }
            }
            ps.kill_and_wait();
        }
    }

    fn ensure_locked(
        &self,
        dev: &DeviceController,
        guard: &mut Option<PersistentShell>,
        expected_gen: u64,
    ) -> bool {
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
        self.clear_locked(guard);
        let addr = dev.tv_address();
        let adb_path = dev.adb_path();
        if addr.is_empty() || !adb_path.exists() {
            return false;
        }
        if let Ok(mut child) = Command::new(adb_path)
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
        dev: &DeviceController,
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
            if self.ensure_locked(dev, &mut guard, cmd_gen) {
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
                            self.clear_locked(&mut guard);
                        }
                    }
                }
            }
        }
        if !sent
            && self.shell_enabled.load(Ordering::Acquire)
            && self.shell_gen.load(Ordering::Acquire) == cmd_gen
        {
            let _ = dev.shell(line_cmd, 2500);
            return true;
        }
        sent
    }

    fn ensure_worker(dev: &Arc<DeviceController>) -> Option<mpsc::SyncSender<(u64, String)>> {
        let mut slot = dev.shell_hub.fast_cmd_tx.lock().ok()?;
        if let Some(ref existing) = *slot {
            return Some(existing.clone());
        }
        let (tx, rx) = mpsc::sync_channel::<(u64, String)>(FAST_SHELL_QUEUE_CAP);
        let worker_dev = Arc::clone(dev);
        std::thread::spawn(move || {
            let kill_dev = Arc::clone(&worker_dev);
            let watchdog = ShellWriteWatchdog::new(
                Duration::from_millis(PERSISTENT_SHELL_WRITE_TIMEOUT_MS),
                Arc::new(move |target_id| {
                    let _ = kill_shared_child_by_id(&kill_dev.shell_hub.shell_child, target_id);
                }),
            );
            while let Ok((cmd_gen, line_cmd)) = rx.recv() {
                let _ = worker_dev
                    .shell_hub
                    .dispatch_fast_cmd(&worker_dev, cmd_gen, &line_cmd, &watchdog);
            }
        });
        *slot = Some(tx.clone());
        Some(tx)
    }

    pub(super) fn start_async(dev: &Arc<DeviceController>) {
        // Flip lifecycle state synchronously on the caller thread so stop/start ordering is total
        // and pre-warm the fast-cmd worker thread off the low-level hook path.
        dev.shell_hub.shell_enabled.store(true, Ordering::Release);
        let gen = crate::next_nonzero_u64(&dev.shell_hub.shell_gen, 0);
        let _ = Self::ensure_worker(dev);
        let dev = Arc::clone(dev);
        std::thread::spawn(move || {
            if let Ok(mut guard) = dev.shell_hub.shell.lock() {
                let _ = dev.shell_hub.ensure_locked(&dev, &mut guard, gen);
            }
        });
    }

    pub(super) fn stop_sync(&self) {
        // Mark disabled & bump generation FIRST, then kill only older generations WITHOUT waiting
        // for `self.shell` so a blocked `stdin.write_all` unblocks immediately!
        self.shell_enabled.store(false, Ordering::Release);
        let stop_gen = crate::next_nonzero_u64(&self.shell_gen, 0);
        let _ = kill_shared_child_before_gen(&self.shell_child, stop_gen);
        if let Ok(mut guard) = self.shell.lock() {
            if guard.as_ref().is_some_and(|ps| ps.gen < stop_gen) {
                self.clear_locked(&mut guard);
            }
        }
    }

    pub(super) fn stop_async(dev: &Arc<DeviceController>) {
        // Synchronously invalidate generation & disable before async kill/reap so queued worker
        // commands or a racing start thread can NEVER respawn an idle `adb.exe shell`, and carry
        // `stop_gen` so a delayed stop thread NEVER kills a newly started next-generation child.
        dev.shell_hub.shell_enabled.store(false, Ordering::Release);
        let stop_gen = crate::next_nonzero_u64(&dev.shell_hub.shell_gen, 0);
        let dev = Arc::clone(dev);
        std::thread::spawn(move || {
            let _ = kill_shared_child_before_gen(&dev.shell_hub.shell_child, stop_gen);
            if let Ok(mut guard) = dev.shell_hub.shell.lock() {
                if guard.as_ref().is_some_and(|ps| ps.gen < stop_gen) {
                    dev.shell_hub.clear_locked(&mut guard);
                }
            }
        });
    }

    /// Dispatches fast key/voice shell commands through the bounded worker thread
    /// without spawning threads or blocking on I/O inside low-level hooks.
    pub(super) fn send_fast(&self, cmd: String) {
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
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::adb::tests::make_test_controller;
    use crate::adb::transport::FakeAdbTransport;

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
    fn persistent_shell_rejects_stale_generation_after_stop() {
        let fake = Arc::new(FakeAdbTransport::new(vec![], vec![], vec![]));
        let dev = Arc::new(make_test_controller(fake));
        dev.shell_hub.shell_enabled.store(true, Ordering::Release);
        let g1 = dev
            .shell_hub
            .shell_gen
            .fetch_add(1, Ordering::AcqRel)
            .wrapping_add(1);
        dev.shell_hub.stop_sync();
        assert!(!dev.shell_hub.shell_enabled.load(Ordering::Acquire));
        let mut guard = dev.shell_hub.shell.lock().unwrap();
        assert!(!dev.shell_hub.ensure_locked(&dev, &mut guard, g1));
        assert!(guard.is_none());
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
        dev.shell_hub.shell_enabled.store(true, Ordering::Release);
        let gen = dev
            .shell_hub
            .shell_gen
            .fetch_add(1, Ordering::AcqRel)
            .wrapping_add(1);
        let child_id = dev
            .shell_hub
            .shell_child_seq
            .fetch_add(1, Ordering::AcqRel)
            .wrapping_add(1);
        let child_arc = Arc::new(Mutex::new(Some(child)));
        *dev.shell_hub.shell_child.lock().unwrap() = Some(TrackedChild {
            gen,
            id: child_id,
            child: Arc::clone(&child_arc),
        });
        *dev.shell_hub.shell.lock().unwrap() = Some(PersistentShell {
            id: child_id,
            child: child_arc,
            stdin,
            gen,
        });

        let kill_dev = Arc::clone(&dev);
        let real_wd = ShellWriteWatchdog::new(
            Duration::from_millis(120),
            Arc::new(move |target_id| {
                let _ = kill_shared_child_by_id(&kill_dev.shell_hub.shell_child, target_id);
            }),
        );
        // 64 KiB exceeds Windows' 4 KiB anonymous pipe buffer, deterministically blocking write_all.
        let big_cmd = format!("echo {}", "x".repeat(65_536));
        let started = Instant::now();
        assert!(dev.shell_hub.dispatch_fast_cmd(&dev, gen, &big_cmd, &real_wd));
        assert!(
            started.elapsed() < Duration::from_secs(3),
            "hung persistent shell write did not unblock via watchdog"
        );
        assert!(dev.shell_hub.shell.lock().unwrap().is_none());
        assert!(dev.shell_hub.shell_child.lock().unwrap().is_none());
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
        dev.shell_hub.shell_enabled.store(true, Ordering::Release);
        dev.shell_hub.shell_gen.store(3, Ordering::Release);
        let child_id = dev
            .shell_hub
            .shell_child_seq
            .fetch_add(1, Ordering::AcqRel)
            .wrapping_add(1);
        let child_arc = Arc::new(Mutex::new(Some(child_new)));
        *dev.shell_hub.shell_child.lock().unwrap() = Some(TrackedChild {
            gen: 3,
            id: child_id,
            child: Arc::clone(&child_arc),
        });
        *dev.shell_hub.shell.lock().unwrap() = Some(PersistentShell {
            id: child_id,
            child: Arc::clone(&child_arc),
            stdin: stdin_new,
            gen: 3,
        });

        // Delayed old stop (stop_gen=2) and same-gen (3) must NOT kill gen=3 child!
        assert!(!kill_shared_child_before_gen(&dev.shell_hub.shell_child, 2));
        assert!(!kill_shared_child_before_gen(&dev.shell_hub.shell_child, 3));
        assert!(dev.shell_hub.shell_child.lock().unwrap().is_some());
        assert!(dev.shell_hub.shell.lock().unwrap().as_ref().unwrap().is_running());

        // Newer stop (stop_gen=4) MUST kill and reap gen=3 cleanly.
        assert!(kill_shared_child_before_gen(&dev.shell_hub.shell_child, 4));
        assert!(dev.shell_hub.shell_child.lock().unwrap().is_none());
        assert!(!dev.shell_hub.shell.lock().unwrap().as_ref().unwrap().is_running());

        // Clean up PersistentShell wrapper.
        let mut guard = dev.shell_hub.shell.lock().unwrap();
        dev.shell_hub.clear_locked(&mut guard);
        assert!(guard.is_none());
    }
}
