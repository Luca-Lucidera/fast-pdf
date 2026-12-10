//! In-app updater backed by GitHub Releases (`Luca-Lucidera/fast-pdf`).
//!
//! Responsibilities:
//! - Non-blocking startup check against GitHub Releases (silently ignores offline/network errors).
//! - Spec-compliant SemVer 2.0.0 parsing & comparison, filtering out drafts and prereleases.
//! - Platform & Windows install-mode (Inno Setup installer vs portable zip) asset selection.
//! - Streaming HTTPS download (`ureq` + `rustls`/`ring`) with live progress and SHA-256 checksum
//!   verification against `SHA256SUMS.txt` using our in-tree streaming `Sha256`.
//! - Cross-platform install handoff:
//!   - Windows installer (`-setup.exe`): waits for app exit, runs Inno Setup `/SILENT`, relaunches.
//!   - Windows portable (`.zip`): extracts `fpdf.exe` in pure Rust, waits for exit, swaps with
//!     rollback safety, relaunches.
//!   - macOS (`-macos-arm64.zip`): replaces writable `.app` bundle via `ditto` + relaunch, or
//!     reveals the verified archive for manual install.
//!   - Linux (`-linux-x64.tar.gz`): atomically replaces writable binary via `tar` + relaunch, or
//!     reveals the verified archive for manual install.

use std::cmp::Ordering;
use std::fmt;
use std::fs;
use std::io::{self, Read, Write};
use std::path::{Path, PathBuf};
use std::sync::{Arc, mpsc};
use std::time::{Duration, Instant};

use crate::app_state::{self, Json};
use crate::engine::Waker;
use crate::pdf::crypto::Sha256;

pub const REPO_OWNER: &str = "Luca-Lucidera";
pub const REPO_NAME: &str = "fast-pdf";
pub const CURRENT_VERSION: &str = env!("CARGO_PKG_VERSION");

const LATEST_RELEASE_API_URL: &str = "https://api.github.com/repos/Luca-Lucidera/fast-pdf/releases/latest";
const RELEASES_PAGE_URL: &str = "https://github.com/Luca-Lucidera/fast-pdf/releases/latest";
const CHECK_TIMEOUT: Duration = Duration::from_secs(10);
const DOWNLOAD_TIMEOUT: Duration = Duration::from_secs(300);
const MAX_JSON_BYTES: usize = 2 * 1024 * 1024;
const MAX_CHECKSUMS_BYTES: usize = 256 * 1024;
const PROGRESS_THROTTLE: Duration = Duration::from_millis(90);

// ============================================================================
// SemVer 2.0.0
// ============================================================================

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum PreId {
    Num(u64),
    Str(String),
}

impl Ord for PreId {
    fn cmp(&self, other: &Self) -> Ordering {
        match (self, other) {
            (PreId::Num(a), PreId::Num(b)) => a.cmp(b),
            (PreId::Num(_), PreId::Str(_)) => Ordering::Less,
            (PreId::Str(_), PreId::Num(_)) => Ordering::Greater,
            (PreId::Str(a), PreId::Str(b)) => a.cmp(b),
        }
    }
}

impl PartialOrd for PreId {
    fn partial_cmp(&self, other: &Self) -> Option<Ordering> {
        Some(self.cmp(other))
    }
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Version {
    pub major: u64,
    pub minor: u64,
    pub patch: u64,
    pub pre: Vec<PreId>,
}

impl Version {
    /// Parses a SemVer string such as `"0.1.0"`, `"v0.2.1"`, `"v1.0.0-rc.1+build.7"`.
    pub fn parse(raw: &str) -> Option<Self> {
        let s = raw.trim();
        let s = s.strip_prefix('v').or_else(|| s.strip_prefix('V')).unwrap_or(s);
        if s.is_empty() {
            return None;
        }
        let without_build = match s.split_once('+') {
            Some((before, build)) => {
                if build.is_empty()
                    || !build.bytes().all(|b| b.is_ascii_alphanumeric() || b == b'-' || b == b'.')
                {
                    return None;
                }
                before
            }
            None => s,
        };
        let (core, pre_str) = match without_build.split_once('-') {
            Some((c, p)) => (c, Some(p)),
            None => (without_build, None),
        };

        let mut parts = core.split('.');
        let major = parse_numeric_id(parts.next()?)?;
        let minor = parse_numeric_id(parts.next()?)?;
        let patch = parse_numeric_id(parts.next()?)?;
        if parts.next().is_some() {
            return None;
        }

        let mut pre = Vec::new();
        if let Some(p) = pre_str {
            if p.is_empty() {
                return None;
            }
            for ident in p.split('.') {
                if ident.is_empty() || !ident.bytes().all(|b| b.is_ascii_alphanumeric() || b == b'-') {
                    return None;
                }
                if ident.bytes().all(|b| b.is_ascii_digit()) {
                    pre.push(PreId::Num(parse_numeric_id(ident)?));
                } else {
                    pre.push(PreId::Str(ident.to_string()));
                }
            }
        }

        Some(Version { major, minor, patch, pre })
    }

    pub fn current() -> Self {
        Self::parse(CURRENT_VERSION).unwrap_or(Version { major: 0, minor: 0, patch: 0, pre: Vec::new() })
    }

    pub fn is_prerelease(&self) -> bool {
        !self.pre.is_empty()
    }
}

fn parse_numeric_id(s: &str) -> Option<u64> {
    if s.is_empty() || !s.bytes().all(|b| b.is_ascii_digit()) {
        return None;
    }
    if s.len() > 1 && s.starts_with('0') {
        return None;
    }
    s.parse::<u64>().ok()
}

impl Ord for Version {
    fn cmp(&self, other: &Self) -> Ordering {
        (self.major, self.minor, self.patch)
            .cmp(&(other.major, other.minor, other.patch))
            .then_with(|| match (self.pre.is_empty(), other.pre.is_empty()) {
                (true, true) => Ordering::Equal,
                (true, false) => Ordering::Greater,
                (false, true) => Ordering::Less,
                (false, false) => self.pre.cmp(&other.pre),
            })
    }
}

impl PartialOrd for Version {
    fn partial_cmp(&self, other: &Self) -> Option<Ordering> {
        Some(self.cmp(other))
    }
}

impl fmt::Display for Version {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "{}.{}.{}", self.major, self.minor, self.patch)?;
        if !self.pre.is_empty() {
            f.write_str("-")?;
            for (i, id) in self.pre.iter().enumerate() {
                if i > 0 {
                    f.write_str(".")?;
                }
                match id {
                    PreId::Num(n) => write!(f, "{n}")?,
                    PreId::Str(s) => f.write_str(s)?,
                }
            }
        }
        Ok(())
    }
}

// ============================================================================
// GitHub Release Model & JSON Parsing
// ============================================================================

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ReleaseAsset {
    pub name: String,
    pub download_url: String,
    pub size: u64,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ReleaseInfo {
    pub tag: String,
    pub version: Version,
    pub html_url: String,
    pub draft: bool,
    pub prerelease: bool,
    pub assets: Vec<ReleaseAsset>,
}

impl ReleaseInfo {
    /// Display label prefixed with `v` (e.g. `v0.2.0`).
    pub fn display_version(&self) -> String {
        format!("v{}", self.version)
    }
}

fn is_https_url(url: &str) -> bool {
    url.starts_with("https://")
}

fn parse_release_object(obj: &Json) -> Result<ReleaseInfo, String> {
    let tag = obj
        .get("tag_name")
        .and_then(Json::as_str)
        .filter(|s| !s.trim().is_empty())
        .ok_or_else(|| "release senza tag_name".to_string())?
        .trim()
        .to_string();
    let version = Version::parse(&tag).ok_or_else(|| format!("tag versione non valido: {tag}"))?;
    let html_url = obj
        .get("html_url")
        .and_then(Json::as_str)
        .filter(|u| is_https_url(u))
        .map(str::to_string)
        .unwrap_or_else(|| format!("https://github.com/{REPO_OWNER}/{REPO_NAME}/releases/tag/{tag}"));
    let draft = obj.get("draft").and_then(Json::as_bool).unwrap_or(false);
    let prerelease = obj.get("prerelease").and_then(Json::as_bool).unwrap_or(false);

    let mut assets = Vec::new();
    if let Some(Json::Arr(items)) = obj.get("assets") {
        for item in items {
            let Some(aname) = item.get("name").and_then(Json::as_str).filter(|s| !s.is_empty()) else {
                continue;
            };
            let Some(url) = item
                .get("browser_download_url")
                .and_then(Json::as_str)
                .filter(|u| is_https_url(u))
            else {
                continue;
            };
            let size = item.get("size").and_then(Json::as_u64).unwrap_or(0);
            assets.push(ReleaseAsset {
                name: aname.to_string(),
                download_url: url.to_string(),
                size,
            });
        }
    }

    Ok(ReleaseInfo {
        tag,
        version,
        html_url,
        draft,
        prerelease,
        assets,
    })
}

/// Parses a single GitHub Release JSON payload or an array of releases, returning the newest
/// stable (non-draft, non-prerelease) release strictly greater than `current`.
pub fn find_newer_release_in_json(body: &str, current: &Version) -> Result<Option<ReleaseInfo>, String> {
    let root = app_state::parse_json(body)?;
    let candidates: Vec<ReleaseInfo> = match root {
        Json::Obj(_) => vec![parse_release_object(&root)?],
        Json::Arr(items) => items.iter().filter_map(|item| parse_release_object(item).ok()).collect(),
        _ => return Err("risposta GitHub Releases non valida".into()),
    };

    let best = candidates
        .into_iter()
        .filter(|r| !r.draft && !r.prerelease && !r.version.is_prerelease())
        .filter(|r| r.version > *current)
        .max_by(|a, b| a.version.cmp(&b.version));

    Ok(best)
}

// ============================================================================
// Platform & Asset Selection
// ============================================================================

#[allow(dead_code)] // Non-host variants are exercised by cross-platform unit tests.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum WindowsInstallKind {
    Installer,
    Portable,
}

