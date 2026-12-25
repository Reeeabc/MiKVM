//! Independent serial Win32 desktop integration tests.
//! Run with: `cargo test --locked --test win32_integration -- --test-threads=1`
#![cfg(windows)]

mod config {
    pub fn to_wide(s: &str) -> Vec<u16> {
        s.encode_utf16().chain(std::iter::once(0)).collect()
    }

    pub fn from_wide(buf: &[u16]) -> String {
        let len = buf.iter().position(|&c| c == 0).unwrap_or(buf.len());
        String::from_utf16_lossy(&buf[..len])
    }
}

#[allow(dead_code)]
#[path = "../src/clipboard/win32.rs"]
mod clipboard;

#[allow(dead_code)]
#[path = "../src/update_script.rs"]
mod update_script;

use std::ffi::c_void;
use std::fs;
use std::os::windows::process::CommandExt;
use std::path::PathBuf;
use std::process::Command;
use std::ptr;
use std::sync::atomic::{AtomicIsize, Ordering};
use std::sync::{Mutex, Once};
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};
use windows_sys::Win32::Foundation::{
    CloseHandle, GetLastError, ERROR_ALREADY_EXISTS, GlobalFree, HANDLE, HWND, LPARAM, LRESULT,
    WPARAM,
};
use windows_sys::Win32::System::DataExchange::{
    CloseClipboard, EmptyClipboard, OpenClipboard, RegisterClipboardFormatW, SetClipboardData,
};
use windows_sys::Win32::System::LibraryLoader::GetModuleHandleW;
use windows_sys::Win32::System::Memory::{GlobalAlloc, GlobalLock, GlobalUnlock, GMEM_MOVEABLE};
use windows_sys::Win32::System::Threading::CREATE_NO_WINDOW;
use windows_sys::Win32::UI::Input::KeyboardAndMouse::{
    SendInput, INPUT, INPUT_0, INPUT_KEYBOARD, KEYBDINPUT, KEYEVENTF_KEYUP, VK_F23, VK_F24,
};
use windows_sys::Win32::UI::WindowsAndMessaging::{
    CallNextHookEx, CreateWindowExW, DefWindowProcW, DestroyWindow, DispatchMessageW,
    MsgWaitForMultipleObjects, PeekMessageW, RegisterClassW, SetWindowsHookExW, TranslateMessage,
    UnhookWindowsHookEx, HHOOK, KBDLLHOOKSTRUCT, MSG, PM_REMOVE, QS_ALLINPUT, WH_KEYBOARD_LL,
    WM_KEYDOWN, WM_KEYUP, WM_SYSKEYDOWN, WM_SYSKEYUP, WNDCLASSW,
};

#[link(name = "kernel32")]
extern "system" {
    fn GetSystemDirectoryW(lp_buffer: *mut u16, u_size: u32) -> u32;
    fn CreateMutexW(
        lp_mutex_attributes: *const c_void,
        b_initial_owner: i32,
        lp_name: *const u16,
    ) -> HANDLE;
    fn OpenMutexW(dw_desired_access: u32, b_inherit_handle: i32, lp_name: *const u16) -> HANDLE;
}

const SYNCHRONIZE: u32 = 0x0010_0000;
const CF_UNICODETEXT_FMT: u32 = 13;
const LLKHF_INJECTED_FLAG: u32 = 0x0000_0010;

/// Defense-in-depth process-wide serialization guard so Win32 clipboard / global hooks never race
/// even if a caller invokes `cargo test` without `--test-threads=1`.
static DESKTOP_TEST_LOCK: Mutex<()> = Mutex::new(());

fn system32_exe(rel_path: &str) -> Option<PathBuf> {
    let mut buf = [0u16; 260];
    let len = unsafe { GetSystemDirectoryW(buf.as_mut_ptr(), buf.len() as u32) } as usize;
    if len > 0 && len < buf.len() {
        let p = PathBuf::from(config::from_wide(&buf[..len])).join(rel_path);
        if p.is_file() {
            return Some(p);
        }
    }
    None
}

