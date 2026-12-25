use super::DeviceController;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::Mutex;
use std::time::{Duration, Instant};

pub(super) struct JarDeployer {
    assets_dir: PathBuf,
    verified: Mutex<Option<String>>,
    lock: Mutex<()>,
}

impl JarDeployer {
    pub(super) fn new(assets_dir: PathBuf) -> Self {
        Self {
            assets_dir,
            verified: Mutex::new(None),
            lock: Mutex::new(()),
        }
    }

    pub(super) fn reset(&self) {
        if let Ok(mut g) = self.verified.lock() {
            *g = None;
        }
    }
}

const JARS: [&str; 3] = [
    "MiTVDaemon.jar",
    "MtkDirectTool.jar",
    "MiTVEdge.jar",
];

fn local_size(file: &Path) -> Result<u64, String> {
    file.metadata()
        .ok()
        .filter(|m| m.is_file() && m.len() > 0)
        .map(|m| m.len())
        .ok_or_else(|| format!("文件缺失或为空：{}", file.display()))
}

fn remaining_ms(deadline: Instant, limit: u64) -> Result<u64, String> {
    let ms = deadline.saturating_duration_since(Instant::now()).as_millis() as u64;
    if ms < 100 {
        return Err("部署超时".into());
    }
    Ok(ms.min(limit))
}

fn transient(reason: &str) -> bool {
    let msg = reason.to_ascii_lowercase();
    // ADB sync may fail without any diagnostic during a Wi-Fi transition.
    msg.is_empty() || [
        "timeout", "timed out", "offline", "connection reset", "connection aborted",
        "connection refused", "broken pipe", "closed", "eof", "protocol fault",
        "failed to read response", "transport error", "size mismatch",
    ].iter().any(|s| msg.contains(s))
}

fn retry_push(
    deadline: Instant,
    mut attempt: impl FnMut() -> Result<(), String>,
    mut sleep: impl FnMut(Duration),
) -> Result<(), String> {
    for delay in [250, 500, 0] {
        remaining_ms(deadline, 8000)?;
        let Err(reason) = attempt() else { return Ok(()) };
        if delay == 0 || !transient(&reason) {
            return Err(if reason.is_empty() { "ADB 未返回错误详情".into() } else { reason });
        }
        let wait = Duration::from_millis(delay);
        if deadline.saturating_duration_since(Instant::now()) <= wait {
            return Err("部署超时".into());
        }
        diag_log!("ADB", "retry push in {}ms: {}", delay, reason);
        sleep(wait);
    }
    unreachable!()
}

fn command_error(rc: i32, out: &str, err: &str) -> String {
    let detail = if err.trim().is_empty() { out } else { err };
    if detail.trim().is_empty() && rc < 0 {
        return "timeout".into();
    }
    detail.trim().chars().take(240).collect()
}

fn staging_path(remote: &str) -> String {
    // Recovery and manual connects can push the same server concurrently.
    static NEXT_UPLOAD: AtomicU64 = AtomicU64::new(0);
    let id = NEXT_UPLOAD.fetch_add(1, Ordering::Relaxed);
    format!("{remote}.mikvm-{}-{id}.tmp", std::process::id())
}

impl DeviceController {
    // Only fixed application paths are used for remote names. Keep the previous
    // working file intact if sync disconnects halfway through a transfer.
    fn push_verified(
        &self, addr: &str, file: &Path, remote: &str, size: u64, deadline: Instant,
    ) -> Result<(), String> {
        let local = file.to_str().ok_or("无法读取本地文件路径")?;
        let tmp = staging_path(remote);
        let install = format!(
            "chmod 644 {tmp} && ( [ \"$(wc -c < {tmp})\" -eq {size} ] || \
             {{ echo 'size mismatch'; exit 1; }} ) && mv -f {tmp} {remote} && echo OK"
        );
        let result = retry_push(deadline, || {
            if self.tv_address() != addr {
                return Err("电视地址已变更".into());
            }
            let (rc, out, err) = self.run_adb(
                &["-s", addr, "push", local, &tmp], remaining_ms(deadline, 8000)?,
            );
            if rc != 0 {
                return Err(command_error(rc, &out, &err));
            }
            let (rc, out, err) = self.shell_at(addr, &install, remaining_ms(deadline, 2500)?);
            if rc != 0 || out.trim() != "OK" {
                return Err(command_error(rc, &out, &err));
            }
            Ok(())
        }, std::thread::sleep);
        if result.is_err() {
            let _ = self.shell_at(addr, &format!("rm -f {tmp}"), 650);
        }
        result.map_err(|reason| format!("部署 {remote} 失败：{reason}"))
    }

