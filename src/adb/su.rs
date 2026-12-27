//! Detect the TV's su syntax with read-only probes, never by replaying a slider write.
use super::DeviceController;
use std::sync::Mutex;
use std::time::{Duration, Instant};

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) enum SuMode {
    Legacy,
    Aosp,
    Unavailable,
}

impl SuMode {
    pub(super) fn wrap_system_cmd(self, inner: &str) -> Option<String> {
        let su = match self {
            Self::Legacy => "su 1000 -c",
            Self::Aosp => "su 1000 sh -c",
            Self::Unavailable => return None,
        };
        Some(format!("{su} '{inner}'"))
    }

    pub(super) fn daemon_launch(self) -> Option<String> {
        self.wrap_system_cmd(
            "CLASSPATH=/data/local/tmp/MiTVDaemon.jar /system/bin/app_process /data/local/tmp MiTVDaemon",
        )
    }
}

struct Entry {
    addr: String,
    epoch: u64,
    mode: SuMode,
    checked: Instant,
}

#[derive(Default)]
pub(super) struct SuCache(Mutex<Option<Entry>>);

impl SuCache {
    pub(super) fn clear(&self) {
        if let Ok(mut entry) = self.0.lock() {
            *entry = None;
        }
    }
}

impl DeviceController {
    // Only background status/slider workers take this lock. Serialize their first probe
    // so opening the flyout during refresh cannot trigger two SU authorization prompts.
    pub(super) fn su_mode(&self, addr: &str, epoch: u64) -> SuMode {
        let addr = addr.trim();
        let current = || {
            !addr.is_empty()
                && self.device_epoch() == epoch
                && self.tv_address().trim().eq_ignore_ascii_case(addr)
        };
        let Ok(mut cache) = self.su.0.lock() else {
            return SuMode::Unavailable;
        };
        if !current() {
            return SuMode::Unavailable;
        }
        if let Some(entry) = cache.as_ref() {
            if entry.epoch == epoch
                && entry.addr.eq_ignore_ascii_case(addr)
                && (entry.mode != SuMode::Unavailable
                    || entry.checked.elapsed() < Duration::from_secs(60))
            {
                return entry.mode;
            }
        }

        let mut mode = SuMode::Unavailable;
        for (candidate, cmd) in [
            (SuMode::Legacy, "su 1000 -c 'id'"),
            (SuMode::Aosp, "su 1000 sh -c 'id'"),
        ] {
            let (rc, out, err) = self.shell_at(addr, cmd, 2000);
            if !current() || rc < 0 {
                // Transport errors do not say anything about SU support.
                return SuMode::Unavailable;
            }
            if rc == 0
                && out.lines().any(|line| {
                    matches!(
                        line.split_whitespace().next(),
                        Some("uid=1000" | "uid=1000(system)")
                    )
                })
            {
                mode = candidate;
                break;
            }
            if rc == 127 && err.contains("su: not found") {
                break;
            }
        }
        diag_log!("ADB", "slider su={:?}", mode);
        *cache = Some(Entry {
            addr: addr.to_string(),
            epoch,
            mode,
            checked: Instant::now(),
        });
        mode
    }
}

#[cfg(test)]
mod tests {
    use crate::adb::{tests::make_test_controller, transport::FakeAdbTransport};
    use std::sync::Arc;

    #[test]
    fn transient_transport_failure_does_not_cache_rootless_or_replay_over_aosp() {
        let fake = Arc::new(FakeAdbTransport::new(
            vec![],
            vec![],
            vec![(-1, "", "timeout"), (0, "uid=1000(system)", "")],
        ));
        let dev = make_test_controller(Arc::clone(&fake));
        let addr = dev.tv_address();
        assert_eq!(dev.su_mode(&addr, dev.device_epoch()), super::SuMode::Unavailable);
        assert_eq!(dev.su_mode(&addr, dev.device_epoch()), super::SuMode::Legacy);
        assert_eq!(*fake.shell_cmds.lock().unwrap(), ["su 1000 -c 'id'"; 2]);
    }

    #[test]
    fn daemon_launch_preserves_legacy_and_selects_aosp_only_after_verified_system_uid() {
        let fake = Arc::new(FakeAdbTransport::new(
            vec![],
            vec![],
            vec![
                (0, "uid=1000(system) gid=1000(system)", ""),
                (1, "", "su: failed to exec -c: Permission denied"),
                (0, "uid=1000(system) gid=1000(system)", ""),
                (0, "uid=10000(app)", ""),
                (0, "uid=2000(shell) groups=1000(system)", ""),
            ],
        ));
        let dev = make_test_controller(Arc::clone(&fake));
        let addr = dev.tv_address();
        let launch = || dev.su_mode(&addr, dev.device_epoch()).daemon_launch();
        let legacy = "su 1000 -c 'CLASSPATH=/data/local/tmp/MiTVDaemon.jar /system/bin/app_process /data/local/tmp MiTVDaemon'";
        assert_eq!(launch().as_deref(), Some(legacy));
        assert_eq!(launch().as_deref(), Some(legacy));
        assert_eq!(fake.shell_cmds.lock().unwrap().len(), 1);
        dev.on_address_changed();
        let aosp = "su 1000 sh -c 'CLASSPATH=/data/local/tmp/MiTVDaemon.jar /system/bin/app_process /data/local/tmp MiTVDaemon'";
        assert_eq!(launch().as_deref(), Some(aosp));
        dev.reset_stale_connections();
        assert_eq!(launch(), None);
        assert_eq!(launch(), None);
        assert_eq!(fake.shell_cmds.lock().unwrap().len(), 5);
    }

    #[test]
    fn system_edge_cmd_reuses_detected_su_mode() {
        let fake = Arc::new(FakeAdbTransport::new(
            vec![],
            vec![],
            vec![
                (1, "", "su: failed to exec -c: Permission denied"),
                (0, "uid=1000(system)", ""),
            ],
        ));
        let dev = make_test_controller(fake);
        let addr = dev.tv_address();
        assert_eq!(
            dev.system_edge_cmd(&addr, "LEFT").as_deref(),
            Some("su 1000 sh -c 'CLASSPATH=/data/local/tmp/MiTVEdge.jar /system/bin/app_process /data/local/tmp MiTVEdge LEFT'")
        );
    }
}