struct WindowGuard(HWND);

impl Drop for WindowGuard {
    fn drop(&mut self) {
        if !self.0.is_null() {
            unsafe {
                DestroyWindow(self.0);
            }
        }
    }
}

fn create_hidden_owner_window() -> WindowGuard {
    static REGISTER_ONCE: Once = Once::new();
    const CLS: &str = "MiKVMWin32IntTestOwner";
    let cls_w = config::to_wide(CLS);
    let hinst = unsafe { GetModuleHandleW(ptr::null()) };
    REGISTER_ONCE.call_once(|| unsafe {
        let wc = WNDCLASSW {
            lpfnWndProc: Some(DefWindowProcW),
            hInstance: hinst,
            lpszClassName: cls_w.as_ptr(),
            ..std::mem::zeroed()
        };
        let _ = RegisterClassW(&wc);
    });
    let hwnd = unsafe {
        CreateWindowExW(
            0,
            cls_w.as_ptr(),
            config::to_wide("MiKVM Integration Test").as_ptr(),
            0,
            0,
            0,
            0,
            0,
            ptr::null_mut(),
            ptr::null_mut(),
            hinst,
            ptr::null(),
        )
    };
    assert!(
        !hwnd.is_null(),
        "CreateWindowExW failed err={}",
        unsafe { GetLastError() }
    );
    WindowGuard(hwnd)
}

unsafe fn open_clipboard_retry(owner: HWND) -> bool {
    for attempt in 0..10 {
        if OpenClipboard(owner) != 0 {
            return true;
        }
        if attempt < 9 {
            std::thread::sleep(Duration::from_millis(20));
        }
    }
    false
}

unsafe fn alloc_global_bytes(bytes: &[u8]) -> *mut c_void {
    let hmem = GlobalAlloc(GMEM_MOVEABLE, bytes.len());
    assert!(!hmem.is_null(), "GlobalAlloc failed");
    let dst = GlobalLock(hmem) as *mut u8;
    assert!(!dst.is_null(), "GlobalLock failed");
    ptr::copy_nonoverlapping(bytes.as_ptr(), dst, bytes.len());
    GlobalUnlock(hmem);
    hmem
}

fn set_clipboard_text_with_extra_format(owner: HWND, text: &str, extra_fmt: u32, extra_dword: u32) {
    let wide = config::to_wide(text);
    let text_bytes = unsafe {
        std::slice::from_raw_parts(wide.as_ptr() as *const u8, wide.len() * 2)
    };
    let dword_bytes = extra_dword.to_ne_bytes();
    unsafe {
        let h_text = alloc_global_bytes(text_bytes);
        let h_extra = alloc_global_bytes(&dword_bytes);
        assert!(open_clipboard_retry(owner), "OpenClipboard failed");
        assert_ne!(EmptyClipboard(), 0, "EmptyClipboard failed");
        if SetClipboardData(CF_UNICODETEXT_FMT, h_text).is_null() {
            GlobalFree(h_text);
            GlobalFree(h_extra);
            CloseClipboard();
            panic!("SetClipboardData(CF_UNICODETEXT) failed");
        }
        if SetClipboardData(extra_fmt, h_extra).is_null() {
            GlobalFree(h_extra);
            CloseClipboard();
            panic!("SetClipboardData(extra_fmt={}) failed", extra_fmt);
        }
        CloseClipboard();
    }
}

fn empty_clipboard_best_effort(owner: HWND) {
    unsafe {
        if open_clipboard_retry(owner) {
            let _ = EmptyClipboard();
            CloseClipboard();
        }
    }
}

