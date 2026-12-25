//! Verified release download, pure Rust SHA-256 verification, staging tree validation,
//! ready-handshake marker, and detached PowerShell updater launch.

use super::http::fetch_https_bytes;
use super::release::is_safe_release_tag;
use super::script::{APPLY_UPDATE_SCRIPT, UPDATE_READY_FILE_ENV};
use super::{CURRENT_VERSION, GITHUB_WEB_HOST};
use crate::config::{exe_dir, from_wide, is_dir_writable};
use std::fmt::Write as _;
use std::fs;
use std::os::windows::process::CommandExt;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::time::{SystemTime, UNIX_EPOCH};
use windows_sys::Win32::System::Threading::CREATE_NO_WINDOW;

const LITE_ASSET_NAME: &str = "MiKVM-windows-x64-lite.zip";
const SUMS_ASSET_NAME: &str = "SHA256SUMS.txt";
const MAX_SUMS_BYTES: usize = 16 * 1024;
const MAX_LITE_ZIP_BYTES: usize = 8 * 1024 * 1024;
const MIN_STAGED_EXE_BYTES: u64 = 100 * 1024;

/// Pure Rust FIPS 180-4 SHA-256 (zero external crates / DLLs) used to verify downloaded release zips.
fn sha256_hex(data: &[u8]) -> String {
    const K: [u32; 64] = [
        0x428a2f98, 0x71374491, 0xb5c0fbcf, 0xe9b5dba5, 0x3956c25b, 0x59f111f1, 0x923f82a4, 0xab1c5ed5,
        0xd807aa98, 0x12835b01, 0x243185be, 0x550c7dc3, 0x72be5d74, 0x80deb1fe, 0x9bdc06a7, 0xc19bf174,
        0xe49b69c1, 0xefbe4786, 0x0fc19dc6, 0x240ca1cc, 0x2de92c6f, 0x4a7484aa, 0x5cb0a9dc, 0x76f988da,
        0x983e5152, 0xa831c66d, 0xb00327c8, 0xbf597fc7, 0xc6e00bf3, 0xd5a79147, 0x06ca6351, 0x14292967,
        0x27b70a85, 0x2e1b2138, 0x4d2c6dfc, 0x53380d13, 0x650a7354, 0x766a0abb, 0x81c2c92e, 0x92722c85,
        0xa2bfe8a1, 0xa81a664b, 0xc24b8b70, 0xc76c51a3, 0xd192e819, 0xd6990624, 0xf40e3585, 0x106aa070,
        0x19a4c116, 0x1e376c08, 0x2748774c, 0x34b0bcb5, 0x391c0cb3, 0x4ed8aa4a, 0x5b9cca4f, 0x682e6ff3,
        0x748f82ee, 0x78a5636f, 0x84c87814, 0x8cc70208, 0x90befffa, 0xa4506ceb, 0xbef9a3f7, 0xc67178f2,
    ];
    let mut h: [u32; 8] = [
        0x6a09e667, 0xbb67ae85, 0x3c6ef372, 0xa54ff53a,
        0x510e527f, 0x9b05688c, 0x1f83d9ab, 0x5be0cd19,
    ];
    let compress_block = |h: &mut [u32; 8], chunk: &[u8; 64]| {
        let mut w = [0u32; 64];
        for i in 0..16 {
            w[i] = u32::from_be_bytes([
                chunk[i * 4],
                chunk[i * 4 + 1],
                chunk[i * 4 + 2],
                chunk[i * 4 + 3],
            ]);
        }
        for i in 16..64 {
            let s0 = w[i - 15].rotate_right(7) ^ w[i - 15].rotate_right(18) ^ (w[i - 15] >> 3);
            let s1 = w[i - 2].rotate_right(17) ^ w[i - 2].rotate_right(19) ^ (w[i - 2] >> 10);
            w[i] = w[i - 16].wrapping_add(s0).wrapping_add(w[i - 7]).wrapping_add(s1);
        }
        let [mut a, mut b, mut c, mut d, mut e, mut f, mut g, mut hh] = *h;
        for i in 0..64 {
            let s1 = e.rotate_right(6) ^ e.rotate_right(11) ^ e.rotate_right(25);
            let ch = (e & f) ^ ((!e) & g);
            let temp1 = hh
                .wrapping_add(s1)
                .wrapping_add(ch)
                .wrapping_add(K[i])
                .wrapping_add(w[i]);
            let s0 = a.rotate_right(2) ^ a.rotate_right(13) ^ a.rotate_right(22);
            let maj = (a & b) ^ (a & c) ^ (b & c);
            let temp2 = s0.wrapping_add(maj);

            hh = g;
            g = f;
            f = e;
            e = d.wrapping_add(temp1);
            d = c;
            c = b;
            b = a;
            a = temp1.wrapping_add(temp2);
        }
        h[0] = h[0].wrapping_add(a);
        h[1] = h[1].wrapping_add(b);
        h[2] = h[2].wrapping_add(c);
        h[3] = h[3].wrapping_add(d);
        h[4] = h[4].wrapping_add(e);
        h[5] = h[5].wrapping_add(f);
        h[6] = h[6].wrapping_add(g);
        h[7] = h[7].wrapping_add(hh);
    };

    let full_blocks = data.len() / 64;
    for i in 0..full_blocks {
        let block: &[u8; 64] = data[i * 64..(i + 1) * 64].try_into().unwrap();
        compress_block(&mut h, block);
    }

    let rem = &data[full_blocks * 64..];
    let bit_len = (data.len() as u64).wrapping_mul(8);
    let mut tail = [0u8; 64];
    tail[..rem.len()].copy_from_slice(rem);
    tail[rem.len()] = 0x80;
    if rem.len() >= 56 {
        compress_block(&mut h, &tail);
        tail = [0u8; 64];
    }
    tail[56..64].copy_from_slice(&bit_len.to_be_bytes());
    compress_block(&mut h, &tail);

    let mut out = String::with_capacity(64);
    for word in h {
        let _ = write!(&mut out, "{:08x}", word);
    }
    out
}

