//! Raw Win32 FFI (no external crates): process memory counters, native Open / Save File
//! dialogs, local calendar date, the system CSPRNG (`BCryptGenRandom`), Monitor #1 (`DISPLAY1`)
//! work-area query, and window capture for visual snapshots.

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
        fn AttachConsole(dw_process_id: u32) -> i32;
        fn GetStdHandle(n_std_handle: u32) -> isize;
    }

    /// Attaches to the parent console when a `windows_subsystem = "windows"` release build is
    /// invoked with CLI flags from a terminal, without clobbering redirected stdout/stderr pipes.
    pub fn attach_parent_console() {
        const ATTACH_PARENT_PROCESS: u32 = u32::MAX;
        const STD_OUTPUT_HANDLE: u32 = (-11i32) as u32;
        const STD_ERROR_HANDLE: u32 = (-12i32) as u32;
        const INVALID_HANDLE: isize = -1;
        // SAFETY: pure Win32 console queries; attaching is a no-op if no parent console exists.
        unsafe {
            let out = GetStdHandle(STD_OUTPUT_HANDLE);
            let err = GetStdHandle(STD_ERROR_HANDLE);
            let has_std = (out != 0 && out != INVALID_HANDLE) || (err != 0 && err != INVALID_HANDLE);
            if !has_std {
                let _ = AttachConsole(ATTACH_PARENT_PROCESS);
            }
        }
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
        fn EnumWindows(
            lpfn: unsafe extern "system" fn(isize, isize) -> i32,
            lparam: isize,
        ) -> i32;
        fn GetWindowThreadProcessId(hwnd: isize, lpdw_process_id: *mut u32) -> u32;
        fn IsWindowVisible(hwnd: isize) -> i32;
        fn GetClientRect(hwnd: isize, rect: *mut Rect) -> i32;
        fn GetWindowRect(hwnd: isize, rect: *mut Rect) -> i32;
        fn ClientToScreen(hwnd: isize, pt: *mut [i32; 2]) -> i32;
        fn GetDC(hwnd: isize) -> isize;
        fn ReleaseDC(hwnd: isize, hdc: isize) -> i32;
        fn PrintWindow(hwnd: isize, hdc: isize, flags: u32) -> i32;
    }

    #[repr(C)]
    #[allow(non_snake_case)]
    struct BitmapInfoHeader {
        biSize: u32,
        biWidth: i32,
        biHeight: i32,
        biPlanes: u16,
        biBitCount: u16,
        biCompression: u32,
        biSizeImage: u32,
        biXPelsPerMeter: i32,
        biYPelsPerMeter: i32,
        biClrUsed: u32,
        biClrImportant: u32,
    }

    #[repr(C)]
    #[allow(non_snake_case)]
    struct BitmapInfo {
        bmiHeader: BitmapInfoHeader,
        bmiColors: [u32; 3],
    }

    #[link(name = "gdi32")]
    extern "system" {
        fn CreateCompatibleDC(hdc: isize) -> isize;
        fn DeleteDC(hdc: isize) -> i32;
        fn CreateCompatibleBitmap(hdc: isize, cx: i32, cy: i32) -> isize;
        fn SelectObject(hdc: isize, h: isize) -> isize;
        fn DeleteObject(ho: isize) -> i32;
        fn GetDIBits(
            hdc: isize,
            hbm: isize,
            start: u32,
            lines: u32,
            lpv_bits: *mut c_void,
            lpbmi: *mut BitmapInfo,
            usage: u32,
        ) -> i32;
    }

    unsafe extern "system" fn enum_own_window_cb(hwnd: isize, data: isize) -> i32 {
        let out = &mut *(data as *mut (u32, isize));
        let mut pid = 0u32;
        GetWindowThreadProcessId(hwnd, &mut pid);
        if pid == out.0 && IsWindowVisible(hwnd) != 0 {
            let mut r = Rect { left: 0, top: 0, right: 0, bottom: 0 };
            if GetClientRect(hwnd, &mut r) != 0 && (r.right - r.left) > 100 && (r.bottom - r.top) > 100 {
                out.1 = hwnd;
                return 0;
            }
        }
        1
    }

    /// Captures the visible client area of this process's main window as RGBA pixels `(w, h, rgba)`.
    pub fn capture_own_window_rgba() -> Option<(usize, usize, Vec<u8>)> {
        const PW_CLIENTONLY: u32 = 0x0000_0001;
        const PW_RENDERFULLCONTENT: u32 = 0x0000_0002;
        let mut state = (std::process::id(), 0isize);
        unsafe {
            EnumWindows(enum_own_window_cb, (&mut state as *mut (u32, isize)) as isize);
        }
        let hwnd = state.1;
        if hwnd == 0 {
            return None;
        }
        unsafe {
            let mut cr = Rect { left: 0, top: 0, right: 0, bottom: 0 };
            let mut wr = Rect { left: 0, top: 0, right: 0, bottom: 0 };
            if GetClientRect(hwnd, &mut cr) == 0 || GetWindowRect(hwnd, &mut wr) == 0 {
                return None;
            }
            let cw = (cr.right - cr.left).max(0) as usize;
            let ch = (cr.bottom - cr.top).max(0) as usize;
            let ww = (wr.right - wr.left).max(0) as usize;
            let wh = (wr.bottom - wr.top).max(0) as usize;
            if cw == 0 || ch == 0 || ww == 0 || wh == 0 {
                return None;
            }
            let screen_dc = GetDC(0);
            if screen_dc == 0 {
                return None;
            }
            let mem_dc = CreateCompatibleDC(screen_dc);
            let bmp = CreateCompatibleBitmap(screen_dc, ww as i32, wh as i32);
            let old = SelectObject(mem_dc, bmp);

            // Try PW_RENDERFULLCONTENT on the full window, then crop to client area.
            let ok = PrintWindow(hwnd, mem_dc, PW_RENDERFULLCONTENT) != 0
                || PrintWindow(hwnd, mem_dc, PW_CLIENTONLY | PW_RENDERFULLCONTENT) != 0;

            let mut res = None;
            if ok {
                let mut bmi: BitmapInfo = std::mem::zeroed();
                bmi.bmiHeader.biSize = std::mem::size_of::<BitmapInfoHeader>() as u32;
                bmi.bmiHeader.biWidth = ww as i32;
                bmi.bmiHeader.biHeight = -(wh as i32); // top-down
                bmi.bmiHeader.biPlanes = 1;
                bmi.bmiHeader.biBitCount = 32;
                bmi.bmiHeader.biCompression = 0; // BI_RGB

                let mut bgra = vec![0u8; ww * wh * 4];
                if GetDIBits(mem_dc, bmp, 0, wh as u32, bgra.as_mut_ptr() as *mut c_void, &mut bmi, 0) != 0 {
                    let mut origin = [0i32, 0i32];
                    let _ = ClientToScreen(hwnd, &mut origin);
                    let ox = (origin[0] - wr.left).clamp(0, (ww.saturating_sub(cw)) as i32) as usize;
                    let oy = (origin[1] - wr.top).clamp(0, (wh.saturating_sub(ch)) as i32) as usize;
                    let mut rgba = Vec::with_capacity(cw * ch * 4);
                    for y in 0..ch {
                        let row_start = ((oy + y) * ww + ox) * 4;
                        let row = &bgra[row_start..row_start + cw * 4];
                        for px in row.chunks_exact(4) {
                            rgba.push(px[2]);
                            rgba.push(px[1]);
                            rgba.push(px[0]);
                            rgba.push(255);
                        }
                    }
                    res = Some((cw, ch, rgba));
                }
            }

            SelectObject(mem_dc, old);
            DeleteObject(bmp);
            DeleteDC(mem_dc);
            ReleaseDC(0, screen_dc);
            res
        }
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

    #[link(name = "advapi32")]
    extern "system" {
        fn RegGetValueW(
            hkey: isize,
            lp_sub_key: *const u16,
            lp_value: *const u16,
            dw_flags: u32,
            pdw_type: *mut u32,
            pv_data: *mut c_void,
            pcb_data: *mut u32,
        ) -> i32;
    }

    #[link(name = "shell32")]
    extern "system" {
        fn ShellExecuteW(
            hwnd: isize,
            lp_operation: *const u16,
            lp_file: *const u16,
            lp_parameters: *const u16,
            lp_directory: *const u16,
            n_show_cmd: i32,
        ) -> isize;
    }

    /// Reads Windows' `AppsUseLightTheme` registry preference (`Some(true)` = dark mode).
    pub fn system_prefers_dark() -> Option<bool> {
        const HKEY_CURRENT_USER: isize = 0x8000_0001u32 as isize;
        const RRF_RT_REG_DWORD: u32 = 0x0000_0010;
        let sub: Vec<u16> = "Software\\Microsoft\\Windows\\CurrentVersion\\Themes\\Personalize\0"
            .encode_utf16()
            .collect();
        let val: Vec<u16> = "AppsUseLightTheme\0".encode_utf16().collect();
        let mut data: u32 = 1;
        let mut size: u32 = std::mem::size_of::<u32>() as u32;
        // SAFETY: all pointers are NUL-terminated wide strings or valid out pointers.
        let status = unsafe {
            RegGetValueW(
                HKEY_CURRENT_USER,
                sub.as_ptr(),
                val.as_ptr(),
                RRF_RT_REG_DWORD,
                std::ptr::null_mut(),
                (&mut data as *mut u32) as *mut c_void,
                &mut size,
            )
        };
        (status == 0).then_some(data == 0)
    }

    /// Reveals `path` selected in Windows File Explorer.
    pub fn reveal_in_explorer(path: &str) {
        let arg = format!("/select,\"{}\"", path.replace('/', "\\"));
        let _ = std::process::Command::new("explorer.exe").arg(arg).spawn();
    }

    /// Sends `path` to Windows' default PDF print handler (or opens it if print verb is absent).
    pub fn print_file(path: &str) -> bool {
        let op: Vec<u16> = "print\0".encode_utf16().collect();
        let file: Vec<u16> = path.replace('/', "\\").encode_utf16().chain(std::iter::once(0)).collect();
        // SAFETY: NUL-terminated UTF-16 strings; SW_SHOWNORMAL = 1.
        let rc = unsafe {
            ShellExecuteW(
                0,
                op.as_ptr(),
                file.as_ptr(),
                std::ptr::null(),
                std::ptr::null(),
                1,
            )
        };
        rc > 32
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
pub use win::{
    attach_parent_console, capture_own_window_rgba, display1_work_area, local_date, memory, nfkc,
    open_file_dialog, print_file, reveal_in_explorer, save_file_dialog, system_prefers_dark,
};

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
pub fn capture_own_window_rgba() -> Option<(usize, usize, Vec<u8>)> {
    None
}

#[cfg(not(windows))]
pub fn system_prefers_dark() -> Option<bool> {
    None
}

#[cfg(not(windows))]
pub fn reveal_in_explorer(_path: &str) {}

#[cfg(not(windows))]
pub fn print_file(_path: &str) -> bool {
    false
}

#[cfg(not(windows))]
pub fn attach_parent_console() {}

/// (working set, peak working set) in megabytes.
pub fn memory_mb() -> (f64, f64) {
    let (ws, peak) = memory();
    (ws as f64 / 1048576.0, peak as f64 / 1048576.0)
}
