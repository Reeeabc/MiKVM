use super::{DeviceController, SignalSource};
use std::time::{Duration, Instant};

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
            primary = line
                .split_once("mDisplayId=")
                .map(|(_, id)| id)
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
        } else if focus.is_none()
            && (value.starts_with("Window{") || value.starts_with("ActivityRecord{"))
        {
            focus = Some(Focus::TV);
        }
    }
    focus
}

fn source_probe() -> String {
    format!("src=$(settings get global mitv.tvplayer.hdmi.last.source) || exit $?; \
             echo \"SRC=$src\"; {FOCUS_PROBE}")
}

pub(super) fn status_probe() -> String {
    // Android's mksh exposes the first pipeline status in $PIPESTATUS.
    // Save both before any other command. Only grep's 1 means "no focus lines".
    let mut cmd = source_probe();
    cmd.push_str("; grep_rc=$? dump_rc=${PIPESTATUS:-0}; \
                  [ \"$dump_rc\" -eq 0 ] || exit \"$dump_rc\"; \
                  [ \"$grep_rc\" -le 1 ] || exit \"$grep_rc\"");
    cmd
}

pub(super) fn last_input(out: &str) -> Option<i32> {
    out.lines().find_map(|line| line.trim().strip_prefix("SRC=")?.trim().parse().ok())
}

fn matches_target(out: &str, input: Option<i32>) -> bool {
    match (parse_focus(out), input) {
        (Some(Focus::TV), None) => true,
        (Some(Focus::External), Some(id)) => last_input(out) == Some(id),
        _ => false,
    }
}

fn command_rejected(rc: i32, out: &str, err: &str) -> bool {
    // am start can report an ActivityManager error even with a zero exit code.
    // -1 and adb's 255 may mean a lost reply. Only a read-back can resolve it.
    !matches!(rc, -1 | 0 | 255) || out.lines().chain(err.lines()).any(|line| {
        let s = line.trim_start();
        s.starts_with("Error:") || s.starts_with("Error type ")
            || s.starts_with("Exception occurred") || s.contains("SecurityException")
    })
}