fn parse_sha256_for_asset(sums_text: &str, asset_name: &str) -> Option<String> {
    for raw in sums_text.lines() {
        let line = raw.trim().trim_start_matches('\u{FEFF}');
        if line.is_empty() || line.starts_with('#') {
            continue;
        }
        let mut parts = line.split_whitespace();
        let hash = parts.next()?;
        let name = parts.next()?.trim_start_matches('*');
        if name.eq_ignore_ascii_case(asset_name)
            && hash.len() == 64
            && hash.bytes().all(|b| b.is_ascii_hexdigit())
        {
            return Some(hash.to_ascii_lowercase());
        }
    }
    None
}

pub fn can_self_update() -> bool {
    is_dir_writable(&exe_dir())
}

#[derive(Debug, Clone)]
pub struct PreparedUpdate {
    tag: String,
    temp_root: PathBuf,
    staging_dir: PathBuf,
    install_dir: PathBuf,
    target_exe: PathBuf,
}

impl PreparedUpdate {
    pub fn cleanup(&self) {
        let _ = fs::remove_dir_all(&self.temp_root);
    }
}

/// Resolves a built-in executable strictly under `%SystemRoot%\System32` via `GetSystemDirectoryW`.
/// Fails closed (`None`) instead of falling back to unqualified PATH/CWD binary names.
fn system32_exe(rel_path: &str) -> Option<PathBuf> {
    #[link(name = "kernel32")]
    extern "system" {
        fn GetSystemDirectoryW(lp_buffer: *mut u16, u_size: u32) -> u32;
    }
    let mut buf = [0u16; 260];
    let len = unsafe { GetSystemDirectoryW(buf.as_mut_ptr(), buf.len() as u32) } as usize;
    if len > 0 && len < buf.len() {
        let sys32 = PathBuf::from(from_wide(&buf[..len]));
        let p = sys32.join(rel_path);
        if p.is_file() {
            return Some(p);
        }
    }
    if let Some(root) = std::env::var_os("SystemRoot") {
        let p = PathBuf::from(root).join("System32").join(rel_path);
        if p.is_file() {
            return Some(p);
        }
    }
    None
}

/// Rejects symlinks or Windows reparse points inside an extracted update staging directory.
fn validate_staged_tree(root: &Path) -> Result<(), String> {
    const FILE_ATTRIBUTE_REPARSE_POINT: u32 = 0x0400;
    use std::os::windows::fs::MetadataExt;

    let mut stack = vec![root.to_path_buf()];
    while let Some(dir) = stack.pop() {
        let entries = fs::read_dir(&dir).map_err(|_| "检查更新暂存目录失败".to_string())?;
        for entry in entries {
            let entry = entry.map_err(|_| "检查更新暂存文件失败".to_string())?;
            let path = entry.path();
            let meta = fs::symlink_metadata(&path)
                .map_err(|_| "读取更新暂存文件属性失败".to_string())?;
            if meta.file_type().is_symlink()
                || (meta.file_attributes() & FILE_ATTRIBUTE_REPARSE_POINT) != 0
            {
                return Err("更新包包含不允许的符号链接，已取消安装".to_string());
            }
            if meta.is_dir() {
                stack.push(path);
            }
        }
    }
    Ok(())
}

/// Validates extracted staging contents (no symlinks/reparse points, complete `MiKVM.exe`)
/// and strips protected user-data / runtime paths so updates never overwrite them.
fn validate_and_sanitize_staging(staging_dir: &Path) -> Result<(), String> {
    validate_staged_tree(staging_dir)?;
    let staged_exe = staging_dir.join("MiKVM.exe");
    let exe_len = fs::metadata(&staged_exe).map(|m| m.len()).unwrap_or(0);
    if exe_len < MIN_STAGED_EXE_BYTES {
        return Err("解压后的 MiKVM.exe 不完整，已取消更新".to_string());
    }
    let _ = fs::remove_file(staging_dir.join("config.ini"));
    let _ = fs::remove_file(staging_dir.join("mikvm.log"));
    let _ = fs::remove_file(staging_dir.join("mikvm.log.old"));
    let _ = fs::remove_dir_all(staging_dir.join("scrcpy"));
    Ok(())
}

fn extract_zip_to_dir(zip_path: &Path, dst_dir: &Path) -> Result<(), String> {
    let _ = fs::create_dir_all(dst_dir);
    // Fast path: Windows 10/11 built-in bsdtar resolved strictly from System32
    if let Some(tar_exe) = system32_exe("tar.exe") {
        if let Ok(st) = Command::new(&tar_exe)
            .arg("-xf")
            .arg(zip_path)
            .arg("-C")
            .arg(dst_dir)
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .creation_flags(CREATE_NO_WINDOW)
            .status()
        {
            if st.success() {
                return Ok(());
            }
        }
        // Clear any partial extraction before trying PowerShell fallback
        let _ = fs::remove_dir_all(dst_dir);
        let _ = fs::create_dir_all(dst_dir);
    }
    // Fallback: built-in PowerShell Expand-Archive resolved strictly from System32
    let ps_exe = system32_exe(r"WindowsPowerShell\v1.0\powershell.exe")
        .ok_or_else(|| "未找到系统 System32 PowerShell，无法解压更新包".to_string())?;
    let st = Command::new(&ps_exe)
        .args([
            "-NoProfile",
            "-NonInteractive",
            "-WindowStyle",
            "Hidden",
            "-ExecutionPolicy",
            "Bypass",
            "-Command",
            "Expand-Archive -LiteralPath $env:MIKVM_UPD_ZIP -DestinationPath $env:MIKVM_UPD_DST -Force",
        ])
        .env("MIKVM_UPD_ZIP", zip_path)
        .env("MIKVM_UPD_DST", dst_dir)
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .creation_flags(CREATE_NO_WINDOW)
        .status()
        .map_err(|_| "调用系统解压工具失败".to_string())?;
    if st.success() {
        Ok(())
    } else {
        Err("解压更新包失败".to_string())
    }
}