#[test]
fn real_win32_clipboard_read_write_and_privacy_format_filtering() {
    let _serial = DESKTOP_TEST_LOCK.lock().unwrap_or_else(|e| e.into_inner());
    let owner = create_hidden_owner_window();

    // Preserve any existing non-sensitive text on developer machines and restore on Drop.
    let prior_text = clipboard::read_pc_clipboard_text();
    struct ClipboardCleanup {
        owner: HWND,
        prior: Option<String>,
    }
    impl Drop for ClipboardCleanup {
        fn drop(&mut self) {
            if let Some(ref text) = self.prior {
                let _ = clipboard::write_pc_clipboard_text(self.owner, text);
            } else {
                empty_clipboard_best_effort(self.owner);
            }
        }
    }
    let _restore = ClipboardCleanup {
        owner: owner.0,
        prior: prior_text,
    };

    // 1. Plain CF_UNICODETEXT roundtrip via real src/clipboard.rs
    let sample = "MiKVM Win32 剪贴板集成测试 🚀";
    let seq = clipboard::write_pc_clipboard_text(owner.0, sample)
        .expect("write_pc_clipboard_text should succeed on interactive Win32 desktop");
    assert_eq!(clipboard::clipboard_sequence(), seq);
    assert_eq!(clipboard::read_pc_clipboard_text().as_deref(), Some(sample));

    // 2. Real ExcludeClipboardContentFromMonitorProcessing privacy format MUST block read
    let fmt_exclude_monitor = unsafe {
        RegisterClipboardFormatW(
            config::to_wide("ExcludeClipboardContentFromMonitorProcessing").as_ptr(),
        )
    };
    assert_ne!(fmt_exclude_monitor, 0, "RegisterClipboardFormatW(ExcludeMonitor) failed");
    set_clipboard_text_with_extra_format(
        owner.0,
        "SecretPasswordManagerPayload",
        fmt_exclude_monitor,
        0,
    );
    assert_eq!(
        clipboard::read_pc_clipboard_text(),
        None,
        "clipboard marked with ExcludeClipboardContentFromMonitorProcessing must be blocked"
    );

    // 3. Real CanIncludeInClipboardHistory = 0 MUST block read, while = 1 MUST allow read
    let fmt_history = unsafe {
        RegisterClipboardFormatW(config::to_wide("CanIncludeInClipboardHistory").as_ptr())
    };
    assert_ne!(fmt_history, 0, "RegisterClipboardFormatW(CanIncludeInClipboardHistory) failed");
    set_clipboard_text_with_extra_format(owner.0, "HistoryBlockedSecret", fmt_history, 0);
    assert_eq!(
        clipboard::read_pc_clipboard_text(),
        None,
        "clipboard with CanIncludeInClipboardHistory=0 must be blocked"
    );

    set_clipboard_text_with_extra_format(owner.0, "HistoryAllowedText", fmt_history, 1);
    assert_eq!(
        clipboard::read_pc_clipboard_text().as_deref(),
        Some("HistoryAllowedText"),
        "clipboard with CanIncludeInClipboardHistory=1 must be readable"
    );
}

struct MutexHandleGuard(HANDLE);

impl Drop for MutexHandleGuard {
    fn drop(&mut self) {
        if !self.0.is_null() {
            unsafe {
                CloseHandle(self.0);
            }
        }
    }
}

fn is_mutex_alive(name: &str) -> bool {
    let w = config::to_wide(name);
    let h = unsafe { OpenMutexW(SYNCHRONIZE, 0, w.as_ptr()) };
    if h.is_null() {
        false
    } else {
        unsafe { CloseHandle(h) };
        true
    }
}

