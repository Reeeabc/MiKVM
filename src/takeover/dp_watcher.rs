use super::state::{current_mode, CREATE_NO_WINDOW, WM_DP_RETURNED};
use crate::adb::{parse_focus, DeviceController, Focus, FOCUS_PROBE};
use std::io::{BufRead, BufReader, Write};
use std::os::windows::process::CommandExt;
use std::path::PathBuf;
use std::process::{Command, Stdio};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Arc;
use std::time::Duration;
use windows_sys::Win32::Foundation::{HWND, WPARAM};
use windows_sys::Win32::UI::WindowsAndMessaging::PostMessageW;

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

/// Optimized DP Watcher: reuses a single persistent `adb shell` stream instead of spawning
/// ~5500 short-lived `adb.exe` processes per hour during long multi-screen sessions!
pub(super) fn spawn_dp_return_watcher(
    dev: Arc<DeviceController>,
    adb_path: PathBuf,
    addr: String,
    host_hwnd: usize,
    session_gen: u32,
    stop: Arc<AtomicBool>,
) {
    std::thread::spawn(move || {
        std::thread::sleep(Duration::from_millis(500));
        let mut detector = ReturnDetector::default();
        let probe = format!("{FOCUS_PROBE}; echo __MK_END__\n");

        let spawn_shell = || {
            let mut ch = Command::new(&adb_path)
                .args(["-s", &addr, "shell"])
                .stdin(Stdio::piped())
                .stdout(Stdio::piped())
                .stderr(Stdio::null())
                .creation_flags(CREATE_NO_WINDOW)
                .spawn()
                .ok()?;
            let sin = ch.stdin.take()?;
            let rdr = BufReader::new(ch.stdout.take()?);
            Some((ch, sin, rdr))
        };

        let mut shell_slot = spawn_shell();
        let mut fallback_ticks: u32 = 0;

        while !stop.load(Ordering::Relaxed) && current_mode().is_session_active() {
            // Periodically re-establish the persistent shell if it dropped earlier
            if shell_slot.is_none() && fallback_ticks >= 3 {
                fallback_ticks = 0;
                shell_slot = spawn_shell();
            }

            let mut out = String::new();
            let mut used_persistent = false;

            if let Some((_, ref mut sin, ref mut rdr)) = shell_slot {
                if sin.write_all(probe.as_bytes()).is_ok() && sin.flush().is_ok() {
                    let mut line = String::new();
                    loop {
                        line.clear();
                        match rdr.read_line(&mut line) {
                            Ok(0) | Err(_) => {
                                break;
                            }
                            Ok(_) => {
                                if line.trim() == "__MK_END__" {
                                    used_persistent = true;
                                    break;
                                }
                                out.push_str(&line);
                            }
                        }
                    }
                }
            }

            let focus = if used_persistent {
                fallback_ticks = 0;
                parse_focus(&out)
            } else {
                // Clean up dead pipe and fall back once to single adb call
                if let Some((mut ch, sin, rdr)) = shell_slot.take() {
                    drop(sin);
                    drop(rdr);
                    let _ = ch.kill();
                    let _ = ch.wait();
                }
                fallback_ticks = fallback_ticks.saturating_add(1);
                dev.query_focus()
            };

            if stop.load(Ordering::Relaxed) || !current_mode().is_session_active() {
                break;
            }
            if detector.returned(focus) {
                unsafe {
                    PostMessageW(host_hwnd as HWND, WM_DP_RETURNED, session_gen as WPARAM, 0);
                }
                break;
            }

            let sleep_ms = if detector.saw_tv { 1100 } else { 450 };
            // Sleep in small slices so stop() exits promptly
            let mut slept = 0;
            while slept < sleep_ms && !stop.load(Ordering::Relaxed) {
                let step = (sleep_ms - slept).min(150);
                std::thread::sleep(Duration::from_millis(step));
                slept += step;
            }
        }

        if let Some((mut ch, sin, rdr)) = shell_slot {
            drop(sin);
            drop(rdr);
            let _ = ch.kill();
            let _ = ch.wait();
        }
    });
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn external_source_focus_detection() {
        let dp_out = "  mCurrentFocus=Window{2872f13 u0 com.xiaomi.mitv.tvplayer/com.xiaomi.mitv.tvplayer.ExternalSourceActivity}\n";
        assert_eq!(parse_focus(dp_out), Some(Focus::External));
        let tv_out = "  mCurrentFocus=Window{1e2106e u0 app.orchard.tv/app.orchard.tv.MainActivity}\n";
        assert_eq!(parse_focus(tv_out), Some(Focus::TV));
        assert_eq!(parse_focus("mCurrentFocus=null\nmFocusedApp=null"), None);
        assert_eq!(parse_focus("mCurrentFocus=null\nmFocusedApp=ActivityRecord{u0 tv/Home}"), Some(Focus::TV));
        assert_eq!(parse_focus(""), None);
    }

    #[test]
    fn history_and_secondary_displays_cannot_trigger_a_return() {
        let other = "Display: mDisplayId=7 rootTasks=1\nmFocusedApp=ActivityRecord{ExternalSourceActivity}";
        let tv = "Display: mDisplayId=0 rootTasks=1\nmCurrentFocus=Window{tv/Home}";
        let history = "WINDOW MANAGER LAST ANR (dumpsys window lastanr)\nmCurrentFocus=Window{ExternalSourceActivity}";
        assert!(FOCUS_PROBE.starts_with("dumpsys window displays |"));
        assert_eq!(parse_focus(history), None);
        assert_eq!(parse_focus(&format!("{history}\nWINDOW MANAGER DISPLAY CONTENTS\n{tv}")), Some(Focus::TV));
        for sample in [format!("{other}\n{tv}"), format!("SRC=29\n{tv}\n{other}\nBL=50")] {
            assert_eq!(parse_focus(&sample), Some(Focus::TV));
        }
        assert_eq!(parse_focus(other), None);
        assert_eq!(parse_focus("Display #0:\nmCurrentFocus=null\nmFocusedApp=ActivityRecord{ExternalSourceActivity}"), Some(Focus::External));
        assert_eq!(parse_focus("mCurrentFocus=Window{A}\nmCurrentFocus=Window{ExternalSourceActivity}"), None);
    }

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