/// Downloads `MiKVM-windows-x64-lite.zip` + `SHA256SUMS.txt` for `tag`, verifies SHA-256 strictly,
/// and extracts into an isolated temp staging directory while the current process is still intact.
pub fn prepare_self_update(tag: &str) -> Result<PreparedUpdate, String> {
    if !is_safe_release_tag(tag) {
        return Err(format!("无效的版本号标签：{}", tag));
    }
    let install_dir = exe_dir();
    if !is_dir_writable(&install_dir) {
        return Err("当前程序目录无写入权限，请手动下载覆盖更新".to_string());
    }
    let target_exe = std::env::current_exe().unwrap_or_else(|_| install_dir.join("MiKVM.exe"));

    let sums_path = format!("/Reeeabc/MiKVM/releases/download/{}/{}", tag, SUMS_ASSET_NAME);
    let zip_path = format!("/Reeeabc/MiKVM/releases/download/{}/{}", tag, LITE_ASSET_NAME);

    diag_log!("UPD", "downloading {} for {}", SUMS_ASSET_NAME, tag);
    let sums_bytes = fetch_https_bytes(GITHUB_WEB_HOST, &sums_path, None, MAX_SUMS_BYTES, 15000)
        .map_err(|e| format!("拉取校验清单失败：{}", e))?;
    let sums_text = String::from_utf8_lossy(&sums_bytes);
    let expected_sha = parse_sha256_for_asset(&sums_text, LITE_ASSET_NAME)
        .ok_or_else(|| "校验清单中未找到精简版哈希值".to_string())?;

    diag_log!("UPD", "downloading {} for {}", LITE_ASSET_NAME, tag);
    let zip_bytes = fetch_https_bytes(GITHUB_WEB_HOST, &zip_path, None, MAX_LITE_ZIP_BYTES, 30000)
        .map_err(|e| format!("下载更新包失败：{}", e))?;
    let actual_sha = sha256_hex(&zip_bytes);
    if !actual_sha.eq_ignore_ascii_case(&expected_sha) {
        diag_log!(
            "UPD",
            "SHA-256 mismatch for {}: expected={} actual={}",
            tag,
            expected_sha,
            actual_sha
        );
        return Err("更新包 SHA256 校验未通过，已取消安装".to_string());
    }

    let stamp = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_millis())
        .unwrap_or(0);
    let temp_root =
        std::env::temp_dir().join(format!("MiKVM_Update_{}_{}", std::process::id(), stamp));
    let staging_dir = temp_root.join("staging");
    let local_zip = temp_root.join(LITE_ASSET_NAME);

    if let Err(e) = fs::create_dir_all(&staging_dir) {
        return Err(format!("创建临时更新目录失败：{}", e));
    }
    if let Err(e) = fs::write(&local_zip, &zip_bytes) {
        let _ = fs::remove_dir_all(&temp_root);
        return Err(format!("写入临时更新包失败：{}", e));
    }
    if let Err(e) = extract_zip_to_dir(&local_zip, &staging_dir) {
        let _ = fs::remove_dir_all(&temp_root);
        return Err(e);
    }
    if let Err(e) = validate_and_sanitize_staging(&staging_dir) {
        let _ = fs::remove_dir_all(&temp_root);
        return Err(e);
    }

    diag_log!(
        "UPD",
        "staged update {} ok ({} bytes, sha256 verified) -> {}",
        tag,
        zip_bytes.len(),
        staging_dir.display()
    );
    Ok(PreparedUpdate {
        tag: tag.to_string(),
        temp_root,
        staging_dir,
        install_dir,
        target_exe,
    })
}

fn write_update_ready_marker(path: &Path) -> Result<(), String> {
    let payload = format!("READY pid={} ver={}\n", std::process::id(), CURRENT_VERSION);
    let tmp = path.with_extension("tmp");
    if fs::write(&tmp, payload.as_bytes()).is_ok() && fs::rename(&tmp, path).is_ok() {
        return Ok(());
    }
    let _ = fs::remove_file(&tmp);
    fs::write(path, payload.as_bytes()).map_err(|e| e.to_string())
}

/// Signals `apply_update.ps1` that the newly launched `MiKVM.exe` acquired the single-instance
/// mutex, created its tray/host window, and is ready to enter its Win32 message loop.
pub fn signal_update_ready() {
    let Some(raw) = std::env::var_os(UPDATE_READY_FILE_ENV) else {
        return;
    };
    if raw.is_empty() {
        return;
    }
    let path = PathBuf::from(raw);
    if let Err(e) = write_update_ready_marker(&path) {
        diag_log!(
            "UPD",
            "failed to write update ready marker {}: {}",
            path.display(),
            e
        );
    }
}

