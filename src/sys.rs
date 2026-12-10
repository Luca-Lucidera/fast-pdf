//! Minimal OS helpers where GPUI does not expose an equivalent API:
//! process memory counters, system CSPRNG, Unicode NFKC normalization, local date/timezone,
//! system printing, parent console attachment on Windows, and window capture for `--snap`.

use unicode_normalization::UnicodeNormalization;

/// Full Unicode NFKC normalization (used for PDF AES-256 R6 SASLprep password preparation).
pub fn nfkc(s: &str) -> Option<String> {
    Some(s.nfkc().collect())
}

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
    #[derive(Clone, Copy)]
    struct Rect {
        left: i32,
        top: i32,
        right: i32,
        bottom: i32,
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

    #[repr(C)]
    #[allow(non_snake_case)]
    struct TimeZoneInformation {
        Bias: i32,
        StandardName: [u16; 32],
        StandardDate: [u16; 8],
        StandardBias: i32,
        DaylightName: [u16; 32],
        DaylightDate: [u16; 8],
        DaylightBias: i32,
    }

    #[link(name = "kernel32")]
    extern "system" {
        fn GetCurrentProcess() -> isize;
        fn K32GetProcessMemoryInfo(process: isize, counters: *mut ProcessMemoryCounters, cb: u32) -> i32;
        fn GetLocalTime(time: *mut SystemTime);
        fn GetTimeZoneInformation(info: *mut TimeZoneInformation) -> u32;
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

    #[link(name = "bcrypt")]
    extern "system" {
        fn BCryptGenRandom(algorithm: *mut c_void, buffer: *mut u8, len: u32, flags: u32) -> i32;
    }

    /// Fills `buf` from the system-preferred CSPRNG. Returns false if the call failed.
    pub fn os_random(buf: &mut [u8]) -> bool {
        const BCRYPT_USE_SYSTEM_PREFERRED_RNG: u32 = 0x2;
        for chunk in buf.chunks_mut(1 << 30) {
            // SAFETY: the pointer and length describe a live, writable buffer; a null algorithm
            // handle is what BCRYPT_USE_SYSTEM_PREFERRED_RNG requires.
            let status = unsafe {
                BCryptGenRandom(
                    std::ptr::null_mut(),
                    chunk.as_mut_ptr(),
                    chunk.len() as u32,
                    BCRYPT_USE_SYSTEM_PREFERRED_RNG,
                )
            };
            if status < 0 {
                return false;
            }
        }
        true
    }

    #[link(name = "user32")]
    extern "system" {
        fn EnumWindows(lpfn: unsafe extern "system" fn(isize, isize) -> i32, lparam: isize) -> i32;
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

    /// Sends `path` to Windows' default PDF print handler.
    pub fn print_file(path: &str) -> bool {
        let op: Vec<u16> = "print\0".encode_utf16().collect();
        let file: Vec<u16> = path.replace('/', "\\").encode_utf16().chain(std::iter::once(0)).collect();
        // SAFETY: NUL-terminated UTF-16 strings; SW_SHOWNORMAL = 1.
        let rc = unsafe { ShellExecuteW(0, op.as_ptr(), file.as_ptr(), std::ptr::null(), std::ptr::null(), 1) };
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
        (t.wYear >= 1601 && (1..=12).contains(&t.wMonth) && (1..=31).contains(&t.wDay))
            .then_some((t.wYear as i32, t.wMonth as u32, t.wDay as u32))
    }

    /// Current local UTC offset in seconds (e.g. +3600 for UTC+1).
    pub fn local_utc_offset_seconds() -> i64 {
        // SAFETY: plain out-parameter call; the struct is fully written or left zeroed.
        unsafe {
            let mut info: TimeZoneInformation = std::mem::zeroed();
            let minutes = match GetTimeZoneInformation(&mut info) {
                1 => info.Bias + info.StandardBias,
                2 => info.Bias + info.DaylightBias,
                0 => info.Bias,
                _ => 0,
            };
            -(minutes as i64) * 60
        }
    }
}

#[cfg(unix)]
mod unix {
    use std::ffi::{c_char, c_int, c_long};

    #[repr(C)]
    struct Tm {
        tm_sec: c_int,
        tm_min: c_int,
        tm_hour: c_int,
        tm_mday: c_int,
        tm_mon: c_int,
        tm_year: c_int,
        tm_wday: c_int,
        tm_yday: c_int,
        tm_isdst: c_int,
        tm_gmtoff: c_long,
        tm_zone: *const c_char,
        _pad: [usize; 4],
    }

    extern "C" {
        fn time(t: *mut c_long) -> c_long;
        fn localtime_r(timep: *const c_long, result: *mut Tm) -> *mut Tm;
    }

    fn now_tm() -> Option<Tm> {
        // SAFETY: `time` and `localtime_r` write only to valid stack pointers.
        unsafe {
            let t = time(std::ptr::null_mut());
            let mut tm: Tm = std::mem::zeroed();
            if localtime_r(&t, &mut tm).is_null() {
                None
            } else {
                Some(tm)
            }
        }
    }

    pub fn os_random(buf: &mut [u8]) -> bool {
        use std::io::Read;
        std::fs::File::open("/dev/urandom").and_then(|mut f| f.read_exact(buf)).is_ok()
    }

    pub fn local_date() -> Option<(i32, u32, u32)> {
        let tm = now_tm()?;
        let year = tm.tm_year + 1900;
        let month = u32::try_from(tm.tm_mon + 1).ok()?;
        let day = u32::try_from(tm.tm_mday).ok()?;
        ((1..=12).contains(&month) && (1..=31).contains(&day)).then_some((year, month, day))
    }

    pub fn local_utc_offset_seconds() -> i64 {
        now_tm().map(|tm| tm.tm_gmtoff as i64).unwrap_or(0)
    }

    /// Sends `path` to CUPS (`lp`), available on both macOS and Linux.
    pub fn print_file(path: &str) -> bool {
        std::process::Command::new("lp")
            .arg("--")
            .arg(path)
            .status()
            .map(|s| s.success())
            .unwrap_or(false)
    }

    #[cfg(target_os = "linux")]
    pub fn memory() -> (usize, usize) {
        let Ok(s) = std::fs::read_to_string("/proc/self/status") else {
            return (0, 0);
        };
        let parse_kb = |prefix: &str| -> usize {
            s.lines()
                .find_map(|l| l.strip_prefix(prefix))
                .and_then(|rest| rest.split_whitespace().next())
                .and_then(|n| n.parse::<usize>().ok())
                .unwrap_or(0)
                .saturating_mul(1024)
        };
        (parse_kb("VmRSS:"), parse_kb("VmHWM:"))
    }

    #[cfg(not(target_os = "linux"))]
    pub fn memory() -> (usize, usize) {
        (0, 0)
    }

    pub fn capture_own_window_rgba() -> Option<(usize, usize, Vec<u8>)> {
        None
    }

    pub fn attach_parent_console() {}
}

#[cfg(windows)]
pub use win::{
    attach_parent_console, capture_own_window_rgba, local_date, local_utc_offset_seconds, memory,
    print_file,
};

#[cfg(unix)]
pub use unix::{
    attach_parent_console, capture_own_window_rgba, local_date, local_utc_offset_seconds, memory,
    print_file,
};

#[cfg(windows)]
use win::os_random;
#[cfg(unix)]
use unix::os_random;

/// Fills `buf` with cryptographically secure random bytes (`BCryptGenRandom` on Windows,
/// `/dev/urandom` on Unix).
pub fn random_bytes(buf: &mut [u8]) {
    if os_random(buf) {
        return;
    }
    // Last resort when the OS source is unavailable: `RandomState` keys are seeded from OS
    // entropy by the standard library, mixed here with the clock and a counter.
    use std::hash::{BuildHasher, Hasher};
    let nanos = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_nanos() as u64)
        .unwrap_or(0);
    for (i, chunk) in buf.chunks_mut(8).enumerate() {
        let mut h = std::collections::hash_map::RandomState::new().build_hasher();
        h.write_u64(nanos);
        h.write_usize(i);
        chunk.copy_from_slice(&h.finish().to_le_bytes()[..chunk.len()]);
    }
}

/// (working set, peak working set) in megabytes.
pub fn memory_mb() -> (f64, f64) {
    let (ws, peak) = memory();
    (ws as f64 / 1048576.0, peak as f64 / 1048576.0)
}
