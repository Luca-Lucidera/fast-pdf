//! Raw Win32 FFI (no external crates): process memory counters, native Open / Save File
//! dialogs, local calendar date, the system CSPRNG (`BCryptGenRandom`), Monitor #1 (`DISPLAY1`)
//! work-area query, and Windows SDK `dxcompiler.dll` discovery.

use std::path::{Path, PathBuf};

#[cfg(windows)]
mod win {
    use std::ffi::c_void;

    #[repr(C)]
    #[allow(non_snake_case)]
    struct ProcessMemoryCounters {
        cb: u32,
        PageFaultCount: u32,
        PeakWorkingSetSize: usize,
        WorkingSetSize: usize,
        QuotaPeakPagedPoolUsage: usize,
        QuotaPagedPoolUsage: usize,
        QuotaPeakNonPagedPoolUsage: usize,
        QuotaNonPagedPoolUsage: usize,
        PagefileUsage: usize,
        PeakPagefileUsage: usize,
    }

    #[repr(C)]
    #[allow(non_snake_case)]
    struct OpenFileNameW {
        lStructSize: u32,
        hwndOwner: isize,
        hInstance: isize,
        lpstrFilter: *const u16,
        lpstrCustomFilter: *mut u16,
        nMaxCustFilter: u32,
        nFilterIndex: u32,
        lpstrFile: *mut u16,
        nMaxFile: u32,
        lpstrFileTitle: *mut u16,
        nMaxFileTitle: u32,
        lpstrInitialDir: *const u16,
        lpstrTitle: *const u16,
        Flags: u32,
        nFileOffset: u16,
        nFileExtension: u16,
        lpstrDefExt: *const u16,
        lCustData: isize,
        lpfnHook: usize,
        lpTemplateName: *const u16,
        pvReserved: *mut c_void,
        dwReserved: u32,
        FlagsEx: u32,
    }

    #[repr(C)]
    #[derive(Clone, Copy)]
    struct Rect {
        left: i32,
        top: i32,
        right: i32,
        bottom: i32,
    }

    #[repr(C)]
    struct MonitorInfoExW {
        cb_size: u32,
        rc_monitor: Rect,
        rc_work: Rect,
        dw_flags: u32,
        sz_device: [u16; 32],
    }

    #[repr(C)]
    #[allow(non_snake_case)]
    struct SystemTime {
        wYear: u16,
        wMonth: u16,
        wDayOfWeek: u16,
        wDay: u16,
        wHour: u16,
        wMinute: u16,
        wSecond: u16,
        wMilliseconds: u16,
    }

    #[link(name = "kernel32")]
    extern "system" {
        fn GetCurrentProcess() -> isize;
        fn K32GetProcessMemoryInfo(process: isize, counters: *mut ProcessMemoryCounters, cb: u32) -> i32;
        fn GetLocalTime(time: *mut SystemTime);
        fn GetStringTypeW(info_type: u32, src: *const u16, src_len: i32, char_type: *mut u16) -> i32;
    }

    #[link(name = "comdlg32")]
    extern "system" {
        fn GetOpenFileNameW(ofn: *mut OpenFileNameW) -> i32;
        fn GetSaveFileNameW(ofn: *mut OpenFileNameW) -> i32;
    }

    #[link(name = "bcrypt")]
    extern "system" {
        fn BCryptGenRandom(algorithm: *mut c_void, buffer: *mut u8, len: u32, flags: u32) -> i32;
    }

    #[link(name = "normaliz")]
    extern "system" {
        fn NormalizeString(norm_form: i32, src: *const u16, src_len: i32, dst: *mut u16, dst_len: i32) -> i32;
    }

    /// Full Unicode NFKC normalization via Windows `Normaliz.dll` (`NormalizationKC = 5`).
    pub fn nfkc(s: &str) -> Option<String> {
        const NORMALIZATION_KC: i32 = 5;
        if s.is_empty() {
            return Some(String::new());
        }
        let wide: Vec<u16> = s.encode_utf16().collect();
        let src_len = i32::try_from(wide.len()).ok()?;
        // SAFETY: `wide` is live for the duration of the call; null dst with len 0 queries required size.
        let est = unsafe { NormalizeString(NORMALIZATION_KC, wide.as_ptr(), src_len, std::ptr::null_mut(), 0) };
        if est <= 0 {
            return None;
        }
        let mut cap = est as usize + 8;
        for _ in 0..4 {
            let mut buf = vec![0u16; cap];
            // SAFETY: `buf` is live and writable for `cap` u16 elements.
            let n = unsafe { NormalizeString(NORMALIZATION_KC, wide.as_ptr(), src_len, buf.as_mut_ptr(), cap as i32) };
            if n > 0 {
                return String::from_utf16(&buf[..n as usize]).ok();
            }
            cap = cap.saturating_mul(2).max((-n).max(1) as usize + 16);
        }
        None
    }