#[test]
fn real_mikvm_exe_self_update_ready_handshake_and_backup_cleanup() {
    let _serial = DESKTOP_TEST_LOCK.lock().unwrap_or_else(|e| e.into_inner());
    let ps_exe = system32_exe(r"WindowsPowerShell\v1.0\powershell.exe")
        .expect("System32 PowerShell must exist on Windows");
    let real_exe = PathBuf::from(env!("CARGO_BIN_EXE_MiKVM"));
    assert!(
        real_exe.is_file(),
        "compiled MiKVM.exe missing at {}",
        real_exe.display()
    );
    let real_exe_bytes = fs::read(&real_exe).expect("read compiled MiKVM.exe");

    let stamp = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_nanos())
        .unwrap_or(0);
    let base = std::env::temp_dir().join(format!(
        "mikvm_real_upd_e2e_{}_{}",
        std::process::id(),
        stamp
    ));
    struct DirCleanup(PathBuf);
    impl Drop for DirCleanup {
        fn drop(&mut self) {
            for _ in 0..20 {
                if fs::remove_dir_all(&self.0).is_ok() || !self.0.exists() {
                    break;
                }
                std::thread::sleep(Duration::from_millis(100));
            }
        }
    }
    let _cleanup = DirCleanup(base.clone());

    // Subcase A: Full happy-path E2E using the REAL MiKVM.exe binary with an isolated test mutex
    // and graceful auto-exit timer after signal_update_ready().
    {
        let case_dir = base.join("ok_e2e");
        let temp_root = case_dir.join("tmp");
        let staging = temp_root.join("staging");
        let install = case_dir.join("install");
        let log_path = case_dir.join("updater.log");
        let script_path = temp_root.join("apply_update.ps1");
        let test_mutex = format!("Local\\MiKVM_Test_UpdOk_{}_{}", std::process::id(), stamp);

        fs::create_dir_all(staging.join("assets")).unwrap();
        fs::create_dir_all(install.join("assets")).unwrap();
        fs::write(install.join("MiKVM.exe"), b"OLD_MIKVM_EXE_PLACEHOLDER").unwrap();
        fs::write(install.join("assets\\MiTVDaemon.jar"), b"OLD_DAEMON_JAR").unwrap();
        fs::write(
            install.join("config.ini"),
            "TvAddress=192.168.99.99:5555\r\nDebugLog=False\r\n",
        )
        .unwrap();
        fs::copy(&real_exe, staging.join("MiKVM.exe")).unwrap();
        fs::write(staging.join("assets\\MiTVDaemon.jar"), b"NEW_DAEMON_JAR").unwrap();
        fs::write(&script_path, update_script::APPLY_UPDATE_SCRIPT.as_bytes()).unwrap();

        let out = Command::new(&ps_exe)
            .args([
                "-NoProfile",
                "-NonInteractive",
                "-ExecutionPolicy",
                "Bypass",
                "-File",
            ])
            .arg(&script_path)
            .args(["-OldPid", "-1"])
            .arg("-StagingDir")
            .arg(&staging)
            .arg("-InstallDir")
            .arg(&install)
            .arg("-TargetExe")
            .arg(install.join("MiKVM.exe"))
            .arg("-TempRoot")
            .arg(&temp_root)
            .arg("-LogPath")
            .arg(&log_path)
            .args([
                "-MaxRetries",
                "3",
                "-RetryDelayMs",
                "20",
                "-LaunchReadyTimeoutMs",
                "8000",
            ])
            .env("MIKVM_MUTEX_NAME", &test_mutex)
            .env("MIKVM_EXIT_AFTER_READY_MS", "1200")
            .creation_flags(CREATE_NO_WINDOW)
            .output()
            .expect("spawn apply_update.ps1");

        assert!(
            out.status.success(),
            "apply_update.ps1 failed: stdout={} stderr={}",
            String::from_utf8_lossy(&out.stdout),
            String::from_utf8_lossy(&out.stderr)
        );

        let log_content = fs::read_to_string(&log_path).unwrap_or_default();
        assert!(
            log_content.is_empty(),
            "unexpected updater rollback/error log:\n{}",
            log_content
        );
        assert_eq!(fs::read(install.join("MiKVM.exe")).unwrap(), real_exe_bytes);
        assert_eq!(
            fs::read(install.join("assets\\MiTVDaemon.jar")).unwrap(),
            b"NEW_DAEMON_JAR"
        );
        let preserved_cfg = fs::read_to_string(install.join("config.ini")).unwrap();
        assert!(preserved_cfg.contains("TvAddress=192.168.99.99:5555"));
        assert!(!install.join("MiKVM.exe.upd.bak").exists());
        assert!(!install.join("assets\\MiTVDaemon.jar.upd.bak").exists());
        assert!(!temp_root.exists());

        // Confirm spawned real MiKVM.exe exited cleanly (isolated mutex released & exe unlocked).
        let deadline = Instant::now() + Duration::from_secs(5);
        while is_mutex_alive(&test_mutex) && Instant::now() < deadline {
            std::thread::sleep(Duration::from_millis(50));
        }
        assert!(
            !is_mutex_alive(&test_mutex),
            "spawned MiKVM.exe failed to exit cleanly and still holds {}",
            test_mutex
        );
        let mut removed = false;
        while Instant::now() < deadline {
            if fs::remove_file(install.join("MiKVM.exe")).is_ok() {
                removed = true;
                break;
            }
            std::thread::sleep(Duration::from_millis(50));
        }
        assert!(removed, "install/MiKVM.exe remained locked by a lingering process");
    }

    // Subcase B: Real MiKVM.exe colliding with an already-held isolated test mutex exits code 0
    // BEFORE signal_update_ready(), proving apply_update.ps1 rolls back both EXE and aux files.
    {
        let case_dir = base.join("collide_rollback");
        let temp_root = case_dir.join("tmp");
        let staging = temp_root.join("staging");
        let install = case_dir.join("install");
        let log_path = case_dir.join("updater.log");
        let script_path = temp_root.join("apply_update.ps1");
        let test_mutex = format!("Local\\MiKVM_Test_UpdCol_{}_{}", std::process::id(), stamp);

        let mutex_w = config::to_wide(&test_mutex);
        let held = unsafe { CreateMutexW(ptr::null(), 1, mutex_w.as_ptr()) };
        assert!(!held.is_null() && unsafe { GetLastError() } != ERROR_ALREADY_EXISTS);
        let _held_guard = MutexHandleGuard(held);

        fs::create_dir_all(staging.join("assets")).unwrap();
        fs::create_dir_all(install.join("assets")).unwrap();
        fs::write(install.join("MiKVM.exe"), b"OLD_EXE_BEFORE_COLLISION").unwrap();
        fs::write(install.join("assets\\MiTVDaemon.jar"), b"OLD_JAR_BEFORE_COLLISION").unwrap();
        fs::copy(&real_exe, staging.join("MiKVM.exe")).unwrap();
        fs::write(staging.join("assets\\MiTVDaemon.jar"), b"NEW_JAR_SHOULD_ROLLBACK").unwrap();
        fs::write(&script_path, update_script::APPLY_UPDATE_SCRIPT.as_bytes()).unwrap();

        let out = Command::new(&ps_exe)
            .args([
                "-NoProfile",
                "-NonInteractive",
                "-ExecutionPolicy",
                "Bypass",
                "-File",
            ])
            .arg(&script_path)
            .args(["-OldPid", "-1"])
            .arg("-StagingDir")
            .arg(&staging)
            .arg("-InstallDir")
            .arg(&install)
            .arg("-TargetExe")
            .arg(install.join("MiKVM.exe"))
            .arg("-TempRoot")
            .arg(&temp_root)
            .arg("-LogPath")
            .arg(&log_path)
            .args([
                "-MaxRetries",
                "2",
                "-RetryDelayMs",
                "20",
                "-LaunchReadyTimeoutMs",
                "4000",
            ])
            .env("MIKVM_MUTEX_NAME", &test_mutex)
            .env("MIKVM_EXIT_AFTER_READY_MS", "1200")
            .creation_flags(CREATE_NO_WINDOW)
            .output()
            .expect("spawn apply_update.ps1 rollback case");

        assert!(
            out.status.success(),
            "apply_update.ps1 rollback run failed: {}",
            String::from_utf8_lossy(&out.stderr)
        );
        assert_eq!(
            fs::read(install.join("MiKVM.exe")).unwrap(),
            b"OLD_EXE_BEFORE_COLLISION"
        );
        assert_eq!(
            fs::read(install.join("assets\\MiTVDaemon.jar")).unwrap(),
            b"OLD_JAR_BEFORE_COLLISION"
        );
        assert!(!install.join("MiKVM.exe.upd.bak").exists());
        assert!(!install.join("assets\\MiTVDaemon.jar.upd.bak").exists());
        let log_text = fs::read_to_string(&log_path).expect("rollback log must exist");
        assert!(
            log_text.contains("exited before signaling ready (code=0)"),
            "unexpected rollback log:\n{}",
            log_text
        );
        assert!(log_text.contains("Rolled back MiKVM.exe"));
    }
}