#[allow(dead_code)] // Non-host variants are exercised by cross-platform unit tests.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum TargetPlatform {
    WindowsX64(WindowsInstallKind),
    MacosArm64,
    LinuxX64,
    Other,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum SelectedAssetKind {
    WindowsInstaller,
    WindowsPortableZip,
    MacosAppZip,
    LinuxTarGz,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct SelectedAsset {
    pub asset: ReleaseAsset,
    pub kind: SelectedAssetKind,
}

/// Detects whether a Windows installation was installed via Inno Setup (presence of `unins*.exe`
/// alongside `fpdf.exe`) or extracted as a portable archive.
#[cfg(any(target_os = "windows", test))]
pub fn detect_windows_install_kind(exe_path: &Path) -> WindowsInstallKind {
    let Some(dir) = exe_path.parent() else {
        return WindowsInstallKind::Portable;
    };
    if dir.join("unins000.exe").is_file() {
        return WindowsInstallKind::Installer;
    }
    if let Ok(entries) = fs::read_dir(dir) {
        for entry in entries.flatten() {
            if let Some(name) = entry.file_name().to_str() {
                let lower = name.to_ascii_lowercase();
                if lower.starts_with("unins") && lower.ends_with(".exe") && entry.path().is_file() {
                    return WindowsInstallKind::Installer;
                }
            }
        }
    }
    WindowsInstallKind::Portable
}

pub fn current_target_platform() -> TargetPlatform {
    #[cfg(all(target_os = "windows", target_arch = "x86_64"))]
    {
        let kind = std::env::current_exe()
            .map(|p| detect_windows_install_kind(&p))
            .unwrap_or(WindowsInstallKind::Portable);
        TargetPlatform::WindowsX64(kind)
    }
    #[cfg(all(target_os = "macos", target_arch = "aarch64"))]
    {
        TargetPlatform::MacosArm64
    }
    #[cfg(all(target_os = "linux", target_arch = "x86_64"))]
    {
        TargetPlatform::LinuxX64
    }
    #[cfg(not(any(
        all(target_os = "windows", target_arch = "x86_64"),
        all(target_os = "macos", target_arch = "aarch64"),
        all(target_os = "linux", target_arch = "x86_64"),
    )))]
    {
        TargetPlatform::Other
    }
}

fn find_asset_by_suffix<'a>(release: &'a ReleaseInfo, exact_suffix: &str) -> Option<&'a ReleaseAsset> {
    let expected = format!("fpdf-{}{}", release.tag, exact_suffix);
    if let Some(a) = release.assets.iter().find(|a| a.name.eq_ignore_ascii_case(&expected)) {
        return Some(a);
    }
    let suffix_lower = exact_suffix.to_ascii_lowercase();
    release
        .assets
        .iter()
        .find(|a| a.name.to_ascii_lowercase().ends_with(&suffix_lower))
}

/// Picks the best release asset for `target`, honoring Windows installer vs portable mode
/// with clean fallback when only one Windows package is published.
pub fn select_asset(release: &ReleaseInfo, target: TargetPlatform) -> Option<SelectedAsset> {
    match target {
        TargetPlatform::WindowsX64(WindowsInstallKind::Installer) => {
            if let Some(a) = find_asset_by_suffix(release, "-windows-x64-setup.exe") {
                return Some(SelectedAsset { asset: a.clone(), kind: SelectedAssetKind::WindowsInstaller });
            }
            find_asset_by_suffix(release, "-windows-x64.zip")
                .map(|a| SelectedAsset { asset: a.clone(), kind: SelectedAssetKind::WindowsPortableZip })
        }
        TargetPlatform::WindowsX64(WindowsInstallKind::Portable) => {
            if let Some(a) = find_asset_by_suffix(release, "-windows-x64.zip") {
                return Some(SelectedAsset { asset: a.clone(), kind: SelectedAssetKind::WindowsPortableZip });
            }
            find_asset_by_suffix(release, "-windows-x64-setup.exe")
                .map(|a| SelectedAsset { asset: a.clone(), kind: SelectedAssetKind::WindowsInstaller })
        }
        TargetPlatform::MacosArm64 => find_asset_by_suffix(release, "-macos-arm64.zip")
            .map(|a| SelectedAsset { asset: a.clone(), kind: SelectedAssetKind::MacosAppZip }),
        TargetPlatform::LinuxX64 => find_asset_by_suffix(release, "-linux-x64.tar.gz")
            .map(|a| SelectedAsset { asset: a.clone(), kind: SelectedAssetKind::LinuxTarGz }),
        TargetPlatform::Other => None,
    }
}

pub fn find_checksums_asset(release: &ReleaseInfo) -> Option<&ReleaseAsset> {
    release
        .assets
        .iter()
        .find(|a| a.name.eq_ignore_ascii_case("SHA256SUMS.txt"))
}

pub fn require_checksums_asset(release: &ReleaseInfo) -> Result<&ReleaseAsset, String> {
    find_checksums_asset(release).ok_or_else(|| {
        "File SHA256SUMS.txt mancante nella release: impossibile verificare l\u{2019}integrit\u{00E0} dell\u{2019}aggiornamento."
            .to_string()
    })
}

// ============================================================================
// SHA-256 Checksum Parsing & Verification
// ============================================================================

/// Parses standard `sha256sum` output lines (`<64-hex>  <filename>` or `<64-hex> *<filename>`).
pub fn parse_sha256sums(text: &str) -> Vec<(String, String)> {
    let mut out = Vec::new();
    for raw_line in text.lines() {
        let line = raw_line.trim().trim_start_matches('\u{FEFF}');
        if line.is_empty() || line.starts_with('#') {
            continue;
        }
        let mut split = line.splitn(2, |c: char| c.is_ascii_whitespace());
        let Some(hash) = split.next() else { continue };
        let Some(rest) = split.next() else { continue };
        if hash.len() != 64 || !hash.bytes().all(|b| b.is_ascii_hexdigit()) {
            continue;
        }
        let file = rest.trim_start().trim_start_matches('*').trim();
        let file = file.strip_prefix("./").unwrap_or(file);
        if file.is_empty() {
            continue;
        }
        out.push((file.to_string(), hash.to_ascii_lowercase()));
    }
    out
}

/// Looks up the expected lowercase hex SHA-256 digest for `asset_name` inside `SHA256SUMS.txt`.
pub fn lookup_sha256(sums_text: &str, asset_name: &str) -> Option<String> {
    let entries = parse_sha256sums(sums_text);
    if let Some((_, h)) = entries.iter().find(|(name, _)| name == asset_name) {
        return Some(h.clone());
    }
    entries
        .iter()
        .find(|(name, _)| {
            let base = name.rsplit(['/', '\\']).next().unwrap_or(name);
            base.eq_ignore_ascii_case(asset_name)
        })
        .map(|(_, h)| h.clone())
}

pub fn format_hex_lower(digest: &[u8; 32]) -> String {
    const HEX: &[u8; 16] = b"0123456789abcdef";
    let mut s = String::with_capacity(64);
    for &b in digest {
        s.push(HEX[(b >> 4) as usize] as char);
        s.push(HEX[(b & 0x0F) as usize] as char);
    }
    s
}