impl DeviceController {
    /// The caller has connected or rediscovered the TV. Issue the action once,
    /// then check the actual input without blocking the UI or replaying HOME.
    pub fn switch_source(&self, addr: &str, target: SignalSource) -> Result<(), String> {
        let epoch = self.device_epoch();
        let input = {
            let cfg = self.cfg.lock().map_err(|_| "无法读取信号源配置")?;
            if !addr.trim().eq_ignore_ascii_case(cfg.tv_address.trim()) {
                return Err("电视地址已变更，请重新切换".into());
            }
            match target {
                SignalSource::TvSystem => None,
                SignalSource::Dp => Some(cfg.dp_input),
                SignalSource::Hdmi1 => Some(cfg.hdmi1_input),
                SignalSource::Hdmi2 => Some(cfg.hdmi2_input),
                SignalSource::Unknown => return Err("未知信号源".into()),
            }
        };
        let cmd = match input {
            Some(id) => format!(
                "am start -a com.xiaomi.mitv.tvplayer.EXTSRC_PLAY -n com.xiaomi.mitv.tvplayer/.ExternalSourceActivity --ei input {id} -f 0x10000000"
            ),
            None => "cmd input keyevent 3".into(),
        };
        let (rc, out, err) = self.shell_at(addr, &cmd, 3500);
        if command_rejected(rc, &out, &err) {
            diag_log!("ADB", "switch {:?} rejected rc={} {} {}", target, rc, err.trim(), out.trim());
            return Err(format!("切换到{}失败，请检查电视 ADB 权限和信号源设置", target.label()));
        }
        let probe = if input.is_some() { source_probe() } else { FOCUS_PROBE.into() };
        let deadline = Instant::now() + Duration::from_millis(2400);
        for delay in [0, 150, 350, 550] {
            let wait = Duration::from_millis(delay);
            if deadline.saturating_duration_since(Instant::now()) <= wait {
                break;
            }
            if !wait.is_zero() {
                std::thread::sleep(wait);
            }
            let budget = deadline.saturating_duration_since(Instant::now()).as_millis() as u64;
            if budget < 100
                || self.device_epoch() != epoch
                || !self.tv_address().trim().eq_ignore_ascii_case(addr.trim())
            {
                break;
            }
            let (status, live, _) = self.shell_at(addr, &probe, budget.min(1000));
            if status == 0
                && matches_target(&live, input)
                && self.device_epoch() == epoch
                && self.tv_address().trim().eq_ignore_ascii_case(addr.trim())
            {
                if input.is_some() {
                    self.remember_external_source_for(addr, epoch, target);
                }
                diag_log!("ADB", "switch {:?} confirmed rc={}", target, rc);
                return Ok(());
            }
        }
        diag_log!("ADB", "switch {:?} unconfirmed rc={} {}", target, rc, err.trim());
        Err(format!("未能确认已切换到{}，请检查电视当前画面", target.label()))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn missing_focus_keeps_the_last_input_but_cannot_confirm_a_switch() {
        for focus in ["", "Display #0:", "mCurrentFocus=null\nmFocusedApp=null"] {
            let out = format!("SRC=23\n{focus}");
            assert_eq!(last_input(&out), Some(23));
            assert_eq!(parse_focus(&out), None);
            assert!(!matches_target(&out, Some(23)));
            assert!(!matches_target(&out, None));
        }
    }

    #[test]
    fn switch_confirmation_requires_live_focus_and_exact_external_input() {
        let tv = "SRC=23\nmCurrentFocus=Window{launcher}";
        let hdmi = "SRC=23\nmFocusedApp=ActivityRecord{ExternalSourceActivity}";
        assert!(matches_target(tv, None));
        assert!(!matches_target(tv, Some(23)));
        assert!(matches_target(hdmi, Some(23)));
        assert!(!matches_target(hdmi, Some(29)));
        assert!(!matches_target(hdmi, None));
        assert!(!matches_target("SRC=23\nmCurrentFocus=null", None));
        assert!(!matches_target("mCurrentFocus=Window{ExternalSourceActivity}", Some(29)));
    }

    #[test]
    fn activity_errors_are_not_success_even_with_zero_exit_status() {
        assert!(command_rejected(1, "", ""));
        assert!(command_rejected(0, "Starting: Intent\nError type 3", ""));
        assert!(command_rejected(0, "", "Error: Activity not started"));
        assert!(!command_rejected(0, "", "Warning: Activity not started, intent delivered"));
        assert!(!command_rejected(-1, "", "timeout"));
        assert!(!command_rejected(255, "", "closed"));
    }

    #[test]
    fn external_source_focus_detection() {
        let dp_out = "  mCurrentFocus=Window{2872f13 u0 com.xiaomi.mitv.tvplayer/com.xiaomi.mitv.tvplayer.ExternalSourceActivity}\n";
        assert_eq!(parse_focus(dp_out), Some(Focus::External));
        let tv_out = "  mCurrentFocus=Window{1e2106e u0 app.orchard.tv/app.orchard.tv.MainActivity}\n";
        assert_eq!(parse_focus(tv_out), Some(Focus::TV));
        assert_eq!(parse_focus("mCurrentFocus=null\nmFocusedApp=null"), None);
        assert_eq!(
            parse_focus("mCurrentFocus=null\nmFocusedApp=ActivityRecord{u0 tv/Home}"),
            Some(Focus::TV)
        );
        assert_eq!(parse_focus(""), None);
    }

    #[test]
    fn history_and_secondary_displays_cannot_trigger_a_return() {
        let other = "Display: mDisplayId=7 rootTasks=1\nmFocusedApp=ActivityRecord{ExternalSourceActivity}";
        let tv = "Display: mDisplayId=0 rootTasks=1\nmCurrentFocus=Window{tv/Home}";
        let history = "WINDOW MANAGER LAST ANR (dumpsys window lastanr)\nmCurrentFocus=Window{ExternalSourceActivity}";
        assert!(FOCUS_PROBE.starts_with("dumpsys window displays |"));
        assert_eq!(parse_focus(history), None);
        assert_eq!(
            parse_focus(&format!("{history}\nWINDOW MANAGER DISPLAY CONTENTS\n{tv}")),
            Some(Focus::TV)
        );
        for sample in [format!("{other}\n{tv}"), format!("SRC=29\n{tv}\n{other}\nBL=50")] {
            assert_eq!(parse_focus(&sample), Some(Focus::TV));
        }
        assert_eq!(parse_focus(other), None);
        assert_eq!(
            parse_focus("Display #0:\nmCurrentFocus=null\nmFocusedApp=ActivityRecord{ExternalSourceActivity}"),
            Some(Focus::External)
        );
        assert_eq!(
            parse_focus("mCurrentFocus=Window{A}\nmCurrentFocus=Window{ExternalSourceActivity}"),
            None
        );
    }
}