struct HookGuard(HHOOK);

impl Drop for HookGuard {
    fn drop(&mut self) {
        if !self.0.is_null() {
            unsafe {
                UnhookWindowsHookEx(self.0);
            }
        }
    }
}

static FILTER_HOOK_HANDLE: AtomicIsize = AtomicIsize::new(0);
static OBSERVER_HOOK_HANDLE: AtomicIsize = AtomicIsize::new(0);
static FILTER_EVENTS: Mutex<Vec<(u32, u16, bool)>> = Mutex::new(Vec::new());
static OBSERVER_EVENTS: Mutex<Vec<(u32, u16, bool)>> = Mutex::new(Vec::new());

unsafe extern "system" fn filter_kb_proc(code: i32, wp: WPARAM, lp: LPARAM) -> LRESULT {
    if code >= 0 {
        let kb = &*(lp as *const KBDLLHOOKSTRUCT);
        let vk = kb.vkCode as u16;
        let msg = wp as u32;
        if (vk == VK_F23 || vk == VK_F24)
            && matches!(msg, WM_KEYDOWN | WM_KEYUP | WM_SYSKEYDOWN | WM_SYSKEYUP)
        {
            let injected = (kb.flags & LLKHF_INJECTED_FLAG) != 0;
            if let Ok(mut g) = FILTER_EVENTS.try_lock() {
                g.push((msg, vk, injected));
            }
            if vk == VK_F23 {
                // Swallow VK_F23 so the downstream observer hook must NOT receive it.
                return 1;
            }
        }
    }
    CallNextHookEx(FILTER_HOOK_HANDLE.load(Ordering::Relaxed) as HHOOK, code, wp, lp)
}