/// Verifies that `computed_hex` matches `expected_hex` (case-insensitive, 64 hex chars).
pub fn verify_sha256_digest(computed_hex: &str, expected_hex: &str) -> Result<(), String> {
    let exp = expected_hex.trim().to_ascii_lowercase();
    let got = computed_hex.trim().to_ascii_lowercase();
    if exp.len() != 64 || !exp.bytes().all(|b| b.is_ascii_hexdigit()) {
        return Err("checksum SHA-256 atteso non valido".into());
    }
    if got != exp {
        return Err("Verifica integrit\u{00E0} (SHA-256) non riuscita. Aggiornamento annullato.".into());
    }
    Ok(())
}

#[cfg(test)]
pub fn verify_sha256_bytes(data: &[u8], expected_hex: &str) -> Result<(), String> {
    let mut h = Sha256::new();
    h.update(data);
    let got = format_hex_lower(&h.finalize());
    verify_sha256_digest(&got, expected_hex)
}

// ============================================================================
// Pure-Rust Minimal ZIP Extractor (for Windows Portable updates & tests)
// ============================================================================

#[cfg(any(target_os = "windows", test))]
fn crc32(data: &[u8]) -> u32 {
    let mut crc = 0xFFFF_FFFFu32;
    for &b in data {
        crc ^= b as u32;
        for _ in 0..8 {
            let mask = (crc & 1).wrapping_neg();
            crc = (crc >> 1) ^ (0xEDB8_8320 & mask);
        }
    }
    !crc
}

#[cfg(any(target_os = "windows", test))]
fn is_safe_zip_entry_name(name: &str) -> bool {
    if name.is_empty() || name.starts_with('/') || name.starts_with('\\') || name.contains(':') {
        return false;
    }
    !name.split(['/', '\\']).any(|seg| seg == "..")
}

/// Extracts all regular files from a ZIP archive (Store = 0 and Deflate = 8) into `dest_dir`,
/// validating entry paths, uncompressed sizes, and CRC-32 checksums.
#[cfg(any(target_os = "windows", test))]
pub fn extract_zip_archive(zip_bytes: &[u8], dest_dir: &Path) -> Result<Vec<PathBuf>, String> {
    const EOCD_SIG: [u8; 4] = [0x50, 0x4B, 0x05, 0x06];
    const CD_SIG: [u8; 4] = [0x50, 0x4B, 0x01, 0x02];
    const LFH_SIG: [u8; 4] = [0x50, 0x4B, 0x03, 0x04];

    if zip_bytes.len() < 22 {
        return Err("archivio ZIP troppo corto o danneggiato".into());
    }
    let search_start = zip_bytes.len().saturating_sub(22 + 65_535);
    let eocd_pos = (search_start..=zip_bytes.len() - 22)
        .rev()
        .find(|&i| zip_bytes[i..i + 4] == EOCD_SIG)
        .ok_or_else(|| "archivio ZIP non valido (EOCD mancante)".to_string())?;

    let u16_le = |off: usize| -> Result<u16, String> {
        let s = zip_bytes.get(off..off + 2).ok_or_else(|| "archivio ZIP troncato".to_string())?;
        Ok(u16::from_le_bytes([s[0], s[1]]))
    };
    let u32_le = |off: usize| -> Result<u32, String> {
        let s = zip_bytes.get(off..off + 4).ok_or_else(|| "archivio ZIP troncato".to_string())?;
        Ok(u32::from_le_bytes([s[0], s[1], s[2], s[3]]))
    };

    let entry_count = u16_le(eocd_pos + 10)? as usize;
    let cd_size = u32_le(eocd_pos + 12)? as usize;
    let cd_offset = u32_le(eocd_pos + 16)? as usize;
    if cd_offset.checked_add(cd_size).is_none_or(|end| end > zip_bytes.len()) {
        return Err("directory centrale ZIP fuori limiti".into());
    }

    fs::create_dir_all(dest_dir).map_err(|e| format!("impossibile creare cartella di estrazione: {e}"))?;

    let mut extracted = Vec::new();
    let mut pos = cd_offset;
    for _ in 0..entry_count {
        if pos + 46 > cd_offset + cd_size || zip_bytes[pos..pos + 4] != CD_SIG {
            return Err("voce directory centrale ZIP non valida".into());
        }
        let method = u16_le(pos + 10)?;
        let expected_crc = u32_le(pos + 16)?;
        let comp_size = u32_le(pos + 20)? as usize;
        let uncomp_size = u32_le(pos + 24)? as usize;
        let name_len = u16_le(pos + 28)? as usize;
        let extra_len = u16_le(pos + 30)? as usize;
        let comment_len = u16_le(pos + 32)? as usize;
        let local_off = u32_le(pos + 42)? as usize;

        let name_bytes = zip_bytes
            .get(pos + 46..pos + 46 + name_len)
            .ok_or_else(|| "nome file ZIP troncato".to_string())?;
        let name = std::str::from_utf8(name_bytes).map_err(|_| "nome file ZIP non UTF-8".to_string())?;
        pos += 46 + name_len + extra_len + comment_len;

        if name.ends_with('/') || name.ends_with('\\') {
            continue;
        }
        if !is_safe_zip_entry_name(name) {
            return Err(format!("percorso non sicuro nell'archivio ZIP: {name}"));
        }

        if local_off + 30 > zip_bytes.len() || zip_bytes[local_off..local_off + 4] != LFH_SIG {
            return Err("intestazione locale ZIP non valida".into());
        }
        let l_name_len = u16_le(local_off + 26)? as usize;
        let l_extra_len = u16_le(local_off + 28)? as usize;
        let data_start = local_off + 30 + l_name_len + l_extra_len;
        let data_end = data_start
            .checked_add(comp_size)
            .filter(|&e| e <= zip_bytes.len())
            .ok_or_else(|| "dati compressi ZIP fuori limiti".to_string())?;
        let compressed = &zip_bytes[data_start..data_end];

        let content = match method {
            0 => compressed.to_vec(),
            8 => {
                let (out, ok) = crate::pdf::inflate::inflate(compressed, uncomp_size);
                if !ok {
                    return Err(format!("decompressione DEFLATE fallita per {name}"));
                }
                out
            }
            m => return Err(format!("metodo di compressione ZIP non supportato ({m})")),
        };

        if content.len() != uncomp_size || crc32(&content) != expected_crc {
            return Err(format!("checksum CRC-32 non valido per {name}"));
        }

        let rel = name.replace('\\', "/");
        let out_path = dest_dir.join(&rel);
        if let Some(parent) = out_path.parent() {
            fs::create_dir_all(parent)
                .map_err(|e| format!("impossibile creare sottocartella: {e}"))?;
        }
        fs::write(&out_path, &content)
            .map_err(|e| format!("impossibile scrivere {}: {e}", out_path.display()))?;
        extracted.push(out_path);
    }

    Ok(extracted)
}

// ============================================================================
// HTTP Client (ureq + rustls/ring)
// ============================================================================

fn build_agent(timeout: Duration) -> ureq::Agent {
    // Reuse the `ring` provider already linked by GPUI instead of pulling in `aws-lc-sys`/`cmake`.
    #[allow(deprecated)]
    let crypto = Arc::new(rustls::crypto::ring::default_provider());
    let tls = ureq::tls::TlsConfig::builder()
        .provider(ureq::tls::TlsProvider::Rustls)
        .root_certs(ureq::tls::RootCerts::WebPki)
        .unversioned_rustls_crypto_provider(crypto)
        .build();
    ureq::Agent::config_builder()
        .tls_config(tls)
        .timeout_connect(Some(Duration::from_secs(8)))
        .timeout_global(Some(timeout))
        .user_agent(format!("fpdf/{CURRENT_VERSION} (+https://github.com/{REPO_OWNER}/{REPO_NAME})"))
        .build()
        .new_agent()
}

fn fetch_text(agent: &ureq::Agent, url: &str, max_bytes: usize, github_api: bool) -> Result<String, String> {
    if !is_https_url(url) {
        return Err("URL non sicuro (richiesto HTTPS)".into());
    }
    let mut req = agent.get(url);
    if github_api {
        req = req
            .header("Accept", "application/vnd.github+json")
            .header("X-GitHub-Api-Version", "2022-11-28");
    }
    let resp = req.call().map_err(|e| format!("richiesta di rete non riuscita: {e}"))?;
    let mut reader = resp.into_body().into_reader().take((max_bytes + 1) as u64);
    let mut buf = Vec::new();
    reader
        .read_to_end(&mut buf)
        .map_err(|e| format!("lettura risposta non riuscita: {e}"))?;
    if buf.len() > max_bytes {
        return Err("risposta del server troppo grande".into());
    }
    String::from_utf8(buf).map_err(|_| "risposta del server non UTF-8".into())
}