/// Spawns a detached hidden PowerShell helper that waits for this process to exit cleanly,
/// backs up and swaps `MiKVM.exe` FIRST with `.upd.bak` rollback protection (never deleting
/// a live backup across retries), mirrors remaining files with per-file backups, logs any
/// rollback failure, and ALWAYS relaunches `MiKVM.exe`.
pub fn spawn_updater_helper(prep: &PreparedUpdate) -> Result<(), String> {
    let script_path = prep.temp_root.join("apply_update.ps1");
    fs::write(&script_path, APPLY_UPDATE_SCRIPT.as_bytes())
        .map_err(|e| format!("生成更新脚本失败：{}", e))?;

    let log_path = crate::diag::log_path().unwrap_or_else(|| prep.install_dir.join("mikvm.log"));
    let ps_exe = system32_exe(r"WindowsPowerShell\v1.0\powershell.exe")
        .ok_or_else(|| "未找到系统 System32 PowerShell，无法启动更新助手".to_string())?;
    Command::new(&ps_exe)
        .args([
            "-NoProfile",
            "-NonInteractive",
            "-WindowStyle",
            "Hidden",
            "-ExecutionPolicy",
            "Bypass",
            "-File",
        ])
        .arg(&script_path)
        .arg("-OldPid")
        .arg(std::process::id().to_string())
        .arg("-StagingDir")
        .arg(&prep.staging_dir)
        .arg("-InstallDir")
        .arg(&prep.install_dir)
        .arg("-TargetExe")
        .arg(&prep.target_exe)
        .arg("-TempRoot")
        .arg(&prep.temp_root)
        .arg("-LogPath")
        .arg(&log_path)
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .creation_flags(CREATE_NO_WINDOW)
        .spawn()
        .map_err(|e| format!("启动更新助手失败：{}", e))?;

    diag_log!(
        "UPD",
        "spawned apply_update.ps1 for {} (pid={})",
        prep.tag,
        std::process::id()
    );
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn sha256_matches_fips_180_4_test_vectors() {
        assert_eq!(
            sha256_hex(b""),
            "e3b0c44298fc1c149afbf4c8996fb92427ae41e4649b934ca495991b7852b855"
        );
        assert_eq!(
            sha256_hex(b"abc"),
            "ba7816bf8f01cfea414140de5dae2223b00361a396177a9cb410ff61f20015ad"
        );
        assert_eq!(
            sha256_hex(b"abcdbcdecdefdefgefghfghighijhijkijkljklmklmnlmnomnopnopq"),
            "248d6a61d20638b8e5c026930c3e6039a33ce45964ff2167f6ecedd419db06c1"
        );
    }

    #[test]
    fn sha256sums_parser_and_script_backup_invariants() {
        let sums = "\u{FEFF}AAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAA  MiKVM-windows-x64-full.zip\r\n\
                    0123456789ABCDEF0123456789ABCDEF0123456789ABCDEF0123456789ABCDEF  *MiKVM-windows-x64-lite.zip\r\n\
                    short  MiKVM-bad.zip\r\n";
        assert_eq!(
            parse_sha256_for_asset(sums, LITE_ASSET_NAME).as_deref(),
            Some("0123456789abcdef0123456789abcdef0123456789abcdef0123456789abcdef")
        );
        assert_eq!(parse_sha256_for_asset(sums, "MiKVM-bad.zip"), None);
        assert_eq!(parse_sha256_for_asset(sums, "missing.zip"), None);

        // Updater script keeps backup intact across Copy-Item retries and logs rollback
        assert!(APPLY_UPDATE_SCRIPT.contains("$backedUpExe"));
        assert!(APPLY_UPDATE_SCRIPT.contains("if ($backedUpExe -and (Test-Path -LiteralPath $bakExe))"));
        assert!(APPLY_UPDATE_SCRIPT.contains("Write-UpdLog"));
    }

    #[test]
    fn validate_staged_tree_rejects_reparse_points_and_sanitizes_user_files() {
        let stamp = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .map(|d| d.as_nanos())
            .unwrap_or(0);
        let base = std::env::temp_dir().join(format!(
            "mikvm_stage_validate_{}_{}",
            std::process::id(),
            stamp
        ));
        let staging = base.join("staging");
        let outside = base.join("outside_target");
        struct Cleanup(PathBuf);
        impl Drop for Cleanup {
            fn drop(&mut self) {
                let _ = fs::remove_dir_all(&self.0);
            }
        }
        let _cleanup = Cleanup(base.clone());

        fs::create_dir_all(staging.join("assets")).unwrap();
        fs::create_dir_all(staging.join("scrcpy")).unwrap();
        fs::create_dir_all(&outside).unwrap();
        fs::write(staging.join("assets\\MiTVDaemon.jar"), b"jar").unwrap();
        fs::write(staging.join("config.ini"), b"secret").unwrap();
        fs::write(staging.join("mikvm.log"), b"log").unwrap();
        fs::write(staging.join("mikvm.log.old"), b"old").unwrap();
        fs::write(staging.join("scrcpy\\adb.exe"), b"adb").unwrap();

        // Missing/undersized MiKVM.exe is rejected before stripping anything.
        fs::write(staging.join("MiKVM.exe"), vec![0u8; 64]).unwrap();
        let err = validate_and_sanitize_staging(&staging).unwrap_err();
        assert!(err.contains("不完整"));

        // Valid tree passes and strips protected user-data / scrcpy directories.
        fs::write(staging.join("MiKVM.exe"), vec![0u8; MIN_STAGED_EXE_BYTES as usize]).unwrap();
        validate_and_sanitize_staging(&staging).expect("valid staging tree");
        assert!(staging.join("MiKVM.exe").is_file());
        assert!(staging.join("assets\\MiTVDaemon.jar").is_file());
        assert!(!staging.join("config.ini").exists());
        assert!(!staging.join("mikvm.log").exists());
        assert!(!staging.join("mikvm.log.old").exists());
        assert!(!staging.join("scrcpy").exists());

        // Windows directory junction inside staging (unprivileged reparse point) MUST be rejected.
        if let Some(cmd_exe) = system32_exe("cmd.exe") {
            let link = staging.join("assets\\evil_link");
            let status = Command::new(&cmd_exe)
                .args(["/C", "mklink", "/J"])
                .arg(&link)
                .arg(&outside)
                .stdin(Stdio::null())
                .stdout(Stdio::null())
                .stderr(Stdio::null())
                .creation_flags(CREATE_NO_WINDOW)
                .status();
            if status.is_ok_and(|s| s.success()) {
                let err = validate_staged_tree(&staging).unwrap_err();
                assert!(err.contains("符号链接"));
                let _ = fs::remove_dir(&link);
            }
        }
    }

    #[test]
    fn prepared_update_cleanup_removes_temp_root_and_invalid_tag_fails_before_network() {
        let stamp = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .map(|d| d.as_nanos())
            .unwrap_or(0);
        let temp_root = std::env::temp_dir().join(format!(
            "mikvm_prep_cleanup_{}_{}",
            std::process::id(),
            stamp
        ));
        let staging_dir = temp_root.join("staging");
        fs::create_dir_all(&staging_dir).unwrap();
        fs::write(staging_dir.join("MiKVM.exe"), b"payload").unwrap();

        let prep = PreparedUpdate {
            tag: "v9.9.9".to_string(),
            temp_root: temp_root.clone(),
            staging_dir,
            install_dir: temp_root.clone(),
            target_exe: temp_root.join("MiKVM.exe"),
        };
        assert!(temp_root.exists());
        prep.cleanup();
        assert!(!temp_root.exists());
        // Cleanup is safe/idempotent when called a second time.
        prep.cleanup();

        let err = prepare_self_update("../v2.3.5").unwrap_err();
        assert!(err.contains("无效的版本号标签"));
    }

    #[test]
    fn apply_update_script_rolls_back_exe_and_aux_on_failure_and_logs() {
        let Some(ps_exe) = system32_exe(r"WindowsPowerShell\v1.0\powershell.exe") else {
            return;
        };
        let stamp = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .map(|d| d.as_nanos())
            .unwrap_or(0);
        let base = std::env::temp_dir().join(format!("mikvm_upd_test_{}_{}", std::process::id(), stamp));
        struct Cleanup(PathBuf);
        impl Drop for Cleanup {
            fn drop(&mut self) {
                let _ = fs::remove_dir_all(&self.0);
            }
        }
        let _cleanup = Cleanup(base.clone());

        let run_script_opts = |case_dir: &Path, staging: &Path, install: &Path, temp_root: &Path, log: &Path, no_launch: bool| {
            let script = case_dir.join("apply_update.ps1");
            fs::write(&script, APPLY_UPDATE_SCRIPT.as_bytes()).unwrap();
            let mut cmd = Command::new(&ps_exe);
            cmd.args([
                "-NoProfile",
                "-NonInteractive",
                "-ExecutionPolicy",
                "Bypass",
                "-File",
            ])
            .arg(&script)
            .args(["-OldPid", "-1"])
            .arg("-StagingDir")
            .arg(staging)
            .arg("-InstallDir")
            .arg(install)
            .arg("-TargetExe")
            .arg(install.join("MiKVM.exe"))
            .arg("-TempRoot")
            .arg(temp_root)
            .arg("-LogPath")
            .arg(log)
            .args(["-MaxRetries", "2", "-RetryDelayMs", "10"]);
            if no_launch {
                cmd.arg("-NoLaunch");
            }
            let out = cmd.creation_flags(CREATE_NO_WINDOW).output().unwrap();
            assert!(
                out.status.success(),
                "apply_update.ps1 failed: {}",
                String::from_utf8_lossy(&out.stderr)
            );
        };
        let run_script = |case_dir: &Path, staging: &Path, install: &Path, temp_root: &Path, log: &Path| {
            run_script_opts(case_dir, staging, install, temp_root, log, true);
        };

        // Case 1: Move-Item $TargetExe -> .upd.bak succeeds, Copy-Item stagedExe fails across 2 retries.
        let c1 = base.join("case1_exe_copy_fail");
        let c1_stage = c1.join("tmp\\stage");
        let c1_inst = c1.join("install");
        let c1_log = c1.join("mikvm.log");
        fs::create_dir_all(&c1_stage).unwrap();
        fs::create_dir_all(&c1_inst).unwrap();
        fs::write(c1_inst.join("MiKVM.exe"), b"OLD_EXE_BYTES").unwrap();
        run_script(&c1, &c1_stage, &c1_inst, &c1.join("tmp"), &c1_log);
        assert_eq!(fs::read(c1_inst.join("MiKVM.exe")).unwrap(), b"OLD_EXE_BYTES");
        assert!(!c1_inst.join("MiKVM.exe.upd.bak").exists());
        let log1 = fs::read_to_string(&c1_log).unwrap();
        assert!(log1.contains("[UPDATER] Update failed after retries"));
        assert!(log1.contains("Rolled back MiKVM.exe"));

        // Case 2: EXE + existing aux + newly created sibling succeed on Retry 1, later aux fails.
        let c2 = base.join("case2_aux_fail");
        let c2_stage = c2.join("tmp\\stage");
        let c2_inst = c2.join("install");
        let c2_log = c2.join("mikvm.log");
        fs::create_dir_all(c2_stage.join("assets\\new_sub")).unwrap();
        fs::create_dir_all(c2_inst.join("assets\\z_blocker.jar")).unwrap();
        fs::write(c2_inst.join("MiKVM.exe"), b"OLD_EXE_2").unwrap();
        fs::write(c2_inst.join("assets\\a_good.jar"), b"OLD_JAR_2").unwrap();
        fs::write(c2_stage.join("MiKVM.exe"), b"NEW_EXE_2").unwrap();
        fs::write(c2_stage.join("assets\\a_brand_new.txt"), b"BRAND_NEW_SIBLING").unwrap();
        fs::write(c2_stage.join("assets\\a_good.jar"), b"NEW_JAR_2").unwrap();
        fs::write(c2_stage.join("assets\\new_sub\\extra.txt"), b"BRAND_NEW").unwrap();
        fs::write(c2_stage.join("assets\\z_blocker.jar"), b"NEW_BLOCKER").unwrap();
        run_script(&c2, &c2_stage, &c2_inst, &c2.join("tmp"), &c2_log);
        assert_eq!(fs::read(c2_inst.join("MiKVM.exe")).unwrap(), b"OLD_EXE_2");
        assert_eq!(fs::read(c2_inst.join("assets\\a_good.jar")).unwrap(), b"OLD_JAR_2");
        assert!(!c2_inst.join("assets\\a_brand_new.txt").exists());
        assert!(!c2_inst.join("assets\\a_brand_new.txt.upd.bak").exists());
        assert!(!c2_inst.join("assets\\new_sub\\extra.txt").exists());
        assert!(!c2_inst.join("assets\\new_sub").exists());
        assert!(!c2_inst.join("MiKVM.exe.upd.bak").exists());
        assert!(!c2_inst.join("assets\\a_good.jar.upd.bak").exists());

        // Case 3: Normal update replaces EXE and aux files cleanly with no lingering .upd.bak files.
        let c3 = base.join("case3_success");
        let c3_stage = c3.join("tmp\\stage");
        let c3_inst = c3.join("install");
        let c3_log = c3.join("mikvm.log");
        fs::create_dir_all(c3_stage.join("assets")).unwrap();
        fs::create_dir_all(c3_inst.join("assets")).unwrap();
        fs::write(c3_inst.join("MiKVM.exe"), b"OLD_EXE_3").unwrap();
        fs::write(c3_inst.join("assets\\a.jar"), b"OLD_JAR_3").unwrap();
        fs::write(c3_stage.join("MiKVM.exe"), b"NEW_EXE_3").unwrap();
        fs::write(c3_stage.join("assets\\a.jar"), b"NEW_JAR_3").unwrap();
        run_script(&c3, &c3_stage, &c3_inst, &c3.join("tmp"), &c3_log);
        assert_eq!(fs::read(c3_inst.join("MiKVM.exe")).unwrap(), b"NEW_EXE_3");
        assert_eq!(fs::read(c3_inst.join("assets\\a.jar")).unwrap(), b"NEW_JAR_3");
        assert!(!c3_inst.join("MiKVM.exe.upd.bak").exists());
        assert!(!c3_inst.join("assets\\a.jar.upd.bak").exists());
        assert!(!c3_log.exists());

        // Case 4: Copy succeeds, launching new EXE fails -> roll back BOTH MiKVM.exe and aux files.
        let c4 = base.join("case4_launch_fail_rollback");
        let c4_stage = c4.join("tmp\\stage");
        let c4_inst = c4.join("install");
        let c4_log = c4.join("mikvm.log");
        fs::create_dir_all(c4_stage.join("assets\\extra_dir")).unwrap();
        fs::create_dir_all(c4_inst.join("assets")).unwrap();
        fs::write(c4_inst.join("MiKVM.exe"), b"OLD_EXE_4").unwrap();
        fs::write(c4_inst.join("assets\\a.jar"), b"OLD_JAR_4").unwrap();
        fs::write(c4_stage.join("MiKVM.exe"), b"CORRUPT_NEW_EXE_4").unwrap();
        fs::write(c4_stage.join("assets\\a.jar"), b"NEW_JAR_4").unwrap();
        fs::write(c4_stage.join("assets\\extra_dir\\new.txt"), b"NEW_FILE_4").unwrap();
        run_script_opts(&c4, &c4_stage, &c4_inst, &c4.join("tmp"), &c4_log, false);
        assert_eq!(fs::read(c4_inst.join("MiKVM.exe")).unwrap(), b"OLD_EXE_4");
        assert_eq!(fs::read(c4_inst.join("assets\\a.jar")).unwrap(), b"OLD_JAR_4");
        assert!(!c4_inst.join("assets\\extra_dir\\new.txt").exists());
        assert!(!c4_inst.join("assets\\extra_dir").exists());
        assert!(!c4_inst.join("MiKVM.exe.upd.bak").exists());
        let log4 = fs::read_to_string(&c4_log).unwrap();
        assert!(log4.contains("rolling back"));
        assert!(log4.contains("Rolled back MiKVM.exe"));
    }

    #[test]
    fn apply_update_script_retry_never_backs_up_newly_created_files_or_subdirs() {
        let Some(ps_exe) = system32_exe(r"WindowsPowerShell\v1.0\powershell.exe") else {
            return;
        };
        fn has_any_upd_bak(dir: &Path) -> bool {
            let Ok(rd) = fs::read_dir(dir) else {
                return false;
            };
            for entry in rd.flatten() {
                let p = entry.path();
                if p.is_dir() {
                    if has_any_upd_bak(&p) {
                        return true;
                    }
                } else if p
                    .file_name()
                    .and_then(|s| s.to_str())
                    .is_some_and(|n| n.to_ascii_lowercase().ends_with(".upd.bak"))
                {
                    return true;
                }
            }
            false
        }

        let stamp = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .map(|d| d.as_nanos())
            .unwrap_or(0);
        let base = std::env::temp_dir().join(format!(
            "mikvm_upd_retry_new_test_{}_{}",
            std::process::id(),
            stamp
        ));
        struct Cleanup(PathBuf);
        impl Drop for Cleanup {
            fn drop(&mut self) {
                let _ = fs::remove_dir_all(&self.0);
            }
        }
        let _cleanup = Cleanup(base.clone());

        let run_case = |case_dir: &Path, staging: &Path, install: &Path, temp_root: &Path, log: &Path| {
            let script = case_dir.join("apply_update.ps1");
            fs::write(&script, APPLY_UPDATE_SCRIPT.as_bytes()).unwrap();
            let out = Command::new(&ps_exe)
                .args([
                    "-NoProfile",
                    "-NonInteractive",
                    "-ExecutionPolicy",
                    "Bypass",
                    "-File",
                ])
                .arg(&script)
                .args(["-OldPid", "-1"])
                .arg("-StagingDir")
                .arg(staging)
                .arg("-InstallDir")
                .arg(install)
                .arg("-TargetExe")
                .arg(install.join("MiKVM.exe"))
                .arg("-TempRoot")
                .arg(temp_root)
                .arg("-LogPath")
                .arg(log)
                .args(["-MaxRetries", "3", "-RetryDelayMs", "10", "-NoLaunch"])
                .creation_flags(CREATE_NO_WINDOW)
                .output()
                .unwrap();
            assert!(
                out.status.success(),
                "apply_update.ps1 failed: {}",
                String::from_utf8_lossy(&out.stderr)
            );
        };

        let ca = base.join("sibling_before_blocker");
        let ca_stage = ca.join("tmp\\stage");
        let ca_inst = ca.join("install");
        let ca_log = ca.join("mikvm.log");
        fs::create_dir_all(ca_stage.join("assets")).unwrap();
        fs::create_dir_all(ca_inst.join("assets\\z_blocker.jar")).unwrap();
        fs::write(ca_inst.join("MiKVM.exe"), b"OLD_EXE_A").unwrap();
        fs::write(ca_inst.join("assets\\m_existing.jar"), b"OLD_JAR_A").unwrap();
        fs::write(ca_stage.join("MiKVM.exe"), b"NEW_EXE_A").unwrap();
        fs::write(ca_stage.join("assets\\a_brand_new.txt"), b"NEW_SIBLING_A").unwrap();
        fs::write(ca_stage.join("assets\\m_existing.jar"), b"NEW_JAR_A").unwrap();
        fs::write(ca_stage.join("assets\\z_blocker.jar"), b"BLOCKER_A").unwrap();
        run_case(&ca, &ca_stage, &ca_inst, &ca.join("tmp"), &ca_log);
        assert_eq!(fs::read(ca_inst.join("MiKVM.exe")).unwrap(), b"OLD_EXE_A");
        assert_eq!(fs::read(ca_inst.join("assets\\m_existing.jar")).unwrap(), b"OLD_JAR_A");
        assert!(!ca_inst.join("assets\\a_brand_new.txt").exists());
        assert!(ca_inst.join("assets\\z_blocker.jar").is_dir());
        assert!(!has_any_upd_bak(&ca_inst));

        let cb = base.join("new_subdir_before_blocker");
        let cb_stage = cb.join("tmp\\stage");
        let cb_inst = cb.join("install");
        let cb_log = cb.join("mikvm.log");
        fs::create_dir_all(cb_stage.join("00_new_sub\\nested")).unwrap();
        fs::create_dir_all(cb_stage.join("assets")).unwrap();
        fs::create_dir_all(cb_stage.join("zz_dir")).unwrap();
        fs::create_dir_all(cb_inst.join("assets")).unwrap();
        fs::create_dir_all(cb_inst.join("zz_dir\\z_blocker.jar")).unwrap();
        fs::write(cb_inst.join("MiKVM.exe"), b"OLD_EXE_B").unwrap();
        fs::write(cb_inst.join("assets\\a_good.jar"), b"OLD_JAR_B").unwrap();
        fs::write(cb_stage.join("MiKVM.exe"), b"NEW_EXE_B").unwrap();
        fs::write(cb_stage.join("00_new_sub\\nested\\extra.txt"), b"NEW_NESTED_B").unwrap();
        fs::write(cb_stage.join("assets\\a_good.jar"), b"NEW_JAR_B").unwrap();
        fs::write(cb_stage.join("zz_dir\\z_blocker.jar"), b"BLOCKER_B").unwrap();
        run_case(&cb, &cb_stage, &cb_inst, &cb.join("tmp"), &cb_log);
        assert_eq!(fs::read(cb_inst.join("MiKVM.exe")).unwrap(), b"OLD_EXE_B");
        assert_eq!(fs::read(cb_inst.join("assets\\a_good.jar")).unwrap(), b"OLD_JAR_B");
        assert!(!cb_inst.join("00_new_sub\\nested\\extra.txt").exists());
        assert!(!cb_inst.join("00_new_sub\\nested").exists());
        assert!(!cb_inst.join("00_new_sub").exists());
        assert!(cb_inst.join("zz_dir\\z_blocker.jar").is_dir());
        assert!(!has_any_upd_bak(&cb_inst));
        let log_b = fs::read_to_string(&cb_log).unwrap();
        assert!(log_b.contains("Update failed after retries"));
        assert!(log_b.contains("Rolled back MiKVM.exe"));
    }

    #[test]
    fn apply_update_script_requires_ready_handshake_and_rolls_back_early_exit0_or_hang() {
        let stamp = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .map(|d| d.as_nanos())
            .unwrap_or(0);
        let base = std::env::temp_dir().join(format!(
            "mikvm_upd_ready_test_{}_{}",
            std::process::id(),
            stamp
        ));
        struct Cleanup(PathBuf);
        impl Drop for Cleanup {
            fn drop(&mut self) {
                let _ = fs::remove_dir_all(&self.0);
            }
        }
        let _cleanup = Cleanup(base.clone());
        fs::create_dir_all(&base).unwrap();

        let marker = base.join("ready.txt");
        write_update_ready_marker(&marker).expect("write ready marker");
        let text = fs::read_to_string(&marker).unwrap();
        assert!(text.starts_with(&format!("READY pid={} ver={}", std::process::id(), CURRENT_VERSION)));
        assert!(!marker.with_extension("tmp").exists());

        let Some(ps_exe) = system32_exe(r"WindowsPowerShell\v1.0\powershell.exe") else {
            return;
        };

        let run_launch_case = |case_dir: &Path, staging: &Path, install: &Path, temp_root: &Path, log: &Path, ready_timeout_ms: u32| {
            let script = case_dir.join("apply_update.ps1");
            fs::write(&script, APPLY_UPDATE_SCRIPT.as_bytes()).unwrap();
            let out = Command::new(&ps_exe)
                .args([
                    "-NoProfile",
                    "-NonInteractive",
                    "-ExecutionPolicy",
                    "Bypass",
                    "-File",
                ])
                .arg(&script)
                .args(["-OldPid", "-1"])
                .arg("-StagingDir")
                .arg(staging)
                .arg("-InstallDir")
                .arg(install)
                .arg("-TargetExe")
                .arg(install.join("MiKVM.exe"))
                .arg("-TempRoot")
                .arg(temp_root)
                .arg("-LogPath")
                .arg(log)
                .args([
                    "-MaxRetries",
                    "2",
                    "-RetryDelayMs",
                    "10",
                    "-LaunchReadyTimeoutMs",
                    &ready_timeout_ms.to_string(),
                ])
                .creation_flags(CREATE_NO_WINDOW)
                .output()
                .unwrap();
            assert!(
                out.status.success(),
                "apply_update.ps1 failed: {}",
                String::from_utf8_lossy(&out.stderr)
            );
        };

        if let Some(exit0_exe) = system32_exe("hostname.exe") {
            let ce = base.join("case_early_exit0");
            let ce_stage = ce.join("tmp\\stage");
            let ce_inst = ce.join("install");
            let ce_log = ce.join("mikvm.log");
            fs::create_dir_all(ce_stage.join("assets")).unwrap();
            fs::create_dir_all(ce_inst.join("assets")).unwrap();
            fs::write(ce_inst.join("MiKVM.exe"), b"OLD_EXE_EXIT0").unwrap();
            fs::write(ce_inst.join("assets\\a.jar"), b"OLD_JAR_EXIT0").unwrap();
            fs::copy(&exit0_exe, ce_stage.join("MiKVM.exe")).unwrap();
            fs::write(ce_stage.join("assets\\a.jar"), b"NEW_JAR_EXIT0").unwrap();
            run_launch_case(&ce, &ce_stage, &ce_inst, &ce.join("tmp"), &ce_log, 1500);
            assert_eq!(fs::read(ce_inst.join("MiKVM.exe")).unwrap(), b"OLD_EXE_EXIT0");
            assert_eq!(fs::read(ce_inst.join("assets\\a.jar")).unwrap(), b"OLD_JAR_EXIT0");
            assert!(!ce_inst.join("MiKVM.exe.upd.bak").exists());
            let log_e = fs::read_to_string(&ce_log).unwrap();
            assert!(log_e.contains("exited before signaling ready (code=0)"));
            assert!(log_e.contains("Rolled back MiKVM.exe"));
        }

        let csc = Path::new(r"C:\Windows\Microsoft.NET\Framework64\v4.0.30319\csc.exe");
        if csc.exists() {
            let compile_stub = |name: &str, body: &str| -> PathBuf {
                let cs_path = base.join(format!("{}.cs", name));
                let exe_path = base.join(format!("{}.exe", name));
                let src = format!(
                    "using System; using System.Diagnostics; using System.IO; using System.Threading;\n\
                     class Stub {{ static int Main() {{ {} }} }}\n",
                    body
                );
                fs::write(&cs_path, src).unwrap();
                let out = Command::new(csc)
                    .args(["/nologo", "/optimize+", "/target:exe"])
                    .arg(format!("/out:{}", exe_path.display()))
                    .arg(&cs_path)
                    .creation_flags(CREATE_NO_WINDOW)
                    .output()
                    .unwrap();
                assert!(
                    out.status.success(),
                    "csc failed for {}: {}",
                    name,
                    String::from_utf8_lossy(&out.stdout)
                );
                exe_path
            };

            let hang_exe = compile_stub("hang_stub", "Thread.Sleep(15000); return 0;");
            let ch = base.join("case_hang_timeout");
            let ch_stage = ch.join("tmp\\stage");
            let ch_inst = ch.join("install");
            let ch_log = ch.join("mikvm.log");
            fs::create_dir_all(ch_stage.join("assets")).unwrap();
            fs::create_dir_all(ch_inst.join("assets")).unwrap();
            fs::write(ch_inst.join("MiKVM.exe"), b"OLD_EXE_HANG").unwrap();
            fs::write(ch_inst.join("assets\\a.jar"), b"OLD_JAR_HANG").unwrap();
            fs::copy(&hang_exe, ch_stage.join("MiKVM.exe")).unwrap();
            fs::write(ch_stage.join("assets\\a.jar"), b"NEW_JAR_HANG").unwrap();
            run_launch_case(&ch, &ch_stage, &ch_inst, &ch.join("tmp"), &ch_log, 350);
            assert_eq!(fs::read(ch_inst.join("MiKVM.exe")).unwrap(), b"OLD_EXE_HANG");
            assert_eq!(fs::read(ch_inst.join("assets\\a.jar")).unwrap(), b"OLD_JAR_HANG");
            assert!(!ch_inst.join("MiKVM.exe.upd.bak").exists());
            let log_h = fs::read_to_string(&ch_log).unwrap();
            assert!(log_h.contains("did not signal ready within 350ms"));
            assert!(log_h.contains("Rolled back MiKVM.exe"));

            let ok_exe = compile_stub(
                "ready_stub",
                "var f = Environment.GetEnvironmentVariable(\"MIKVM_UPDATE_READY_FILE\"); \
                 if (!string.IsNullOrEmpty(f)) File.WriteAllText(f, \"READY pid=\" + Process.GetCurrentProcess().Id + \" ver=test\\n\"); \
                 Thread.Sleep(600); return 0;",
            );
            let ok_bytes = fs::read(&ok_exe).unwrap();
            let cok = base.join("case_ready_ok");
            let cok_stage = cok.join("tmp\\stage");
            let cok_inst = cok.join("install");
            let cok_log = cok.join("mikvm.log");
            fs::create_dir_all(cok_stage.join("assets")).unwrap();
            fs::create_dir_all(cok_inst.join("assets")).unwrap();
            fs::write(cok_inst.join("MiKVM.exe"), b"OLD_EXE_OK").unwrap();
            fs::write(cok_inst.join("assets\\a.jar"), b"OLD_JAR_OK").unwrap();
            fs::copy(&ok_exe, cok_stage.join("MiKVM.exe")).unwrap();
            fs::write(cok_stage.join("assets\\a.jar"), b"NEW_JAR_OK").unwrap();
            run_launch_case(&cok, &cok_stage, &cok_inst, &cok.join("tmp"), &cok_log, 3000);
            assert_eq!(fs::read(cok_inst.join("MiKVM.exe")).unwrap(), ok_bytes);
            assert_eq!(fs::read(cok_inst.join("assets\\a.jar")).unwrap(), b"NEW_JAR_OK");
            assert!(!cok_inst.join("MiKVM.exe.upd.bak").exists());
            assert!(!cok_inst.join("assets\\a.jar.upd.bak").exists());
            assert!(!cok_log.exists());
        }
    }
}
