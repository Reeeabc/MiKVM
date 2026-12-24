use std::env;
use std::fs;
use std::path::PathBuf;
use std::process::Command;

fn main() {
    println!("cargo:rerun-if-changed=assets/app.manifest");
    if env::var("CARGO_CFG_TARGET_OS").as_deref() != Ok("windows") {
        return;
    }

    let manifest_dir = PathBuf::from(
        env::var_os("CARGO_MANIFEST_DIR").expect("CARGO_MANIFEST_DIR must be set"),
    );
    let manifest_path = manifest_dir.join("assets").join("app.manifest");
    assert!(
        manifest_path.is_file(),
        "missing required Windows manifest: {}",
        manifest_path.display()
    );

    let out_dir = PathBuf::from(env::var_os("OUT_DIR").expect("OUT_DIR must be set"));
    // Copy manifest into OUT_DIR and reference a pure-ASCII relative filename inside app.rc so
    // non-ASCII checkout paths (e.g. CJK usernames on Windows ANSI codepages) never break rc/windres.
    let staged_manifest = out_dir.join("app.manifest");
    fs::copy(&manifest_path, &staged_manifest).unwrap_or_else(|e| {
        panic!(
            "failed to copy {} to {}: {}",
            manifest_path.display(),
            staged_manifest.display(),
            e
        )
    });

    let rc_path = out_dir.join("app.rc");
    fs::write(&rc_path, "1 24 \"app.manifest\"\n").unwrap_or_else(|e| {
        panic!("failed to write {}: {}", rc_path.display(), e)
    });

    let target_env = env::var("CARGO_CFG_TARGET_ENV").unwrap_or_default();
    if target_env == "gnu" {
        let obj_path = out_dir.join("app_res.o");
        let status = Command::new("windres")
            .current_dir(&out_dir)
            .arg("-i")
            .arg("app.rc")
            .arg("-o")
            .arg(&obj_path)
            .arg("-O")
            .arg("coff")
            .status()
            .expect("failed to invoke windres to embed assets/app.manifest");
        assert!(
            status.success(),
            "windres failed while embedding assets/app.manifest"
        );
        println!("cargo:rustc-link-arg={}", obj_path.display());
    } else if target_env == "msvc" {
        let res_path = out_dir.join("app.res");
        let rc_bin = find_msvc_rc_exe();
        let status = Command::new(&rc_bin)
            .current_dir(&out_dir)
            .arg("/nologo")
            .arg("/fo")
            .arg(&res_path)
            .arg("app.rc")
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
    } else {
        panic!(
            "unsupported Windows target_env '{}' for embedding assets/app.manifest",
            target_env
        );
    }
}

fn sdk_version_key(path: &PathBuf) -> Vec<u32> {
    path.parent()
        .and_then(|p| p.parent())
        .and_then(|p| p.file_name())
        .and_then(|n| n.to_str())
        .map(|s| s.split('.').filter_map(|part| part.parse::<u32>().ok()).collect())
        .unwrap_or_default()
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

    // rc.exe executes on the build host, so select the host architecture directory rather than target arch.
    let host_arch = if cfg!(target_arch = "x86") {
        "x86"
    } else if cfg!(target_arch = "aarch64") {
        "arm64"
    } else {
        "x64"
    };

    let mut roots = Vec::new();
    if let Some(sdk) = env::var_os("WindowsSdkDir") {
        roots.push(PathBuf::from(sdk).join("bin"));
    }
    for pf_var in ["ProgramFiles(x86)", "ProgramFiles"] {
        if let Some(pf) = env::var_os(pf_var) {
            roots.push(PathBuf::from(pf).join("Windows Kits").join("10").join("bin"));
        }
    }

    let mut candidates: Vec<PathBuf> = Vec::new();
    for root in roots {
        if let Ok(entries) = fs::read_dir(&root) {
            for entry in entries.flatten() {
                let rc = entry.path().join(host_arch).join("rc.exe");
                if rc.is_file() {
                    candidates.push(rc);
                }
            }
        }
        let direct = root.join(host_arch).join("rc.exe");
        if direct.is_file() {
            candidates.push(direct);
        }
    }
    candidates.sort_by(|a, b| sdk_version_key(a).cmp(&sdk_version_key(b)).then_with(|| a.cmp(b)));
    candidates.pop().unwrap_or_else(|| PathBuf::from("rc"))
}