fn download_asset_with_sha256(
    agent: &ureq::Agent,
    url: &str,
    dest: &Path,
    expected_size: Option<u64>,
    mut on_progress: impl FnMut(u64, Option<u64>),
) -> Result<String, String> {
    if !is_https_url(url) {
        return Err("URL di download non sicuro (richiesto HTTPS)".into());
    }
    let resp = agent
        .get(url)
        .header("Accept", "application/octet-stream")
        .call()
        .map_err(|e| format!("download non riuscito: {e}"))?;

    let header_len = resp
        .headers()
        .get("content-length")
        .and_then(|v| v.to_str().ok())
        .and_then(|s| s.trim().parse::<u64>().ok())
        .filter(|&n| n > 0);
    let total = header_len.or(expected_size.filter(|&n| n > 0));

    if let Some(parent) = dest.parent() {
        fs::create_dir_all(parent)
            .map_err(|e| format!("impossibile creare la cartella aggiornamenti: {e}"))?;
    }
    let part = dest.with_extension("part");
    let mut file = fs::File::create(&part)
        .map_err(|e| format!("impossibile creare il file temporaneo: {e}"))?;

    let mut reader = resp.into_body().into_reader();
    let mut hasher = Sha256::new();
    let mut buf = [0u8; 64 * 1024];
    let mut downloaded = 0u64;
    let mut last_report = Instant::now() - PROGRESS_THROTTLE;

    let res = (|| -> io::Result<()> {
        loop {
            let n = reader.read(&mut buf)?;
            if n == 0 {
                break;
            }
            file.write_all(&buf[..n])?;
            hasher.update(&buf[..n]);
            downloaded = downloaded.saturating_add(n as u64);
            if last_report.elapsed() >= PROGRESS_THROTTLE {
                on_progress(downloaded, total);
                last_report = Instant::now();
            }
        }
        file.flush()?;
        Ok(())
    })();

    drop(file);
    if let Err(e) = res {
        let _ = fs::remove_file(&part);
        return Err(format!("errore durante il salvataggio del download: {e}"));
    }
    if downloaded == 0 {
        let _ = fs::remove_file(&part);
        return Err("il file scaricato \u{00E8} vuoto".into());
    }
    on_progress(downloaded, total.or(Some(downloaded)));

    let _ = fs::remove_file(dest);
    fs::rename(&part, dest).map_err(|e| {
        let _ = fs::remove_file(&part);
        format!("impossibile finalizzare il file scaricato: {e}")
    })?;

    Ok(format_hex_lower(&hasher.finalize()))
}

// ============================================================================
// Platform Install Handoff
// ============================================================================

#[derive(Clone, Debug)]
pub enum PreparedUpdate {
    /// Downloaded & verified artifact ready to be installed and restart the app.
    AutoInstall {
        work_dir: PathBuf,
        artifact: PathBuf,
        kind: SelectedAssetKind,
    },
    /// Downloaded & verified archive on macOS/Linux where auto-replace isn't writable.
    ManualArchive {
        path: PathBuf,
        message: String,
    },
    /// No matching prebuilt asset for this OS/architecture; open the GitHub Release page.
    OpenReleasePage {
        url: String,
        message: String,
    },
}

fn updates_work_dir(tag: &str) -> PathBuf {
    let safe_tag: String = tag
        .chars()
        .map(|c| if c.is_ascii_alphanumeric() || c == '.' || c == '-' || c == '_' { c } else { '_' })
        .collect();
    let stamp = app_state::unix_now();
    app_state::default_data_dir()
        .join("updates")
        .join(format!("{safe_tag}-{}-{stamp}", std::process::id()))
}

#[cfg(target_os = "windows")]
fn apply_prepared_platform(work_dir: &Path, artifact: &Path, kind: SelectedAssetKind) -> Result<(), String> {
    use std::os::windows::process::CommandExt;
    const CREATE_NO_WINDOW: u32 = 0x0800_0000;

    let current_exe = std::env::current_exe()
        .map_err(|e| format!("impossibile individuare l'eseguibile corrente: {e}"))?;
    let current_exe_str = current_exe.to_string_lossy();
    let clean_exe = PathBuf::from(current_exe_str.strip_prefix(r"\\?\").unwrap_or(&current_exe_str));
    let pid = std::process::id().to_string();

    match kind {
        SelectedAssetKind::WindowsInstaller => {
            let script_path = work_dir.join("apply-installer.ps1");
            let script = r#"param(
    [int]$OldPid,
    [string]$Installer,
    [string]$Relaunch,
    [string]$CleanupDir
)
$ErrorActionPreference = 'SilentlyContinue'
try { Wait-Process -Id $OldPid -Timeout 15 -ErrorAction SilentlyContinue } catch {}
Start-Sleep -Milliseconds 350
$proc = Start-Process -FilePath $Installer -ArgumentList '/SP-','/SILENT','/CLOSEAPPLICATIONS' -Wait -PassThru
if ($proc -and $proc.ExitCode -eq 0 -and (Test-Path -LiteralPath $Relaunch)) {
    Start-Process -FilePath $Relaunch
}
Start-Sleep -Milliseconds 500
Remove-Item -LiteralPath $CleanupDir -Recurse -Force -ErrorAction SilentlyContinue
"#;
            fs::write(&script_path, script)
                .map_err(|e| format!("impossibile preparare lo script di aggiornamento: {e}"))?;

            std::process::Command::new("powershell.exe")
                .creation_flags(CREATE_NO_WINDOW)
                .args(["-NoProfile", "-ExecutionPolicy", "Bypass", "-WindowStyle", "Hidden", "-File"])
                .arg(&script_path)
                .arg("-OldPid")
                .arg(&pid)
                .arg("-Installer")
                .arg(artifact)
                .arg("-Relaunch")
                .arg(&clean_exe)
                .arg("-CleanupDir")
                .arg(work_dir)
                .spawn()
                .map_err(|e| format!("impossibile avviare il programma di installazione: {e}"))?;
            Ok(())
        }
        SelectedAssetKind::WindowsPortableZip => {
            let staging = work_dir.join("staging");
            let zip_bytes = fs::read(artifact)
                .map_err(|e| format!("impossibile leggere l'archivio scaricato: {e}"))?;
            let files = extract_zip_archive(&zip_bytes, &staging)?;
            let new_exe = files
                .iter()
                .find(|p| p.file_name().and_then(|n| n.to_str()).is_some_and(|n| n.eq_ignore_ascii_case("fpdf.exe")))
                .cloned()
                .ok_or_else(|| "l'archivio portable non contiene fpdf.exe".to_string())?;
            let new_ico = files
                .iter()
                .find(|p| p.file_name().and_then(|n| n.to_str()).is_some_and(|n| n.eq_ignore_ascii_case("fpdf.ico")))
                .cloned();
            let target_ico = clean_exe.parent().map(|d| d.join("fpdf.ico"));

            let script_path = work_dir.join("apply-portable.ps1");
            let script = r#"param(
    [int]$OldPid,
    [string]$NewExe,
    [string]$TargetExe,
    [string]$NewIco,
    [string]$TargetIco,
    [string]$CleanupDir
)
$ErrorActionPreference = 'Stop'
try { Wait-Process -Id $OldPid -Timeout 15 -ErrorAction SilentlyContinue } catch {}
$backup = "$TargetExe.old"
$swapped = $false
for ($i = 0; $i -lt 30; $i++) {
    try {
        if (Test-Path -LiteralPath $backup) { Remove-Item -LiteralPath $backup -Force -ErrorAction SilentlyContinue }
        Move-Item -LiteralPath $TargetExe -Destination $backup -Force
        try {
            Move-Item -LiteralPath $NewExe -Destination $TargetExe -Force
            $swapped = $true
            break
        } catch {
            Move-Item -LiteralPath $backup -Destination $TargetExe -Force -ErrorAction SilentlyContinue
            throw
        }
    } catch {
        Start-Sleep -Milliseconds 200
    }
}
if ($swapped) {
    if ($NewIco -and $TargetIco -and (Test-Path -LiteralPath $NewIco)) {
        Copy-Item -LiteralPath $NewIco -Destination $TargetIco -Force -ErrorAction SilentlyContinue
    }
    Remove-Item -LiteralPath $backup -Force -ErrorAction SilentlyContinue
    Start-Process -FilePath $TargetExe
}
Start-Sleep -Milliseconds 500
Remove-Item -LiteralPath $CleanupDir -Recurse -Force -ErrorAction SilentlyContinue
"#;
            fs::write(&script_path, script)
                .map_err(|e| format!("impossibile preparare lo script di sostituzione: {e}"))?;

            std::process::Command::new("powershell.exe")
                .creation_flags(CREATE_NO_WINDOW)
                .args(["-NoProfile", "-ExecutionPolicy", "Bypass", "-WindowStyle", "Hidden", "-File"])
                .arg(&script_path)
                .arg("-OldPid")
                .arg(&pid)
                .arg("-NewExe")
                .arg(&new_exe)
                .arg("-TargetExe")
                .arg(&clean_exe)
                .arg("-NewIco")
                .arg(new_ico.as_deref().unwrap_or(Path::new("")))
                .arg("-TargetIco")
                .arg(target_ico.as_deref().unwrap_or(Path::new("")))
                .arg("-CleanupDir")
                .arg(work_dir)
                .spawn()
                .map_err(|e| format!("impossibile avviare la sostituzione dell'eseguibile: {e}"))?;
            Ok(())
        }
        _ => Err("pacchetto non compatibile con Windows".into()),
    }
}

