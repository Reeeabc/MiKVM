use std::fs::{self, OpenOptions};
use std::io::Write;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Mutex, OnceLock};

const MAX_LOG_BYTES: u64 = 512 * 1024;

static ENABLED: AtomicBool = AtomicBool::new(false);
static LOG_PATH: OnceLock<PathBuf> = OnceLock::new();
static LOG_WRITE_LOCK: Mutex<()> = Mutex::new(());

#[repr(C)]
#[derive(Clone, Copy)]
struct SystemTimeWin {
    year: u16,
    month: u16,
    day_of_week: u16,
    day: u16,
    hour: u16,
    minute: u16,
    second: u16,
    milliseconds: u16,
}

#[link(name = "kernel32")]
extern "system" {
    fn GetLocalTime(lp_system_time: *mut SystemTimeWin);
}

fn format_timestamp(st: SystemTimeWin) -> String {
    format!(
        "{:04}-{:02}-{:02} {:02}:{:02}:{:02}.{:03}",
        st.year, st.month, st.day, st.hour, st.minute, st.second, st.milliseconds
    )
}

fn now_timestamp() -> String {
    let mut st = SystemTimeWin {
        year: 0,
        month: 0,
        day_of_week: 0,
        day: 0,
        hour: 0,
        minute: 0,
        second: 0,
        milliseconds: 0,
    };
    unsafe {
        GetLocalTime(&mut st);
    }
    format_timestamp(st)
}

pub fn init(log_path: PathBuf, enabled: bool) {
    let _ = LOG_PATH.set(log_path);
    ENABLED.store(enabled, Ordering::Release);
    if enabled {
        log_line("INIT", "MiKVM diagnostic logging enabled");
    }
}

pub fn set_enabled(enabled: bool) {
    let prev = ENABLED.swap(enabled, Ordering::AcqRel);
    if prev != enabled {
        if enabled {
            log_line("INIT", "MiKVM diagnostic logging enabled");
        } else {
            log_line_forced("INIT", "MiKVM diagnostic logging disabled by user");
        }
    }
}

pub fn log_path() -> Option<PathBuf> {
    LOG_PATH.get().cloned()
}

#[inline]
pub fn is_enabled() -> bool {
    ENABLED.load(Ordering::Relaxed)
}

fn rotate_if_oversized(path: &Path, max_bytes: u64) {
    let len = fs::metadata(path).map(|m| m.len()).unwrap_or(0);
    if len >= max_bytes {
        let mut old_name = path.as_os_str().to_os_string();
        old_name.push(".old");
        let old_path = PathBuf::from(old_name);
        let _ = fs::remove_file(&old_path);
        if fs::rename(path, &old_path).is_err() && len >= max_bytes.saturating_mul(2) {
            // If `.old` is locked by another viewer so rotation keeps failing, truncate in place
            // at the 2x hard cap so `mikvm.log` never grows without bound.
            let _ = OpenOptions::new().write(true).truncate(true).open(path);
        }
    }
}

fn append_line_to(path: &Path, tag: &str, msg: &str, max_bytes: u64) {
    rotate_if_oversized(path, max_bytes);
    if let Ok(mut f) = OpenOptions::new().create(true).append(true).open(path) {
        let ts = now_timestamp();
        let _ = writeln!(f, "[{}] [{}] {}", ts, tag, msg);
    }
}

fn write_line_if_enabled(enabled: bool, path: &Path, tag: &str, msg: &str) {
    if !enabled {
        return;
    }
    let _write_guard = LOG_WRITE_LOCK.lock().unwrap_or_else(|e| e.into_inner());
    append_line_to(path, tag, msg, MAX_LOG_BYTES);
}

pub fn log_line(tag: &str, msg: &str) {
    if !is_enabled() {
        return;
    }
    let Some(path) = LOG_PATH.get() else {
        return;
    };
    write_line_if_enabled(true, path, tag, msg);
}

/// Serialized forced write for normal-path transitions (e.g. logging the user disabling debug logs).
fn log_line_forced(tag: &str, msg: &str) {
    let Some(path) = LOG_PATH.get() else {
        return;
    };
    let _write_guard = LOG_WRITE_LOCK.lock().unwrap_or_else(|e| e.into_inner());
    append_line_to(path, tag, msg, MAX_LOG_BYTES);
}