unsafe extern "system" fn observer_kb_proc(code: i32, wp: WPARAM, lp: LPARAM) -> LRESULT {
    if code >= 0 {
        let kb = &*(lp as *const KBDLLHOOKSTRUCT);
        let vk = kb.vkCode as u16;
        let msg = wp as u32;
        if (vk == VK_F23 || vk == VK_F24)
            && matches!(msg, WM_KEYDOWN | WM_KEYUP | WM_SYSKEYDOWN | WM_SYSKEYUP)
        {
            let injected = (kb.flags & LLKHF_INJECTED_FLAG) != 0;
            if let Ok(mut g) = OBSERVER_EVENTS.try_lock() {
                g.push((msg, vk, injected));
            }
        }
    }
    CallNextHookEx(OBSERVER_HOOK_HANDLE.load(Ordering::Relaxed) as HHOOK, code, wp, lp)
}

fn make_kb_input(vk: u16, key_up: bool) -> INPUT {
    INPUT {
        r#type: INPUT_KEYBOARD,
        Anonymous: INPUT_0 {
            ki: KEYBDINPUT {
                wVk: vk,
                wScan: 0,
                dwFlags: if key_up { KEYEVENTF_KEYUP } else { 0 },
                time: 0,
                dwExtraInfo: 0,
            },
        },
    }
}