#[cfg(target_os = "macos")]
fn macos_app_bundle_for_exe(exe: &Path) -> Option<PathBuf> {
    let macos_dir = exe.parent()?;
    if macos_dir.file_name().and_then(|s| s.to_str()) != Some("MacOS") {
        return None;
    }
    let contents_dir = macos_dir.parent()?;
    if contents_dir.file_name().and_then(|s| s.to_str()) != Some("Contents") {
        return None;
    }
    let bundle = contents_dir.parent()?;
    bundle
        .extension()
        .and_then(|e| e.to_str())
        .is_some_and(|e| e.eq_ignore_ascii_case("app"))
        .then(|| bundle.to_path_buf())
}

fn dir_is_writable(dir: &Path) -> bool {
    let probe = dir.join(format!(".fpdf-update-probe-{}", std::process::id()));
    match fs::File::create(&probe) {
        Ok(_) => {
            let _ = fs::remove_file(&probe);
            true
        }
        Err(_) => false,
    }
}

#[cfg(target_os = "macos")]
fn apply_prepared_platform(work_dir: &Path, artifact: &Path, kind: SelectedAssetKind) -> Result<(), String> {
    if kind != SelectedAssetKind::MacosAppZip {
        return Err("pacchetto non compatibile con macOS".into());
    }
    let current_exe = std::env::current_exe()
        .map_err(|e| format!("impossibile individuare l'eseguibile corrente: {e}"))?;
    let Some(app_bundle) = macos_app_bundle_for_exe(&current_exe) else {
        return Err("esecuzione fuori da un bundle FPDF.app".into());
    };
    let staging = work_dir.join("staging");
    fs::create_dir_all(&staging).map_err(|e| format!("impossibile creare cartella staging: {e}"))?;
    let status = std::process::Command::new("ditto")
        .args(["-x", "-k"])
        .arg(artifact)
        .arg(&staging)
        .status()
        .map_err(|e| format!("impossibile estrarre l'archivio macOS: {e}"))?;
    if !status.success() {
        return Err("estrazione archivio macOS non riuscita".into());
    }
    let new_app = staging.join("FPDF.app");
    if !new_app.is_dir() {
        return Err("FPDF.app non trovato nell'archivio".into());
    }
    let pid = std::process::id().to_string();
    let script = r#"
pid="$1"; new_app="$2"; target_app="$3"; cleanup="$4"
i=0
while kill -0 "$pid" 2>/dev/null && [ "$i" -lt 60 ]; do
  sleep 0.25
  i=$((i + 1))
done
backup="${target_app}.old"
rm -rf "$backup"
if mv "$target_app" "$backup"; then
  if mv "$new_app" "$target_app"; then
    rm -rf "$backup"
    open -n "$target_app"
  else
    mv "$backup" "$target_app"
  fi
fi
rm -rf "$cleanup"
"#;
    std::process::Command::new("/bin/sh")
        .arg("-c")
        .arg(script)
        .arg("fpdf-updater")
        .arg(&pid)
        .arg(&new_app)
        .arg(&app_bundle)
        .arg(work_dir)
        .spawn()
        .map_err(|e| format!("impossibile avviare l'aggiornamento macOS: {e}"))?;
    Ok(())
}

#[cfg(target_os = "linux")]
fn apply_prepared_platform(work_dir: &Path, artifact: &Path, kind: SelectedAssetKind) -> Result<(), String> {
    use std::os::unix::fs::PermissionsExt;

    if kind != SelectedAssetKind::LinuxTarGz {
        return Err("pacchetto non compatibile con Linux".into());
    }
    let current_exe = std::env::current_exe()
        .map_err(|e| format!("impossibile individuare l'eseguibile corrente: {e}"))?;
    let target_dir = current_exe
        .parent()
        .ok_or_else(|| "cartella eseguibile non trovata".to_string())?;
    let staging = work_dir.join("staging");
    fs::create_dir_all(&staging).map_err(|e| format!("impossibile creare cartella staging: {e}"))?;

    let status = std::process::Command::new("tar")
        .args(["-xzf"])
        .arg(artifact)
        .arg("-C")
        .arg(&staging)
        .status()
        .map_err(|e| format!("impossibile estrarre l'archivio tar.gz: {e}"))?;
    if !status.success() {
        return Err("estrazione archivio Linux non riuscita".into());
    }

    let mut extracted_bin: Option<PathBuf> = None;
    if let Ok(entries) = fs::read_dir(&staging) {
        for entry in entries.flatten() {
            let p = entry.path();
            if p.is_file() && p.file_name().and_then(|n| n.to_str()) == Some("fpdf") {
                extracted_bin = Some(p);
                break;
            }
            if p.is_dir() {
                let cand = p.join("fpdf");
                if cand.is_file() {
                    extracted_bin = Some(cand);
                    break;
                }
            }
        }
    }
    let new_bin = extracted_bin.ok_or_else(|| "eseguibile fpdf non trovato nell'archivio".to_string())?;
    let staged_target = target_dir.join(format!(".fpdf-update-{}.new", std::process::id()));
    fs::copy(&new_bin, &staged_target)
        .map_err(|e| format!("impossibile copiare il nuovo eseguibile: {e}"))?;
    fs::set_permissions(&staged_target, fs::Permissions::from_mode(0o755))
        .map_err(|e| format!("impossibile impostare i permessi eseguibili: {e}"))?;
    fs::rename(&staged_target, &current_exe).map_err(|e| {
        let _ = fs::remove_file(&staged_target);
        format!("impossibile sostituire l'eseguibile: {e}")
    })?;
    let _ = fs::remove_dir_all(work_dir);

    std::process::Command::new(&current_exe)
        .spawn()
        .map_err(|e| format!("aggiornamento applicato, ma riavvio non riuscito: {e}"))?;
    Ok(())
}

#[cfg(not(any(target_os = "windows", target_os = "macos", target_os = "linux")))]
fn apply_prepared_platform(_work_dir: &Path, _artifact: &Path, _kind: SelectedAssetKind) -> Result<(), String> {
    Err("aggiornamento automatico non supportato su questa piattaforma".into())
}

fn can_auto_install_on_this_platform(kind: SelectedAssetKind) -> bool {
    match kind {
        SelectedAssetKind::WindowsInstaller => {
            #[cfg(target_os = "windows")]
            {
                true
            }
            #[cfg(not(target_os = "windows"))]
            {
                false
            }
        }
        SelectedAssetKind::WindowsPortableZip => {
            #[cfg(target_os = "windows")]
            {
                std::env::current_exe()
                    .ok()
                    .and_then(|e| e.parent().map(dir_is_writable))
                    .unwrap_or(false)
            }
            #[cfg(not(target_os = "windows"))]
            {
                false
            }
        }
        SelectedAssetKind::MacosAppZip => {
            #[cfg(target_os = "macos")]
            {
                std::env::current_exe()
                    .ok()
                    .and_then(|e| macos_app_bundle_for_exe(&e))
                    .and_then(|b| b.parent().map(dir_is_writable))
                    .unwrap_or(false)
            }
            #[cfg(not(target_os = "macos"))]
            {
                false
            }
        }
        SelectedAssetKind::LinuxTarGz => {
            #[cfg(target_os = "linux")]
            {
                std::env::current_exe()
                    .ok()
                    .and_then(|e| e.parent().map(dir_is_writable))
                    .unwrap_or(false)
            }
            #[cfg(not(target_os = "linux"))]
            {
                false
            }
        }
    }
}

/// Executes the prepared update (launching the installer or replacing the binary + restarting).
pub fn apply_prepared(prepared: &PreparedUpdate) -> Result<(), String> {
    match prepared {
        PreparedUpdate::AutoInstall { work_dir, artifact, kind } => {
            apply_prepared_platform(work_dir, artifact, *kind)
        }
        PreparedUpdate::ManualArchive { .. } | PreparedUpdate::OpenReleasePage { .. } => Ok(()),
    }
}