    /// Unicode bidi directionality category for RFC 3454 §6 / RFC 4013 SASLprep (`L`, `R`/`AL`,
    /// or neutral/other), using Windows `GetStringTypeW(CT_CTYPE2)` for the BMP plus astral RTL blocks.
    pub fn bidi_class(c: char) -> super::BidiClass {
        const CT_CTYPE2: u32 = 2;
        const C2_LEFTTORIGHT: u16 = 0x0001;
        const C2_RIGHTTOLEFT: u16 = 0x0002;
        let u = c as u32;
        if u > 0xFFFF {
            return match u {
                0x10800..=0x10FFF | 0x1E800..=0x1EFFF => super::BidiClass::RandAL,
                0x10000..=0x1FFFF => super::BidiClass::L,
                _ => super::BidiClass::Other,
            };
        }
        let code = u as u16;
        let mut out = 0u16;
        // SAFETY: `code` and `out` are valid single-element buffers for the synchronous call.
        let ok = unsafe { GetStringTypeW(CT_CTYPE2, &code, 1, &mut out) };
        if ok == 0 {
            return super::BidiClass::Other;
        }
        match out {
            C2_RIGHTTOLEFT => super::BidiClass::RandAL,
            C2_LEFTTORIGHT => super::BidiClass::L,
            _ => super::BidiClass::Other,
        }
    }

    /// Fills `buf` from the system-preferred CSPRNG. Returns false if the call failed.
    pub fn os_random(buf: &mut [u8]) -> bool {
        const BCRYPT_USE_SYSTEM_PREFERRED_RNG: u32 = 0x2;
        for chunk in buf.chunks_mut(1 << 30) {
            // SAFETY: the pointer and length describe a live, writable buffer; a null algorithm
            // handle is what BCRYPT_USE_SYSTEM_PREFERRED_RNG requires.
            let status = unsafe { BCryptGenRandom(std::ptr::null_mut(), chunk.as_mut_ptr(), chunk.len() as u32, BCRYPT_USE_SYSTEM_PREFERRED_RNG) };
            if status < 0 {
                return false;
            }
        }
        true
    }

    #[link(name = "user32")]
    extern "system" {
        fn EnumDisplayMonitors(
            hdc: *mut c_void,
            lprc_clip: *const Rect,
            lpfn_enum: unsafe extern "system" fn(*mut c_void, *mut c_void, *mut Rect, isize) -> i32,
            dw_data: isize,
        ) -> i32;
        fn GetMonitorInfoW(hmonitor: *mut c_void, lpmi: *mut MonitorInfoExW) -> i32;
    }

    unsafe extern "system" fn enum_mon_cb(
        hmon: *mut c_void,
        _hdc: *mut c_void,
        _rc: *mut Rect,
        data: isize,
    ) -> i32 {
        let out = &mut *(data as *mut Option<Rect>);
        let mut info = MonitorInfoExW {
            cb_size: std::mem::size_of::<MonitorInfoExW>() as u32,
            rc_monitor: Rect { left: 0, top: 0, right: 0, bottom: 0 },
            rc_work: Rect { left: 0, top: 0, right: 0, bottom: 0 },
            dw_flags: 0,
            sz_device: [0u16; 32],
        };
        if GetMonitorInfoW(hmon, &mut info) != 0 {
            let len = info.sz_device.iter().position(|&c| c == 0).unwrap_or(info.sz_device.len());
            let name = String::from_utf16_lossy(&info.sz_device[..len]);
            if name.ends_with("DISPLAY1") {
                *out = Some(info.rc_work);
                return 0;
            }
        }
        1
    }

    /// Returns `(left, top, width, height)` physical pixel working area of Windows `DISPLAY1` (Monitor #1).
    pub fn display1_work_area() -> Option<(i32, i32, i32, i32)> {
        let mut found: Option<Rect> = None;
        // SAFETY: `found` lives for the synchronous duration of `EnumDisplayMonitors`.
        unsafe {
            EnumDisplayMonitors(
                std::ptr::null_mut(),
                std::ptr::null(),
                enum_mon_cb,
                (&mut found as *mut Option<Rect>) as isize,
            );
        }
        found.map(|r| (r.left, r.top, r.right - r.left, r.bottom - r.top))
    }