#[test]
fn real_wh_keyboard_ll_sendinput_swallow_and_passthrough_smoke() {
    let _serial = DESKTOP_TEST_LOCK.lock().unwrap_or_else(|e| e.into_inner());
    FILTER_EVENTS.lock().unwrap().clear();
    OBSERVER_EVENTS.lock().unwrap().clear();

    // Install observer FIRST, then filter SECOND so Windows invokes filter -> observer in LIFO order.
    let hmod = unsafe { GetModuleHandleW(ptr::null()) };
    let obs_hk = unsafe { SetWindowsHookExW(WH_KEYBOARD_LL, Some(observer_kb_proc), hmod, 0) };
    assert!(
        !obs_hk.is_null(),
        "SetWindowsHookExW(observer) failed err={}",
        unsafe { GetLastError() }
    );
    OBSERVER_HOOK_HANDLE.store(obs_hk as isize, Ordering::Release);
    let obs_guard = HookGuard(obs_hk);

    let flt_hk = unsafe { SetWindowsHookExW(WH_KEYBOARD_LL, Some(filter_kb_proc), hmod, 0) };
    assert!(
        !flt_hk.is_null(),
        "SetWindowsHookExW(filter) failed err={}",
        unsafe { GetLastError() }
    );
    FILTER_HOOK_HANDLE.store(flt_hk as isize, Ordering::Release);
    let flt_guard = HookGuard(flt_hk);

    let inputs = [
        make_kb_input(VK_F23, false),
        make_kb_input(VK_F23, true),
        make_kb_input(VK_F24, false),
        make_kb_input(VK_F24, true),
    ];
    let started = Instant::now();
    let sent = unsafe {
        SendInput(
            inputs.len() as u32,
            inputs.as_ptr(),
            std::mem::size_of::<INPUT>() as i32,
        )
    };
    assert_eq!(
        sent,
        inputs.len() as u32,
        "SendInput failed err={}",
        unsafe { GetLastError() }
    );

    // Pump this thread's Win32 message queue so Windows delivers all WH_KEYBOARD_LL notifications.
    let deadline = Instant::now() + Duration::from_millis(1500);
    while Instant::now() < deadline {
        unsafe {
            let mut msg: MSG = std::mem::zeroed();
            while PeekMessageW(&mut msg, ptr::null_mut(), 0, 0, PM_REMOVE) != 0 {
                TranslateMessage(&msg);
                DispatchMessageW(&msg);
            }
        }
        let flt_len = FILTER_EVENTS.lock().unwrap().len();
        let obs_len = OBSERVER_EVENTS.lock().unwrap().len();
        if flt_len >= 4 && obs_len >= 2 {
            break;
        }
        unsafe {
            MsgWaitForMultipleObjects(0, ptr::null(), 0, 20, QS_ALLINPUT);
        }
    }
    let elapsed = started.elapsed();

    // Unhook immediately before assertions (RAII guards also guarantee cleanup on any panic).
    drop(flt_guard);
    drop(obs_guard);
    FILTER_HOOK_HANDLE.store(0, Ordering::Release);
    OBSERVER_HOOK_HANDLE.store(0, Ordering::Release);

    let filter_seen = FILTER_EVENTS.lock().unwrap().clone();
    let observer_seen = OBSERVER_EVENTS.lock().unwrap().clone();

    assert_eq!(
        filter_seen,
        vec![
            (WM_KEYDOWN, VK_F23, true),
            (WM_KEYUP, VK_F23, true),
            (WM_KEYDOWN, VK_F24, true),
            (WM_KEYUP, VK_F24, true),
        ],
        "filter WH_KEYBOARD_LL did not receive all injected events cleanly (elapsed={:?})",
        elapsed
    );
    assert_eq!(
        observer_seen,
        vec![(WM_KEYDOWN, VK_F24, true), (WM_KEYUP, VK_F24, true)],
        "observer WH_KEYBOARD_LL must see passed-through VK_F24 only and NEVER swallowed VK_F23"
    );
    assert!(
        elapsed < Duration::from_millis(1500),
        "WH_KEYBOARD_LL + SendInput roundtrip took unexpectedly long: {:?}",
        elapsed
    );
}