// ============================================================================
// Asynchronous Updater Controller (used by `Viewer`)
// ============================================================================

#[derive(Clone, Debug)]
pub enum UpdateEvent {
    CheckDone(Option<ReleaseInfo>),
    DownloadProgress { downloaded: u64, total: Option<u64> },
    Verifying,
    Prepared(PreparedUpdate),
    Error(String),
}

#[derive(Clone, Debug)]
pub enum UpdateStatus {
    Idle,
    Checking,
    Available(ReleaseInfo),
    Downloading {
        release: ReleaseInfo,
        downloaded: u64,
        total: Option<u64>,
    },
    Verifying(ReleaseInfo),
    ReadyToApply {
        release: ReleaseInfo,
        prepared: PreparedUpdate,
    },
    Installing(ReleaseInfo),
    Failed {
        release: ReleaseInfo,
        error: String,
    },
}

pub enum PollOutcome {
    None,
    Changed,
    ApplyReady {
        release: ReleaseInfo,
    },
    ManualArchive {
        path: PathBuf,
        url: String,
        message: String,
    },
    OpenReleasePage {
        url: String,
        message: String,
    },
    Error {
        url: String,
        message: String,
    },
}

pub struct Updater {
    pub status: UpdateStatus,
    rx: Option<mpsc::Receiver<UpdateEvent>>,
}

impl Updater {
    pub fn new() -> Self {
        Self { status: UpdateStatus::Idle, rx: None }
    }

    /// Starts a silent, non-blocking check against GitHub Releases.
    pub fn start_check(&mut self, waker: Option<Waker>) {
        if std::env::var("FPDF_DISABLE_UPDATE_CHECK")
            .ok()
            .is_some_and(|v| v == "1" || v.eq_ignore_ascii_case("true"))
        {
            return;
        }
        if !matches!(self.status, UpdateStatus::Idle) {
            return;
        }
        self.status = UpdateStatus::Checking;
        let (tx, rx) = mpsc::channel();
        self.rx = Some(rx);
        let current = Version::current();
        let _ = std::thread::Builder::new().name("fpdf-update-check".into()).spawn(move || {
            let agent = build_agent(CHECK_TIMEOUT);
            let found = fetch_text(&agent, LATEST_RELEASE_API_URL, MAX_JSON_BYTES, true)
                .ok()
                .and_then(|body| find_newer_release_in_json(&body, &current).ok().flatten());
            let _ = tx.send(UpdateEvent::CheckDone(found));
            if let Some(w) = waker {
                w();
            }
        });
    }

    /// Starts downloading & verifying the available release on a background thread.
    pub fn start_download(&mut self, waker: Option<Waker>) -> bool {
        let release = match &self.status {
            UpdateStatus::Available(r) | UpdateStatus::Failed { release: r, .. } => r.clone(),
            _ => return false,
        };
        let target = current_target_platform();
        let Some(selected) = select_asset(&release, target) else {
            let url = if is_https_url(&release.html_url) {
                release.html_url.clone()
            } else {
                RELEASES_PAGE_URL.to_string()
            };
            let (tx, rx) = mpsc::channel();
            self.rx = Some(rx);
            let _ = tx.send(UpdateEvent::Prepared(PreparedUpdate::OpenReleasePage {
                url,
                message: format!(
                    "Aperta la pagina della release {} nel browser per il download.",
                    release.display_version()
                ),
            }));
            if let Some(w) = waker {
                w();
            }
            return true;
        };

        let expected_size = (selected.asset.size > 0).then_some(selected.asset.size);
        self.status = UpdateStatus::Downloading {
            release: release.clone(),
            downloaded: 0,
            total: expected_size,
        };

        let (tx, rx) = mpsc::channel();
        self.rx = Some(rx);
        let _ = std::thread::Builder::new().name("fpdf-update-download".into()).spawn(move || {
            let wake = || {
                if let Some(w) = &waker {
                    w();
                }
            };
            let work_dir = updates_work_dir(&release.tag);
            let artifact_path = work_dir.join(&selected.asset.name);
            let agent = build_agent(DOWNLOAD_TIMEOUT);

            // 1. Require and download expected checksum from SHA256SUMS.txt before downloading the binary.
            let sums_asset = match require_checksums_asset(&release) {
                Ok(a) => a,
                Err(e) => {
                    let _ = tx.send(UpdateEvent::Error(e));
                    wake();
                    return;
                }
            };
            let expected_sha256 = match fetch_text(&agent, &sums_asset.download_url, MAX_CHECKSUMS_BYTES, false) {
                Ok(sums_text) => match lookup_sha256(&sums_text, &selected.asset.name) {
                    Some(digest) => digest,
                    None => {
                        let _ = tx.send(UpdateEvent::Error(format!(
                            "Checksum SHA-256 non trovato in SHA256SUMS.txt per {}.",
                            selected.asset.name
                        )));
                        wake();
                        return;
                    }
                },
                Err(e) => {
                    let _ = tx.send(UpdateEvent::Error(format!(
                        "Impossibile scaricare SHA256SUMS.txt: {e}"
                    )));
                    wake();
                    return;
                }
            };

            // 2. Download the platform asset while streaming its SHA-256 hash.
            let computed_sha256 = match download_asset_with_sha256(
                &agent,
                &selected.asset.download_url,
                &artifact_path,
                expected_size,
                |downloaded, total| {
                    let _ = tx.send(UpdateEvent::DownloadProgress { downloaded, total });
                    wake();
                },
            ) {
                Ok(h) => h,
                Err(e) => {
                    let _ = fs::remove_dir_all(&work_dir);
                    let _ = tx.send(UpdateEvent::Error(e));
                    wake();
                    return;
                }
            };

            // 3. Always verify SHA-256 digest before installing or exposing the archive.
            let _ = tx.send(UpdateEvent::Verifying);
            wake();
            if let Err(e) = verify_sha256_digest(&computed_sha256, &expected_sha256) {
                let _ = fs::remove_dir_all(&work_dir);
                let _ = tx.send(UpdateEvent::Error(e));
                wake();
                return;
            }

            let prepared = if can_auto_install_on_this_platform(selected.kind) {
                PreparedUpdate::AutoInstall {
                    work_dir,
                    artifact: artifact_path,
                    kind: selected.kind,
                }
            } else {
                PreparedUpdate::ManualArchive {
                    path: artifact_path,
                    message: format!(
                        "Aggiornamento {} scaricato e verificato. Apri l\u{2019}archivio per completare l\u{2019}installazione.",
                        release.display_version()
                    ),
                }
            };

            let _ = tx.send(UpdateEvent::Prepared(prepared));
            wake();
        });
        true
    }

    pub fn release(&self) -> Option<&ReleaseInfo> {
        match &self.status {
            UpdateStatus::Available(r)
            | UpdateStatus::Downloading { release: r, .. }
            | UpdateStatus::Verifying(r)
            | UpdateStatus::ReadyToApply { release: r, .. }
            | UpdateStatus::Installing(r)
            | UpdateStatus::Failed { release: r, .. } => Some(r),
            UpdateStatus::Idle | UpdateStatus::Checking => None,
        }
    }

    /// Drains background update events and advances state.
    pub fn poll(&mut self) -> PollOutcome {
        let Some(rx) = self.rx.as_ref() else {
            return PollOutcome::None;
        };
        let mut events = Vec::new();
        let mut disconnected = false;
        loop {
            match rx.try_recv() {
                Ok(ev) => events.push(ev),
                Err(mpsc::TryRecvError::Empty) => break,
                Err(mpsc::TryRecvError::Disconnected) => {
                    disconnected = true;
                    break;
                }
            }
        }
        if disconnected {
            self.rx = None;
        }
        if events.is_empty() {
            return PollOutcome::None;
        }

        let mut outcome = PollOutcome::Changed;
        for ev in events {
            match ev {
                UpdateEvent::CheckDone(found) => {
                    self.rx = None;
                    self.status = match found {
                        Some(rel) => UpdateStatus::Available(rel),
                        None => UpdateStatus::Idle,
                    };
                }
                UpdateEvent::DownloadProgress { downloaded, total } => {
                    if let UpdateStatus::Downloading { release, .. } = &self.status {
                        self.status = UpdateStatus::Downloading {
                            release: release.clone(),
                            downloaded,
                            total,
                        };
                    }
                }
                UpdateEvent::Verifying => {
                    if let Some(release) = self.release().cloned() {
                        self.status = UpdateStatus::Verifying(release);
                    }
                }
                UpdateEvent::Prepared(prepared) => {
                    self.rx = None;
                    let Some(release) = self.release().cloned() else {
                        continue;
                    };
                    match prepared {
                        PreparedUpdate::AutoInstall { .. } => {
                            self.status = UpdateStatus::ReadyToApply {
                                release: release.clone(),
                                prepared,
                            };
                            outcome = PollOutcome::ApplyReady { release };
                        }
                        PreparedUpdate::ManualArchive { path, message } => {
                            let url = release.html_url.clone();
                            self.status = UpdateStatus::Available(release);
                            outcome = PollOutcome::ManualArchive { path, url, message };
                        }
                        PreparedUpdate::OpenReleasePage { url, message } => {
                            self.status = UpdateStatus::Available(release);
                            outcome = PollOutcome::OpenReleasePage { url, message };
                        }
                    }
                }
                UpdateEvent::Error(err) => {
                    self.rx = None;
                    if let Some(release) = self.release().cloned() {
                        let url = release.html_url.clone();
                        self.status = UpdateStatus::Failed { release, error: err.clone() };
                        outcome = PollOutcome::Error { url, message: err };
                    } else {
                        self.status = UpdateStatus::Idle;
                    }
                }
            }
        }
        outcome
    }