    pub fn memory() -> (usize, usize) {
        // SAFETY: plain out-parameter call on the current process pseudo handle.
        unsafe {
            let mut c: ProcessMemoryCounters = std::mem::zeroed();
            c.cb = std::mem::size_of::<ProcessMemoryCounters>() as u32;
            if K32GetProcessMemoryInfo(GetCurrentProcess(), &mut c, c.cb) != 0 {
                (c.WorkingSetSize, c.PeakWorkingSetSize)
            } else {
                (0, 0)
            }
        }
    }

    pub fn open_file_dialog(initial_dir: Option<&str>) -> Option<String> {
        let wide = |s: &str| -> Vec<u16> { s.encode_utf16().chain(std::iter::once(0)).collect() };
        let filter: Vec<u16> = "PDF (*.pdf)\0*.pdf\0Tutti i file (*.*)\0*.*\0\0".encode_utf16().collect();
        let title = wide("Apri PDF");
        let dir = initial_dir.map(wide);
        let mut file = vec![0u16; 4096];
        // SAFETY: all pointers reference live, NUL-terminated buffers for the duration of the call.
        unsafe {
            let mut ofn: OpenFileNameW = std::mem::zeroed();
            ofn.lStructSize = std::mem::size_of::<OpenFileNameW>() as u32;
            ofn.lpstrFilter = filter.as_ptr();
            ofn.nFilterIndex = 1;
            ofn.lpstrFile = file.as_mut_ptr();
            ofn.nMaxFile = file.len() as u32;
            ofn.lpstrTitle = title.as_ptr();
            if let Some(d) = &dir {
                ofn.lpstrInitialDir = d.as_ptr();
            }
            // OFN_EXPLORER | OFN_FILEMUSTEXIST | OFN_PATHMUSTEXIST | OFN_NOCHANGEDIR | OFN_HIDEREADONLY
            ofn.Flags = 0x0008_0000 | 0x0000_1000 | 0x0000_0800 | 0x0000_0008 | 0x0000_0004;
            if GetOpenFileNameW(&mut ofn) == 0 {
                return None;
            }
        }
        let len = file.iter().position(|c| *c == 0).unwrap_or(0);
        if len == 0 {
            None
        } else {
            Some(String::from_utf16_lossy(&file[..len]))
        }
    }

    /// Native "Save As" dialog for a PDF. `default_name` pre-fills the file name; the `.pdf`
    /// extension is appended when the user leaves it out, and overwriting asks for confirmation.
    pub fn save_file_dialog(initial_dir: Option<&str>, default_name: Option<&str>, title: &str) -> Option<String> {
        let wide = |s: &str| -> Vec<u16> { s.encode_utf16().chain(std::iter::once(0)).collect() };
        let filter: Vec<u16> = "PDF (*.pdf)\0*.pdf\0Tutti i file (*.*)\0*.*\0\0".encode_utf16().collect();
        let title = wide(title);
        let ext = wide("pdf");
        let dir = initial_dir.map(wide);
        let mut file = vec![0u16; 4096];
        if let Some(default_name) = default_name {
            // Characters that are not valid in a file name would make the dialog refuse to open.
            let valid = |c: &char| !matches!(c, '<' | '>' | ':' | '"' | '/' | '\\' | '|' | '?' | '*') && !c.is_control();
            let name: Vec<u16> = default_name.chars().filter(valid).collect::<String>().encode_utf16().collect();
            let n = name.len().min(file.len() - 1);
            file[..n].copy_from_slice(&name[..n]);
        }
        // SAFETY: all pointers reference live, NUL-terminated buffers for the duration of the call.
        unsafe {
            let mut ofn: OpenFileNameW = std::mem::zeroed();
            ofn.lStructSize = std::mem::size_of::<OpenFileNameW>() as u32;
            ofn.lpstrFilter = filter.as_ptr();
            ofn.nFilterIndex = 1;
            ofn.lpstrFile = file.as_mut_ptr();
            ofn.nMaxFile = file.len() as u32;
            ofn.lpstrTitle = title.as_ptr();
            ofn.lpstrDefExt = ext.as_ptr();
            if let Some(d) = &dir {
                ofn.lpstrInitialDir = d.as_ptr();
            }
            // OFN_EXPLORER | OFN_PATHMUSTEXIST | OFN_NOCHANGEDIR | OFN_HIDEREADONLY | OFN_OVERWRITEPROMPT
            ofn.Flags = 0x0008_0000 | 0x0000_0800 | 0x0000_0008 | 0x0000_0004 | 0x0000_0002;
            if GetSaveFileNameW(&mut ofn) == 0 {
                return None;
            }
        }
        let len = file.iter().position(|c| *c == 0).unwrap_or(0);
        if len == 0 {
            None
        } else {
            Some(String::from_utf16_lossy(&file[..len]))
        }
    }