    pub(crate) fn ensure_server_deployed(
        &self, addr: &str, path: &Path, remote: &str,
    ) -> Result<u64, String> {
        let size = local_size(path)?;
        let deadline = Instant::now() + Duration::from_secs(12);
        let (rc, out, _) = self.shell_at(addr, &format!("wc -c < {remote} 2>/dev/null"), 2500);
        if rc != 0 || out.trim().parse::<u64>() != Ok(size) {
            self.push_verified(addr, path, remote, size, deadline)?;
        }
        Ok(size)
    }

    pub fn ensure_jars_deployed(&self) {
        // Only background workers take this lock. Settings can invalidate the
        // cache without waiting for sync, and verification is scoped to one TV.
        let Ok(_guard) = self.jars.lock.lock() else { return };
        let addr = self.tv_address();
        if self.jars.verified.lock().is_ok_and(|v| v.as_deref() == Some(&addr)) {
            return;
        }
        let deadline = Instant::now() + Duration::from_secs(15);
        let pid = std::process::id();
        // Also sweep orphaned `.mikvm-*.tmp` staging files from previous crashed runs
        // (preserving any staging files owned by our own PID) in the same single shell call.
        let probe = format!(
            "cd /data/local/tmp && \
             for t in *.mikvm-*.tmp; do case \"$t\" in '*.mikvm-*.tmp'|*.mikvm-{pid}-*.tmp) ;; *) rm -f \"$t\" ;; esac; done; \
             for f in {}; do if [ -r \"$f\" ]; then echo \"$f=$(wc -c < \"$f\")\"; fi; done",
            JARS.join(" ")
        );
        let (rc, out, _) = self.shell_at(&addr, &probe, 2500);
        let mut verified = true;
        for name in JARS {
            let file = self.jars.assets_dir.join(name);
            let result = local_size(&file).and_then(|size| {
                if rc == 0 && remote_matches(&out, name, size) {
                    return Ok(());
                }
                let remote = format!("/data/local/tmp/{name}");
                self.push_verified(&addr, &file, &remote, size, deadline)
            });
            if let Err(reason) = result {
                verified = false;
                diag_log!("ADB", "{}", reason);
                if Instant::now() >= deadline || self.tv_address() != addr {
                    break;
                }
            }
        }
        if verified && self.tv_address() == addr {
            if let Ok(mut cached) = self.jars.verified.lock() {
                *cached = Some(addr);
            }
        }
    }
}

fn remote_matches(out: &str, name: &str, size: u64) -> bool {
    out.lines().any(|line| {
        line.trim().split_once('=').is_some_and(|(file, len)| {
            file == name && len.trim().parse::<u64>() == Ok(size)
        })
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn concurrent_uploads_to_the_same_target_have_private_staging_paths() {
        let remote = "/data/local/tmp/scrcpy-server.jar";
        let other = std::thread::spawn(move || staging_path(remote));
        let first = staging_path(remote);
        let second = other.join().unwrap();
        assert_ne!(first, second);
        for path in [first, second] {
            assert!(path.starts_with(&format!("{remote}.mikvm-")));
            assert!(path.ends_with(".tmp"));
        }
    }

    #[test]
    fn retries_only_transient_push_errors_with_a_deadline() {
        let deadline = Instant::now() + Duration::from_secs(5);
        let mut waits = Vec::new();
        let mut responses = [Err("device offline".into()), Err(String::new()), Ok(())].into_iter();
        assert!(retry_push(deadline, || responses.next().unwrap(), |d| waits.push(d.as_millis())).is_ok());
        assert_eq!(waits, [250, 500]);
        for error in ["Permission denied", "No space left on device", "unauthorized", "not found"] {
            assert!(retry_push(deadline, || Err(error.into()), |_| panic!()).is_err());
        }
        let mut calls = 0;
        assert!(retry_push(deadline, || { calls += 1; Err("size mismatch".into()) }, |_| {}).is_err());
        assert_eq!(calls, 3);
        assert!(retry_push(Instant::now(), || panic!(), |_| panic!()).is_err());
    }

    #[test]
    fn jar_check_requires_each_exact_name_and_size() {
        let sample = "MiTVEdge.jar= 123\r\nMiTVDaemon.jar=15\n";
        assert!(remote_matches(sample, "MiTVEdge.jar", 123));
        assert!(!remote_matches(sample, "MiTVEdge.jar", 12));
        assert!(!remote_matches(sample, "MtkDirectTool.jar", 15));
        assert!(!remote_matches(sample, "Edge.jar", 123));
    }
}