    /// Demo release for deterministic UI snapshots (`--snap --scene ...`).
    pub fn set_demo_available(&mut self) {
        self.rx = None;
        self.status = UpdateStatus::Available(demo_release());
    }

    /// Demo downloading state for deterministic UI snapshots.
    pub fn set_demo_downloading(&mut self, downloaded: u64, total: u64) {
        self.rx = None;
        self.status = UpdateStatus::Downloading {
            release: demo_release(),
            downloaded,
            total: Some(total),
        };
    }
}

fn demo_release() -> ReleaseInfo {
    ReleaseInfo {
        tag: "v0.2.0".into(),
        version: Version::parse("0.2.0").unwrap(),
        html_url: "https://github.com/Luca-Lucidera/fast-pdf/releases/tag/v0.2.0".into(),
        draft: false,
        prerelease: false,
        assets: vec![
            ReleaseAsset {
                name: "fpdf-v0.2.0-windows-x64-setup.exe".into(),
                download_url: "https://github.com/Luca-Lucidera/fast-pdf/releases/download/v0.2.0/fpdf-v0.2.0-windows-x64-setup.exe".into(),
                size: 8_400_000,
            },
            ReleaseAsset {
                name: "fpdf-v0.2.0-windows-x64.zip".into(),
                download_url: "https://github.com/Luca-Lucidera/fast-pdf/releases/download/v0.2.0/fpdf-v0.2.0-windows-x64.zip".into(),
                size: 7_200_000,
            },
        ],
    }
}

// ============================================================================
// Unit Tests
// ============================================================================

#[cfg(test)]
mod tests {
    use super::*;

    fn sample_release(tag: &str, draft: bool, prerelease: bool) -> ReleaseInfo {
        ReleaseInfo {
            tag: tag.into(),
            version: Version::parse(tag).unwrap(),
            html_url: format!("https://github.com/Luca-Lucidera/fast-pdf/releases/tag/{tag}"),
            draft,
            prerelease,
            assets: vec![
                ReleaseAsset {
                    name: format!("fpdf-{tag}-windows-x64-setup.exe"),
                    download_url: format!("https://example.com/fpdf-{tag}-windows-x64-setup.exe"),
                    size: 9_000_000,
                },
                ReleaseAsset {
                    name: format!("fpdf-{tag}-windows-x64.zip"),
                    download_url: format!("https://example.com/fpdf-{tag}-windows-x64.zip"),
                    size: 8_000_000,
                },
                ReleaseAsset {
                    name: format!("fpdf-{tag}-macos-arm64.zip"),
                    download_url: format!("https://example.com/fpdf-{tag}-macos-arm64.zip"),
                    size: 8_500_000,
                },
                ReleaseAsset {
                    name: format!("fpdf-{tag}-linux-x64.tar.gz"),
                    download_url: format!("https://example.com/fpdf-{tag}-linux-x64.tar.gz"),
                    size: 7_500_000,
                },
                ReleaseAsset {
                    name: "SHA256SUMS.txt".into(),
                    download_url: "https://example.com/SHA256SUMS.txt".into(),
                    size: 512,
                },
            ],
        }
    }

    #[test]
    fn semver_parsing_and_precedence() {
        assert_eq!(Version::parse("v0.1.0"), Version::parse("0.1.0"));
        assert_eq!(Version::parse("V1.2.3+build.99"), Version::parse("1.2.3"));
        assert!(Version::parse("0.1.1").unwrap() > Version::parse("0.1.0").unwrap());
        assert!(Version::parse("0.2.0").unwrap() > Version::parse("0.1.9").unwrap());
        assert!(Version::parse("1.0.0").unwrap() > Version::parse("0.99.99").unwrap());

        // Stable beats prerelease; prerelease numeric vs lexical ordering per SemVer 2.0.0
        assert!(Version::parse("1.0.0").unwrap() > Version::parse("1.0.0-rc.1").unwrap());
        assert!(Version::parse("1.0.0-rc.10").unwrap() > Version::parse("1.0.0-rc.2").unwrap());
        assert!(Version::parse("1.0.0-alpha.beta").unwrap() > Version::parse("1.0.0-alpha.1").unwrap());
        assert!(Version::parse("1.0.0-beta").unwrap() > Version::parse("1.0.0-alpha.1").unwrap());
        assert!(Version::parse("1.0.0-alpha.1").unwrap().is_prerelease());
        assert!(!Version::parse("1.0.0").unwrap().is_prerelease());

        // Invalid tags are rejected cleanly
        assert_eq!(Version::parse(""), None);
        assert_eq!(Version::parse("v1.2"), None);
        assert_eq!(Version::parse("v1.2.3.4"), None);
        assert_eq!(Version::parse("v01.2.3"), None);
        assert_eq!(Version::parse("v1.2.3-"), None);
        assert_eq!(Version::parse("v1.2.3+"), None);
    }

    #[test]
    fn github_json_filters_drafts_prereleases_and_older_versions() {
        let current = Version::parse("0.1.0").unwrap();

        let single_newer = r#"{
            "tag_name": "v0.2.0",
            "name": "FPDF v0.2.0",
            "html_url": "https://github.com/Luca-Lucidera/fast-pdf/releases/tag/v0.2.0",
            "draft": false,
            "prerelease": false,
            "assets": [
                {
                    "name": "fpdf-v0.2.0-windows-x64-setup.exe",
                    "browser_download_url": "https://github.com/Luca-Lucidera/fast-pdf/releases/download/v0.2.0/fpdf-v0.2.0-windows-x64-setup.exe",
                    "size": 1234567
                },
                {
                    "name": "insecure.exe",
                    "browser_download_url": "http://example.com/insecure.exe",
                    "size": 100
                }
            ]
        }"#;
        let rel = find_newer_release_in_json(single_newer, &current).unwrap().unwrap();
        assert_eq!(rel.tag, "v0.2.0");
        assert_eq!(rel.version, Version::parse("0.2.0").unwrap());
        assert_eq!(rel.assets.len(), 1, "non-HTTPS assets must be discarded");

        // Same version -> no update
        let same = find_newer_release_in_json(single_newer, &Version::parse("0.2.0").unwrap()).unwrap();
        assert!(same.is_none());

