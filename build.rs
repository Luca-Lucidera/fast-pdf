use std::env;
use std::fs;
use std::path::{Path, PathBuf};
use std::process::Command;

fn main() {
    println!("cargo:rerun-if-changed=assets/fpdf.ico");
    println!("cargo:rerun-if-env-changed=CARGO_PKG_VERSION");

    if env::var("CARGO_CFG_TARGET_OS").as_deref() != Ok("windows") {
        return;
    }

    let manifest_dir = PathBuf::from(env::var("CARGO_MANIFEST_DIR").expect("CARGO_MANIFEST_DIR"));
    let assets_dir = manifest_dir.join("assets");
    let ico_file = assets_dir.join("fpdf.ico");
    if !ico_file.is_file() {
        return;
    }

    let Some(rc_exe) = find_rc_exe() else {
        println!("cargo:warning=Windows SDK rc.exe not found; fpdf.exe will be built without embedded icon/version resources");
        return;
    };

    let version_str = env::var("CARGO_PKG_VERSION").unwrap_or_else(|_| "0.1.0".into());
    let (maj, min, pat) = parse_semver(&version_str);
    let version_csv = format!("{maj},{min},{pat},0");

    let rc_content = format!(
        r#"#pragma code_page(65001)

// Resource ID 1 is loaded automatically by GPUI on Windows via LoadImageW(module, PCWSTR(1), IMAGE_ICON, ...)
// and serves as icon index 0 in Windows Explorer, Default Apps, and file associations.
1 ICON "fpdf.ico"

1 VERSIONINFO
FILEVERSION     {version_csv}
PRODUCTVERSION  {version_csv}
FILEOS          0x40004L
FILETYPE        0x1L
FILESUBTYPE     0x0L
BEGIN
    BLOCK "StringFileInfo"
    BEGIN
        BLOCK "041004B0"
        BEGIN
            VALUE "CompanyName",      "FPDF"
            VALUE "FileDescription",  "FPDF"
            VALUE "FileVersion",      "{version_str}"
            VALUE "InternalName",     "fpdf"
            VALUE "OriginalFilename", "fpdf.exe"
            VALUE "ProductName",      "FPDF"
            VALUE "ProductVersion",   "{version_str}"
        END
        BLOCK "040904B0"
        BEGIN
            VALUE "CompanyName",      "FPDF"
            VALUE "FileDescription",  "FPDF"
            VALUE "FileVersion",      "{version_str}"
            VALUE "InternalName",     "fpdf"
            VALUE "OriginalFilename", "fpdf.exe"
            VALUE "ProductName",      "FPDF"
            VALUE "ProductVersion",   "{version_str}"
        END
    END
    BLOCK "VarFileInfo"
    BEGIN
        VALUE "Translation", 0x0410, 1200, 0x0409, 1200
    END
END
"#
    );

    let out_dir = PathBuf::from(env::var("OUT_DIR").expect("OUT_DIR"));
    let rc_file = out_dir.join("fpdf.rc");
    let res_file = out_dir.join("fpdf.res");
    fs::write(&rc_file, rc_content).expect("write generated fpdf.rc");

    let status = Command::new(&rc_exe)
        .arg("/nologo")
        .arg("/I")
        .arg(&assets_dir)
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

fn parse_semver(s: &str) -> (u16, u16, u16) {
    let core = s.split(['-', '+']).next().unwrap_or("0.1.0");
    let mut parts = core.split('.').map(|p| p.parse::<u16>().unwrap_or(0));
    let maj = parts.next().unwrap_or(0);
    let min = parts.next().unwrap_or(1);
    let pat = parts.next().unwrap_or(0);
    (maj, min, pat)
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
    let entries = fs::read_dir(bin_root).ok()?;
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
