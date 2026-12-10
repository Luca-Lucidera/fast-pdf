use std::env;
use std::path::{Path, PathBuf};
use std::process::Command;

fn main() {
    println!("cargo:rerun-if-changed=assets/fpdf.rc");
    println!("cargo:rerun-if-changed=assets/fpdf.ico");

    if env::var("CARGO_CFG_TARGET_OS").as_deref() != Ok("windows") {
        return;
    }

    let manifest_dir = PathBuf::from(env::var("CARGO_MANIFEST_DIR").expect("CARGO_MANIFEST_DIR"));
    let rc_file = manifest_dir.join("assets").join("fpdf.rc");
    let ico_file = manifest_dir.join("assets").join("fpdf.ico");
    if !rc_file.is_file() || !ico_file.is_file() {
        return;
    }

    let out_dir = PathBuf::from(env::var("OUT_DIR").expect("OUT_DIR"));
    let res_file = out_dir.join("fpdf.res");

    let Some(rc_exe) = find_rc_exe() else {
        println!("cargo:warning=Windows SDK rc.exe not found; fpdf.exe will be built without embedded icon/version resources");
        return;
    };

    let status = Command::new(&rc_exe)
        .arg("/nologo")
        .arg("/fo")
        .arg(&res_file)
        .arg(&rc_file)
        .status()
        .unwrap_or_else(|e| panic!("failed to run {}: {e}", rc_exe.display()));

    if !status.success() {
        panic!("{} failed with status {status}", rc_exe.display());
    }

    println!("cargo:rustc-link-arg-bin=fpdf={}", res_file.display());
}

fn find_rc_exe() -> Option<PathBuf> {
    if let Ok(path) = env::var("RC") {
        let p = PathBuf::from(path);
        if p.is_file() {
            return Some(p);
        }
    }

    if let Some(paths) = env::var_os("PATH") {
        for dir in env::split_paths(&paths) {
            let cand = dir.join("rc.exe");
            if cand.is_file() {
                return Some(cand);
            }
        }
    }

    let arch = match env::var("CARGO_CFG_TARGET_ARCH").as_deref() {
        Ok("aarch64") => "arm64",
        Ok("x86") => "x86",
        _ => "x64",
    };

    let kit_roots = [
        env::var("ProgramFiles(x86)").ok().map(|p| PathBuf::from(p).join(r"Windows Kits\10\bin")),
        env::var("ProgramFiles").ok().map(|p| PathBuf::from(p).join(r"Windows Kits\10\bin")),
    ];

    for root in kit_roots.into_iter().flatten() {
        if let Some(found) = latest_kit_rc(&root, arch) {
            return Some(found);
        }
    }
    None
}

fn latest_kit_rc(bin_root: &Path, arch: &str) -> Option<PathBuf> {
    let entries = std::fs::read_dir(bin_root).ok()?;
    let mut versions: Vec<PathBuf> = entries
        .filter_map(|e| e.ok().map(|e| e.path()))
        .filter(|p| p.is_dir())
        .collect();
    versions.sort();
    for dir in versions.into_iter().rev() {
        let cand = dir.join(arch).join("rc.exe");
        if cand.is_file() {
            return Some(cand);
        }
    }
    let direct = bin_root.join(arch).join("rc.exe");
    direct.is_file().then_some(direct)
}