        // Array with draft, prerelease, semver-prerelease tag, and stable release -> picks highest stable
        let list = r#"[
            { "tag_name": "v9.0.0", "draft": true, "prerelease": false, "assets": [] },
            { "tag_name": "v8.0.0", "draft": false, "prerelease": true, "assets": [] },
            { "tag_name": "v7.0.0-beta.1", "draft": false, "prerelease": false, "assets": [] },
            { "tag_name": "v0.1.5", "draft": false, "prerelease": false, "assets": [] },
            { "tag_name": "v0.2.1", "draft": false, "prerelease": false, "assets": [] }
        ]"#;
        let picked = find_newer_release_in_json(list, &current).unwrap().unwrap();
        assert_eq!(picked.tag, "v0.2.1");
    }

    #[test]
    fn selects_correct_asset_for_every_platform_and_windows_install_mode() {
        let rel = sample_release("v0.2.0", false, false);

        let win_setup = select_asset(&rel, TargetPlatform::WindowsX64(WindowsInstallKind::Installer)).unwrap();
        assert_eq!(win_setup.kind, SelectedAssetKind::WindowsInstaller);
        assert_eq!(win_setup.asset.name, "fpdf-v0.2.0-windows-x64-setup.exe");

        let win_zip = select_asset(&rel, TargetPlatform::WindowsX64(WindowsInstallKind::Portable)).unwrap();
        assert_eq!(win_zip.kind, SelectedAssetKind::WindowsPortableZip);
        assert_eq!(win_zip.asset.name, "fpdf-v0.2.0-windows-x64.zip");

        let mac = select_asset(&rel, TargetPlatform::MacosArm64).unwrap();
        assert_eq!(mac.kind, SelectedAssetKind::MacosAppZip);
        assert_eq!(mac.asset.name, "fpdf-v0.2.0-macos-arm64.zip");

        let linux = select_asset(&rel, TargetPlatform::LinuxX64).unwrap();
        assert_eq!(linux.kind, SelectedAssetKind::LinuxTarGz);
        assert_eq!(linux.asset.name, "fpdf-v0.2.0-linux-x64.tar.gz");

        assert!(select_asset(&rel, TargetPlatform::Other).is_none());
        assert_eq!(require_checksums_asset(&rel).unwrap().name, "SHA256SUMS.txt");

        let mut without_sums = rel.clone();
        without_sums.assets.retain(|a| !a.name.eq_ignore_ascii_case("SHA256SUMS.txt"));
        assert!(require_checksums_asset(&without_sums).is_err());

        // Fallback when only portable zip is present on Windows installer mode
        let mut portable_only = rel.clone();
        portable_only.assets.retain(|a| !a.name.ends_with("-setup.exe"));
        let fallback = select_asset(&portable_only, TargetPlatform::WindowsX64(WindowsInstallKind::Installer)).unwrap();
        assert_eq!(fallback.kind, SelectedAssetKind::WindowsPortableZip);
    }

    #[test]
    fn detects_windows_installer_vs_portable_from_sibling_uninstaller() {
        let base = std::env::temp_dir().join(format!("fpdf-updater-detect-{}", std::process::id()));
        let inst_dir = base.join("installed");
        let port_dir = base.join("portable");
        let _ = fs::remove_dir_all(&base);
        fs::create_dir_all(&inst_dir).unwrap();
        fs::create_dir_all(&port_dir).unwrap();

        let inst_exe = inst_dir.join("fpdf.exe");
        fs::write(&inst_exe, b"exe").unwrap();
        fs::write(inst_dir.join("unins000.exe"), b"unins").unwrap();

        let port_exe = port_dir.join("fpdf.exe");
        fs::write(&port_exe, b"exe").unwrap();

        assert_eq!(detect_windows_install_kind(&inst_exe), WindowsInstallKind::Installer);
        assert_eq!(detect_windows_install_kind(&port_exe), WindowsInstallKind::Portable);

        let _ = fs::remove_dir_all(&base);
    }

    #[test]
    fn parses_sha256sums_and_verifies_payload() {
        let payload = b"FPDF binary release payload 1234567890";
        let mut h = Sha256::new();
        h.update(&payload[..10]);
        h.update(&payload[10..]);
        let digest = format_hex_lower(&h.finalize());

        let sums = format!(
            "# generated by sha256sum\n\
             {digest}  fpdf-v0.2.0-windows-x64-setup.exe\n\
             ABCDEF0123456789ABCDEF0123456789ABCDEF0123456789ABCDEF0123456789 *./fpdf-v0.2.0-windows-x64.zip\n\
             not-a-valid-hash  ignored.bin\n"
        );

        let expected = lookup_sha256(&sums, "fpdf-v0.2.0-windows-x64-setup.exe").unwrap();
        assert_eq!(expected, digest);
        assert!(verify_sha256_bytes(payload, &expected).is_ok());

        let zip_hash = lookup_sha256(&sums, "fpdf-v0.2.0-windows-x64.zip").unwrap();
        assert_eq!(zip_hash, "abcdef0123456789abcdef0123456789abcdef0123456789abcdef0123456789");
        assert!(verify_sha256_bytes(payload, &zip_hash).is_err());
        assert!(lookup_sha256(&sums, "missing.tar.gz").is_none());
    }

    /// Builds a minimal ZIP archive in memory (method 0 = Store, method 8 = raw DEFLATE) for tests.
    fn make_test_zip(entries: &[(&str, &[u8], u16)]) -> Vec<u8> {
        let mut zip = Vec::new();
        let mut cd = Vec::new();
        for &(name, data, method) in entries {
            let offset = zip.len() as u32;
            let crc = crc32(data);
            let uncomp_sz = data.len() as u32;
            let payload: Vec<u8> = match method {
                0 => data.to_vec(),
                8 => {
                    let z = crate::pdf::inflate::zlib_compress(data);
                    z[2..z.len() - 4].to_vec()
                }
                _ => unreachable!(),
            };
            let comp_sz = payload.len() as u32;
            let nlen = name.len() as u16;
            // Local file header
            zip.extend_from_slice(&[0x50, 0x4B, 0x03, 0x04]);
            zip.extend_from_slice(&20u16.to_le_bytes()); // version
            zip.extend_from_slice(&0u16.to_le_bytes()); // flags
            zip.extend_from_slice(&method.to_le_bytes());
            zip.extend_from_slice(&0u16.to_le_bytes()); // mod time
            zip.extend_from_slice(&0u16.to_le_bytes()); // mod date
            zip.extend_from_slice(&crc.to_le_bytes());
            zip.extend_from_slice(&comp_sz.to_le_bytes());
            zip.extend_from_slice(&uncomp_sz.to_le_bytes());
            zip.extend_from_slice(&nlen.to_le_bytes());
            zip.extend_from_slice(&0u16.to_le_bytes()); // extra len
            zip.extend_from_slice(name.as_bytes());
            zip.extend_from_slice(&payload);

            // Central directory header
            cd.extend_from_slice(&[0x50, 0x4B, 0x01, 0x02]);
            cd.extend_from_slice(&20u16.to_le_bytes());
            cd.extend_from_slice(&20u16.to_le_bytes());
            cd.extend_from_slice(&0u16.to_le_bytes());
            cd.extend_from_slice(&method.to_le_bytes());
            cd.extend_from_slice(&0u16.to_le_bytes());
            cd.extend_from_slice(&0u16.to_le_bytes());
            cd.extend_from_slice(&crc.to_le_bytes());
            cd.extend_from_slice(&comp_sz.to_le_bytes());
            cd.extend_from_slice(&uncomp_sz.to_le_bytes());
            cd.extend_from_slice(&nlen.to_le_bytes());
            cd.extend_from_slice(&0u16.to_le_bytes());
            cd.extend_from_slice(&0u16.to_le_bytes());
            cd.extend_from_slice(&0u16.to_le_bytes());
            cd.extend_from_slice(&0u16.to_le_bytes());
            cd.extend_from_slice(&0u32.to_le_bytes());
            cd.extend_from_slice(&offset.to_le_bytes());
            cd.extend_from_slice(name.as_bytes());
        }
        let cd_offset = zip.len() as u32;
        let cd_size = cd.len() as u32;
        zip.extend_from_slice(&cd);
        // EOCD
        zip.extend_from_slice(&[0x50, 0x4B, 0x05, 0x06]);
        zip.extend_from_slice(&0u16.to_le_bytes());
        zip.extend_from_slice(&0u16.to_le_bytes());
        zip.extend_from_slice(&(entries.len() as u16).to_le_bytes());
        zip.extend_from_slice(&(entries.len() as u16).to_le_bytes());
        zip.extend_from_slice(&cd_size.to_le_bytes());
        zip.extend_from_slice(&cd_offset.to_le_bytes());
        zip.extend_from_slice(&0u16.to_le_bytes());
        zip
    }

    #[test]
    fn extracts_portable_zip_stored_and_deflated_and_rejects_path_traversal() {
        let out = std::env::temp_dir().join(format!("fpdf-updater-zip-{}", std::process::id()));
        let _ = fs::remove_dir_all(&out);

        let repeated = b"MZ-fake-fpdf-binary-payload-".repeat(120);
        let good_zip = make_test_zip(&[
            ("fpdf.exe", &repeated, 8),
            ("README.md", b"hello portable", 0),
        ]);
        let files = extract_zip_archive(&good_zip, &out).unwrap();
        assert_eq!(files.len(), 2);
        assert_eq!(fs::read(out.join("fpdf.exe")).unwrap(), repeated);
        assert_eq!(fs::read(out.join("README.md")).unwrap(), b"hello portable");

        let evil_zip = make_test_zip(&[("../escape.exe", b"bad", 0)]);
        assert!(extract_zip_archive(&evil_zip, &out).is_err());

        let _ = fs::remove_dir_all(&out);
    }
}