    /// Local calendar date `(year, month, day)`.
    pub fn local_date() -> Option<(i32, u32, u32)> {
        // SAFETY: plain out-parameter call.
        let t = unsafe {
            let mut t: SystemTime = std::mem::zeroed();
            GetLocalTime(&mut t);
            t
        };
        (t.wYear >= 1601 && (1..=12).contains(&t.wMonth) && (1..=31).contains(&t.wDay)).then_some((t.wYear as i32, t.wMonth as u32, t.wDay as u32))
    }
}

#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum BidiClass {
    L,
    RandAL,
    Other,
}

#[cfg(windows)]
pub use win::{bidi_class, display1_work_area, local_date, memory, nfkc, open_file_dialog, save_file_dialog};

#[cfg(windows)]
use win::os_random;

#[cfg(not(windows))]
fn os_random(buf: &mut [u8]) -> bool {
    use std::io::Read;
    std::fs::File::open("/dev/urandom").and_then(|mut f| f.read_exact(buf)).is_ok()
}

/// Fills `buf` with cryptographically secure random bytes: Win32 `BCryptGenRandom` with the
/// system-preferred RNG (`/dev/urandom` elsewhere).
pub fn random_bytes(buf: &mut [u8]) {
    if os_random(buf) {
        return;
    }
    // Last resort when the OS source is unavailable: `RandomState` keys are seeded from OS
    // entropy by the standard library, mixed here with the clock and a counter.
    use std::hash::{BuildHasher, Hasher};
    let nanos = std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).map(|d| d.as_nanos() as u64).unwrap_or(0);
    for (i, chunk) in buf.chunks_mut(8).enumerate() {
        let mut h = std::collections::hash_map::RandomState::new().build_hasher();
        h.write_u64(nanos);
        h.write_usize(i);
        chunk.copy_from_slice(&h.finish().to_le_bytes()[..chunk.len()]);
    }
}

#[cfg(not(windows))]
pub fn display1_work_area() -> Option<(i32, i32, i32, i32)> {
    None
}

#[cfg(not(windows))]
pub fn memory() -> (usize, usize) {
    (0, 0)
}

#[cfg(not(windows))]
pub fn open_file_dialog(_initial_dir: Option<&str>) -> Option<String> {
    None
}

#[cfg(not(windows))]
pub fn save_file_dialog(_initial_dir: Option<&str>, _default_name: Option<&str>, _title: &str) -> Option<String> {
    None
}

#[cfg(not(windows))]
pub fn local_date() -> Option<(i32, u32, u32)> {
    None
}

#[cfg(not(windows))]
pub fn nfkc(s: &str) -> Option<String> {
    Some(s.to_string())
}

#[cfg(not(windows))]
pub fn bidi_class(c: char) -> BidiClass {
    let u = c as u32;
    match u {
        0x05BE..=0x07B1 | 0xFB1D..=0xFDFF | 0xFE70..=0xFEFC | 0x10800..=0x10FFF | 0x1E800..=0x1EFFF => BidiClass::RandAL,
        0x0041..=0x005A | 0x0061..=0x007A | 0x00C0..=0x02AF => BidiClass::L,
        _ => BidiClass::Other,
    }
}

/// (working set, peak working set) in megabytes.
pub fn memory_mb() -> (f64, f64) {
    let (ws, peak) = memory();
    (ws as f64 / 1048576.0, peak as f64 / 1048576.0)
}

/// Configures Rune with the newest installed Windows SDK `dxcompiler.dll` for fast DX12 startup.
pub fn configure_fast_dxc() {
    #[cfg(windows)]
    {
        let kits = Path::new(r"C:\Program Files (x86)\Windows Kits\10\bin");
        let Ok(entries) = std::fs::read_dir(kits) else {
            return;
        };
        let mut best: Option<PathBuf> = None;
        for entry in entries.flatten() {
            let cand = entry.path().join("x64").join("dxcompiler.dll");
            if cand.is_file() {
                best = match best {
                    Some(prev) if prev > cand => Some(prev),
                    _ => Some(cand),
                };
            }
        }
        if let Some(dxc) = best {
            rune::set_dxc_path(dxc);
        }
    }
}
