//! Raw Win32 FFI (no external crates): process memory counters, native Open / Save File dialogs,
//! local calendar date, Monitor #1 (`DISPLAY1`) work-area query, and Windows SDK
//! `dxcompiler.dll` discovery.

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
    }

    #[link(name = "comdlg32")]
    extern "system" {
        fn GetOpenFileNameW(ofn: *mut OpenFileNameW) -> i32;
        fn GetSaveFileNameW(ofn: *mut OpenFileNameW) -> i32;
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
    pub fn save_file_dialog(initial_dir: Option<&str>, default_name: &str) -> Option<String> {
        let wide = |s: &str| -> Vec<u16> { s.encode_utf16().chain(std::iter::once(0)).collect() };
        let filter: Vec<u16> = "PDF (*.pdf)\0*.pdf\0Tutti i file (*.*)\0*.*\0\0".encode_utf16().collect();
        let title = wide("Salva PDF firmato");
        let ext = wide("pdf");
        let dir = initial_dir.map(wide);
        let mut file = vec![0u16; 4096];
        // Characters that are not valid in a file name would make the dialog refuse to open.
        let valid = |c: &char| !matches!(c, '<' | '>' | ':' | '"' | '/' | '\\' | '|' | '?' | '*') && !c.is_control();
        let name: Vec<u16> = default_name.chars().filter(valid).collect::<String>().encode_utf16().collect();
        let n = name.len().min(file.len() - 1);
        file[..n].copy_from_slice(&name[..n]);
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

#[cfg(windows)]
pub use win::{display1_work_area, local_date, memory, open_file_dialog, save_file_dialog};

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
pub fn save_file_dialog(_initial_dir: Option<&str>, _default_name: &str) -> Option<String> {
    None
}

#[cfg(not(windows))]
pub fn local_date() -> Option<(i32, u32, u32)> {
    None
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