/// Lock-free path lookup + best-effort non-blocking write reserved strictly for the fatal panic hook
/// so panics during logging never self-deadlock or silently drop crash records.
fn log_panic_always(tag: &str, msg: &str) {
    let Some(path) = LOG_PATH.get() else {
        return;
    };
    let _write_guard = LOG_WRITE_LOCK.try_lock().ok();
    append_line_to(path, tag, msg, MAX_LOG_BYTES);
}

/// Installs a panic hook that persists crash location and message to `mikvm.log`
/// right before `panic = "abort"` terminates the process.
pub fn install_panic_hook() {
    std::panic::set_hook(Box::new(|info| {
        let thread = std::thread::current();
        let tname = thread.name().unwrap_or("unnamed");
        let loc = info
            .location()
            .map(|l| format!("{}:{}:{}", l.file(), l.line(), l.column()))
            .unwrap_or_else(|| "unknown".to_string());
        let payload = if let Some(s) = info.payload().downcast_ref::<&str>() {
            (*s).to_string()
        } else if let Some(s) = info.payload().downcast_ref::<String>() {
            s.clone()
        } else {
            "non-string panic payload".to_string()
        };
        log_panic_always(
            "PANIC",
            &format!("thread={} at={} msg={}", tname, loc, payload),
        );
    }));
}

#[macro_export]
macro_rules! diag_log {
    ($tag:expr, $($arg:tt)*) => {
        if $crate::diag::is_enabled() {
            $crate::diag::log_line($tag, &format!($($arg)*));
        }
    };
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::time::{SystemTime, UNIX_EPOCH};

    fn temp_log(name: &str) -> PathBuf {
        let nanos = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .map(|d| d.as_nanos())
            .unwrap_or(0);
        std::env::temp_dir().join(format!(
            "mikvm_diag_{}_{}_{}.log",
            name,
            std::process::id(),
            nanos
        ))
    }

    #[test]
    fn timestamp_formatting() {
        let st = SystemTimeWin {
            year: 2026,
            month: 11,
            day_of_week: 5,
            day: 27,
            hour: 0,
            minute: 5,
            second: 9,
            milliseconds: 42,
        };
        assert_eq!(format_timestamp(st), "2026-11-27 00:05:09.042");
    }

    #[test]
    fn append_and_rotate_log_file() {
        let path = temp_log("rot");
        let old_path = PathBuf::from(format!("{}.old", path.display()));
        append_line_to(&path, "TEST", "first line", 64);
        let text1 = fs::read_to_string(&path).expect("read first");
        assert!(text1.contains("[TEST] first line"));

        // Exceed 64-byte rotation cap so next write rotates previous log into .old
        append_line_to(
            &path,
            "TEST",
            "second line that pushes size past rotation limit",
            64,
        );
        append_line_to(&path, "TEST", "third line after rotate", 64);
        let text_new = fs::read_to_string(&path).expect("read rotated");
        assert!(text_new.contains("third line after rotate"));
        assert!(old_path.exists());

        // Hard-cap fallback: if `.old` is blocked (e.g. directory or locked file) and log exceeds 2x cap,
        // `rotate_if_oversized` truncates in place instead of growing unbounded.
        let path_cap = temp_log("cap");
        let blocked_old = PathBuf::from(format!("{}.old", path_cap.display()));
        fs::create_dir_all(&blocked_old).unwrap();
        fs::write(&path_cap, vec![b'x'; 140]).unwrap();
        append_line_to(&path_cap, "TEST", "fresh after hard cap", 64);
        let capped_text = fs::read_to_string(&path_cap).expect("read capped");
        assert!(capped_text.contains("fresh after hard cap"));
        assert!(capped_text.len() < 100);
        let _ = fs::remove_file(&path_cap);
        let _ = fs::remove_dir_all(&blocked_old);

        let _ = fs::remove_file(&path);
        let _ = fs::remove_file(&old_path);
    }

    #[test]
    fn disabled_mode_creates_no_file() {
        let path = temp_log("off");
        write_line_if_enabled(false, &path, "TEST", "should never be written");
        assert!(!path.exists());

        // Critical always-on panic logging still persists even when DebugLog=False
        append_line_to(&path, "PANIC", "fatal crash record", MAX_LOG_BYTES);
        let text = fs::read_to_string(&path).expect("read fatal record");
        assert!(text.contains("[PANIC] fatal crash record"));
        let _ = fs::remove_file(&path);
    }
}
