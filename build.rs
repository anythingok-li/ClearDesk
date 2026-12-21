use std::env;
use std::path::{Path, PathBuf};
use std::process::Command;

fn find_rc_exe() -> Option<PathBuf> {
    if let Ok(out) = Command::new("where").arg("rc.exe").output() {
        if out.status.success() {
            let text = String::from_utf8_lossy(&out.stdout);
            if let Some(first) = text.lines().next().map(str::trim).filter(|s| !s.is_empty()) {
                let p = PathBuf::from(first);
                if p.exists() {
                    return Some(p);
                }
            }
        }
    }

    let kits_root = Path::new(r"C:\Program Files (x86)\Windows Kits\10\bin");
    if let Ok(entries) = std::fs::read_dir(kits_root) {
        let mut candidates: Vec<PathBuf> = entries
            .flatten()
            .map(|e| e.path().join("x64").join("rc.exe"))
            .filter(|p| p.exists())
            .collect();
        candidates.sort();
        if let Some(latest) = candidates.pop() {
            return Some(latest);
        }
    }
    None
}

fn main() {
    println!("cargo:rerun-if-changed=app.manifest");
    println!("cargo:rerun-if-changed=app.rc");
    println!("cargo:rerun-if-changed=assets/app.ico");

    #[cfg(target_os = "windows")]
    {
        let manifest_dir = PathBuf::from(env::var("CARGO_MANIFEST_DIR").expect("CARGO_MANIFEST_DIR"));
        let manifest_path = manifest_dir.join("app.manifest");
        println!("cargo:rustc-link-arg=/MANIFEST:EMBED");
        println!(
            "cargo:rustc-link-arg=/MANIFESTINPUT:{}",
            manifest_path.display()
        );

        let rc_path = manifest_dir.join("app.rc");
        let ico_path = manifest_dir.join("assets").join("app.ico");
        if rc_path.exists() && ico_path.exists() {
            if let Some(rc_exe) = find_rc_exe() {
                let out_dir = PathBuf::from(env::var("OUT_DIR").expect("OUT_DIR"));
                let res_path = out_dir.join("app.res");
                let status = Command::new(&rc_exe)
                    .current_dir(&manifest_dir)
                    .args(["/nologo", "/c", "65001", "/fo"])
                    .arg(&res_path)
                    .arg(&rc_path)
                    .status()
                    .expect("failed to execute rc.exe");
                assert!(
                    status.success(),
                    "rc.exe failed to compile app.rc (exit={:?})",
                    status.code()
                );
                println!("cargo:rustc-link-arg={}", res_path.display());
            } else {
                println!("cargo:warning=rc.exe not found; skipping embedded icon/version resources");
            }
        }
    }
}
