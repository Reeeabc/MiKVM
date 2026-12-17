use std::env;
use std::fs;
use std::path::PathBuf;
use std::process::Command;

fn main() {
    println!("cargo:rerun-if-changed=assets/app.manifest");
    if env::var("CARGO_CFG_TARGET_OS").as_deref() != Ok("windows") {
        return;
    }

    let manifest_dir = PathBuf::from(env::var("CARGO_MANIFEST_DIR").unwrap());
    let manifest_path = manifest_dir.join("assets").join("app.manifest");
    if !manifest_path.exists() {
        return;
    }

    let out_dir = PathBuf::from(env::var("OUT_DIR").unwrap());
    let rc_path = out_dir.join("app.rc");
    let manifest_escaped = manifest_path.to_string_lossy().replace('\\', "/");
    let rc_content = format!("1 24 \"{}\"\n", manifest_escaped);
    if fs::write(&rc_path, rc_content).is_err() {
        return;
    }

    let target_env = env::var("CARGO_CFG_TARGET_ENV").unwrap_or_default();
    if target_env == "gnu" {
        let obj_path = out_dir.join("app_res.o");
        let status = Command::new("windres")
            .args([
                "-i",
                rc_path.to_str().unwrap(),
                "-o",
                obj_path.to_str().unwrap(),
                "-O",
                "coff",
            ])
            .status()
            .expect("failed to invoke windres to embed assets/app.manifest");
        assert!(status.success(), "windres failed while embedding assets/app.manifest");
        println!("cargo:rustc-link-arg={}", obj_path.display());
    } else if target_env == "msvc" {
        let res_path = out_dir.join("app.res");
        let rc_bin = find_msvc_rc_exe();
        let status = Command::new(&rc_bin)
            .args(["/nologo", "/fo", res_path.to_str().unwrap(), rc_path.to_str().unwrap()])
            .status()
            .unwrap_or_else(|e| {
                panic!(
                    "failed to invoke {} to embed assets/app.manifest: {}",
                    rc_bin.display(),
                    e
                )
            });
        assert!(
            status.success(),
            "{} failed while embedding assets/app.manifest",
            rc_bin.display()
        );
        println!("cargo:rustc-link-arg={}", res_path.display());
    }
}

fn find_msvc_rc_exe() -> PathBuf {
    if Command::new("rc")
        .arg("/?")
        .stdout(std::process::Stdio::null())
        .stderr(std::process::Stdio::null())
        .status()
        .is_ok()
    {
        return PathBuf::from("rc");
    }

    let arch = match env::var("CARGO_CFG_TARGET_ARCH").as_deref() {
        Ok("x86") => "x86",
        Ok("aarch64") => "arm64",
        _ => "x64",
    };

    let mut roots = Vec::new();
    if let Ok(sdk) = env::var("WindowsSdkDir") {
        roots.push(PathBuf::from(sdk).join("bin"));
    }
    for pf_var in ["ProgramFiles(x86)", "ProgramFiles"] {
        if let Ok(pf) = env::var(pf_var) {
            roots.push(PathBuf::from(pf).join("Windows Kits").join("10").join("bin"));
        }
    }

    let mut candidates: Vec<PathBuf> = Vec::new();
    for root in roots {
        if let Ok(entries) = fs::read_dir(&root) {
            for entry in entries.flatten() {
                let rc = entry.path().join(arch).join("rc.exe");
                if rc.is_file() {
                    candidates.push(rc);
                }
            }
        }
        let direct = root.join(arch).join("rc.exe");
        if direct.is_file() {
            candidates.push(direct);
        }
    }
    candidates.sort();
    candidates.pop().unwrap_or_else(|| PathBuf::from("rc"))
}
