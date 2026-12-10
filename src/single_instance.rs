//! Cross-platform single-instance lock and local IPC for forwarding PDF open requests
//! to an already-running `fpdf` GUI window.
//!
//! - **Windows**: per-user Named Pipe (`\\.\pipe\fpdf-ipc-<hash>`) created with
//!   `FILE_FLAG_FIRST_PIPE_INSTANCE | FILE_FLAG_OVERLAPPED` and `PIPE_REJECT_REMOTE_CLIENTS`.
//!   The kernel closes the pipe handle automatically if the primary crashes, so no stale lock
//!   file can ever block a future launch.
//! - **Unix (Linux & macOS)**: per-user Unix domain socket guarded by an `flock(LOCK_EX | LOCK_NB)`
//!   lock file. The kernel releases `flock` automatically on crash, allowing the next launch to
//!   unlink any stale socket file and become the primary cleanly.
//!
//! Zero external crates: uses `std` plus minimal OS FFI (`kernel32`/`user32` on Windows,
//! `flock`/`geteuid` on Unix).

#[cfg(any(unix, test))]
use std::io::{self, Read, Write};
use std::path::Path;
#[cfg(unix)]
use std::path::PathBuf;

use crate::{app_state, cli};

const FRAME_MAGIC: &[u8; 8] = b"FPDFIPC1";
const FRAME_ACK: &[u8; 8] = b"FPDFOK1\n";
const FLAG_ACTIVATE: u8 = 0x01;
const MAX_FRAME_BYTES: usize = 1 << 20; // 1 MiB
const MAX_PATHS: usize = 1024;

/// A request forwarded from a secondary `fpdf` process to the running primary GUI instance.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct IncomingRequest {
    pub paths: Vec<String>,
    pub activate: bool,
}

/// Result of attempting to acquire the single-instance slot.
pub enum AcquireOutcome {
    /// This process became the primary GUI instance; keep the guard alive until exit.
    Primary(InstanceGuard),
    /// An existing primary instance accepted and acknowledged the request.
    Forwarded,
}

/// Platform endpoint identifier for single-instance IPC.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Endpoint {
    #[cfg(windows)]
    pipe_name: String,
    #[cfg(unix)]
    sock_path: PathBuf,
}

impl Endpoint {
    /// Returns the default per-user endpoint derived from `app_state::default_data_dir()`.
    pub fn default_for_user() -> Self {
        let hash = user_scope_hash(&app_state::default_data_dir());
        #[cfg(windows)]
        {
            Self {
                pipe_name: format!(r"\\.\pipe\fpdf-ipc-{hash:016x}"),
            }
        }
        #[cfg(unix)]
        {
            Self {
                sock_path: default_unix_socket_path(hash),
            }
        }
    }

    #[cfg(test)]
    pub fn for_test(tag: &str) -> Self {
        static SEQ: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);
        let id = SEQ.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
        let pid = std::process::id();
        let h = fnv1a_64(format!("{tag}-{pid}-{id}").as_bytes());
        #[cfg(windows)]
        {
            Self {
                pipe_name: format!(r"\\.\pipe\fpdf-test-{pid}-{id}-{h:08x}"),
            }
        }
        #[cfg(unix)]
        {
            let dir = PathBuf::from("/tmp");
            Self {
                sock_path: dir.join(format!("fpdf-t-{pid}-{id}-{h:08x}.sock")),
            }
        }
    }

    #[cfg(all(unix, test))]
    pub fn socket_path(&self) -> &Path {
        &self.sock_path
    }
}

/// Keeps the primary single-instance listener alive; stops the background thread cleanly on drop.
pub struct InstanceGuard {
    #[cfg(windows)]
    _inner: win::WinGuard,
    #[cfg(unix)]
    _inner: unix::UnixGuard,
}

/// Returns whether this invocation should participate in single-instance forwarding.
///
/// CLI commands (`--info`, `--bench`, `--register-default`, etc.) and headless/snapshot/scene
/// invocations (`--snap`, `--scene`) bypass single-instance so they can run in parallel with an
/// open GUI window.
pub fn should_use_single_instance(args: &[String]) -> bool {
    if cli::is_cli_mode(args) {
        return false;
    }
    for a in args {
        if matches!(a.as_str(), "--snap" | "--scene")
            || a.starts_with("--snap=")
            || a.starts_with("--scene=")
        {
            return false;
        }
    }
    true
}

/// Resolves launch PDF paths against the current working directory before forwarding to an
/// existing instance (which may have a different working directory).
pub fn resolve_launch_paths(paths: &[String]) -> Vec<String> {
    paths
        .iter()
        .filter_map(|raw| {
            let trimmed = raw.trim();
            if trimmed.is_empty() {
                return None;
            }
            let decoded = decode_file_url(trimmed).unwrap_or_else(|| trimmed.to_string());
            Some(resolve_single_path(&decoded))
        })
        .collect()
}

fn resolve_single_path(path: &str) -> String {
    let clean_verbatim = |s: String| -> String {
        if let Some(unc) = s.strip_prefix(r"\\?\UNC\") {
            format!(r"\\{unc}")
        } else if let Some(rest) = s.strip_prefix(r"\\?\") {
            rest.to_string()
        } else {
            s
        }
    };
    let p = Path::new(path);
    if let Ok(canon) = std::fs::canonicalize(p) {
        return clean_verbatim(canon.to_string_lossy().into_owned());
    }
    app_state::resolve_stored_path(path)
}

/// Decodes a local `file://` URI (used by macOS Finder and some Linux file managers) into a
/// local filesystem path. Returns `None` for non-`file://` inputs or remote hosts.
pub fn decode_file_url(url: &str) -> Option<String> {
    let rest = url.strip_prefix("file://")?;
    let encoded = if let Some(after_localhost) = rest.strip_prefix("localhost/") {
        format!("/{after_localhost}")
    } else if rest.starts_with('/') {
        rest.to_string()
    } else {
        return None;
    };
    let bytes = encoded.as_bytes();
    let mut out = Vec::with_capacity(bytes.len());
    let mut i = 0;
    while i < bytes.len() {
        if bytes[i] == b'%' && i + 2 < bytes.len() {
            let hex = |b: u8| match b {
                b'0'..=b'9' => Some(b - b'0'),
                b'a'..=b'f' => Some(b - b'a' + 10),
                b'A'..=b'F' => Some(b - b'A' + 10),
                _ => None,
            };
            if let (Some(hi), Some(lo)) = (hex(bytes[i + 1]), hex(bytes[i + 2])) {
                out.push((hi << 4) | lo);
                i += 3;
                continue;
            }
        }
        out.push(bytes[i]);
        i += 1;
    }
    let decoded = String::from_utf8(out).ok()?;
    // On Windows, local file URLs look like `file:///C:/dir/doc.pdf` -> strip leading `/`.
    if cfg!(windows) {
        let b = decoded.as_bytes();
        if b.len() >= 3 && b[0] == b'/' && b[1].is_ascii_alphabetic() && b[2] == b':' {
            return Some(decoded[1..].to_string());
        }
    }
    Some(decoded)
}

/// Acquires the default per-user single-instance slot, or forwards `paths` + an activation
/// request to the running primary instance.
pub fn acquire_default<F>(paths: &[String], on_request: F) -> Result<AcquireOutcome, String>
where
    F: Fn(IncomingRequest) + Send + Sync + 'static,
{
    let req = IncomingRequest {
        paths: paths.to_vec(),
        activate: true,
    };
    acquire_at(Endpoint::default_for_user(), &req, on_request)
}

/// Acquires the single-instance slot at an explicit `endpoint` (used directly by tests).
pub fn acquire_at<F>(
    endpoint: Endpoint,
    request: &IncomingRequest,
    on_request: F,
) -> Result<AcquireOutcome, String>
where
    F: Fn(IncomingRequest) + Send + Sync + 'static,
{
    #[cfg(windows)]
    {
        win::acquire(&endpoint.pipe_name, request, on_request)
    }
    #[cfg(unix)]
    {
        unix::acquire(&endpoint.sock_path, request, on_request)
    }
}

// ============================================================================
// Wire framing (length-prefixed, platform-independent)
// ============================================================================

fn encode_frame(req: &IncomingRequest) -> Result<Vec<u8>, String> {
    let count = req.paths.len().min(MAX_PATHS);
    let mut payload = Vec::with_capacity(5 + count * 48);
    payload.push(if req.activate { FLAG_ACTIVATE } else { 0 });
    payload.extend_from_slice(&(count as u32).to_le_bytes());
    for path in req.paths.iter().take(count) {
        let bytes = path.as_bytes();
        let len = u32::try_from(bytes.len()).map_err(|_| "path too long for IPC frame".to_string())?;
        payload.extend_from_slice(&len.to_le_bytes());
        payload.extend_from_slice(bytes);
    }
    if payload.len() > MAX_FRAME_BYTES {
        return Err(format!("IPC payload exceeds limit ({} bytes)", payload.len()));
    }
    let mut frame = Vec::with_capacity(FRAME_MAGIC.len() + 4 + payload.len());
    frame.extend_from_slice(FRAME_MAGIC);
    frame.extend_from_slice(&(payload.len() as u32).to_le_bytes());
    frame.extend_from_slice(&payload);
    Ok(frame)
}

fn decode_payload(payload: &[u8]) -> Result<IncomingRequest, String> {
    if payload.len() < 5 {
        return Err("IPC payload truncated".into());
    }
    let flags = payload[0];
    let activate = (flags & FLAG_ACTIVATE) != 0;
    let count = u32::from_le_bytes([payload[1], payload[2], payload[3], payload[4]]) as usize;
    if count > MAX_PATHS {
        return Err(format!("IPC path count {count} exceeds limit"));
    }
    let mut pos = 5usize;
    let mut paths = Vec::with_capacity(count);
    for _ in 0..count {
        if pos + 4 > payload.len() {
            return Err("IPC path length truncated".into());
        }
        let len = u32::from_le_bytes([
            payload[pos],
            payload[pos + 1],
            payload[pos + 2],
            payload[pos + 3],
        ]) as usize;
        pos += 4;
        if pos + len > payload.len() {
            return Err("IPC path bytes truncated".into());
        }
        let s = std::str::from_utf8(&payload[pos..pos + len])
            .map_err(|_| "IPC path is not valid UTF-8".to_string())?;
        if !s.is_empty() {
            paths.push(s.to_string());
        }
        pos += len;
    }
    Ok(IncomingRequest { paths, activate })
}

fn parse_header(header: &[u8; 12]) -> Result<usize, String> {
    if &header[..8] != FRAME_MAGIC {
        return Err("invalid IPC frame magic".into());
    }
    let len = u32::from_le_bytes([header[8], header[9], header[10], header[11]]) as usize;
    if len > MAX_FRAME_BYTES {
        return Err(format!("IPC frame length {len} exceeds limit"));
    }
    Ok(len)
}

#[cfg(any(unix, test))]
fn read_frame_from<R: Read>(reader: &mut R) -> Result<IncomingRequest, String> {
    let mut header = [0u8; 12];
    reader.read_exact(&mut header).map_err(|e| format!("read header: {e}"))?;
    let payload_len = parse_header(&header)?;
    let mut payload = vec![0u8; payload_len];
    reader.read_exact(&mut payload).map_err(|e| format!("read payload: {e}"))?;
    decode_payload(&payload)
}

#[cfg(any(unix, test))]
fn write_ack_to<W: Write>(writer: &mut W) -> io::Result<()> {
    writer.write_all(FRAME_ACK)?;
    writer.flush()
}

fn fnv1a_64(bytes: &[u8]) -> u64 {
    let mut h = 0xcbf2_9ce4_8422_2325u64;
    for &b in bytes {
        h ^= b as u64;
        h = h.wrapping_mul(0x0000_0100_0000_01b3);
    }
    h
}

fn user_scope_hash(data_dir: &Path) -> u64 {
    let dir_str = data_dir.to_string_lossy();
    let normalized = if cfg!(windows) {
        dir_str.replace('\\', "/").to_lowercase()
    } else {
        dir_str.into_owned()
    };
    let mut key = normalized;
    key.push('|');
    #[cfg(windows)]
    {
        if let Ok(domain) = std::env::var("USERDOMAIN") {
            key.push_str(&domain.to_lowercase());
            key.push('\\');
        }
        if let Ok(user) = std::env::var("USERNAME") {
            key.push_str(&user.to_lowercase());
        }
    }
    #[cfg(unix)]
    {
        key.push_str(&unix::current_euid().to_string());
    }
    fnv1a_64(key.as_bytes())
}

#[cfg(unix)]
fn default_unix_socket_path(hash: u64) -> PathBuf {
    let file_name = format!("fpdf-{hash:016x}.sock");
    let candidate = if let Some(state_dir) = std::env::var_os("PDFRS_STATE_DIR").filter(|v| !v.is_empty()) {
        PathBuf::from(state_dir).join(&file_name)
    } else if let Some(runtime_dir) = std::env::var_os("XDG_RUNTIME_DIR")
        .filter(|v| !v.is_empty())
        .map(PathBuf::from)
        .filter(|p| p.is_dir())
    {
        runtime_dir.join(&file_name)
    } else {
        std::env::temp_dir().join(&file_name)
    };
    // Unix `sockaddr_un.sun_path` is 104 bytes on macOS and 108 bytes on Linux.
    if candidate.as_os_str().as_encoded_bytes().len() <= 95 {
        candidate
    } else {
        PathBuf::from("/tmp").join(file_name)
    }
}

// ============================================================================
// Windows backend: Named Pipe with FILE_FLAG_FIRST_PIPE_INSTANCE + OVERLAPPED
// ============================================================================

#[cfg(windows)]
mod win {
    use std::ffi::c_void;
    use std::sync::Arc;
    use std::thread::JoinHandle;
    use std::time::{Duration, Instant};

    use super::{
        AcquireOutcome, FRAME_ACK, IncomingRequest, InstanceGuard, decode_payload, encode_frame,
        parse_header,
    };

    const INVALID_HANDLE_VALUE: isize = -1;
    const PIPE_ACCESS_DUPLEX: u32 = 0x0000_0003;
    const FILE_FLAG_FIRST_PIPE_INSTANCE: u32 = 0x0008_0000;
    const FILE_FLAG_OVERLAPPED: u32 = 0x4000_0000;
    const PIPE_TYPE_BYTE: u32 = 0x0000_0000;
    const PIPE_READMODE_BYTE: u32 = 0x0000_0000;
    const PIPE_WAIT: u32 = 0x0000_0000;
    const PIPE_REJECT_REMOTE_CLIENTS: u32 = 0x0000_0008;
    const GENERIC_READ: u32 = 0x8000_0000;
    const GENERIC_WRITE: u32 = 0x4000_0000;
    const OPEN_EXISTING: u32 = 3;

    const ERROR_FILE_NOT_FOUND: u32 = 2;
    const ERROR_ACCESS_DENIED: u32 = 5;
    const ERROR_ALREADY_EXISTS: u32 = 183;
    const ERROR_PIPE_BUSY: u32 = 231;
    const ERROR_PIPE_CONNECTED: u32 = 535;
    const ERROR_IO_PENDING: u32 = 997;

    const WAIT_OBJECT_0: u32 = 0x0000_0000;
    const INFINITE: u32 = 0xFFFF_FFFF;
    const ASFW_ANY: u32 = 0xFFFF_FFFF;

    const IO_TIMEOUT_MS: u32 = 2_000;
    const DRAIN_TIMEOUT_MS: u32 = 500;
    const CLIENT_CONNECT_DEADLINE: Duration = Duration::from_millis(3_000);

    #[repr(C)]
    struct Overlapped {
        internal: usize,
        internal_high: usize,
        offset: u32,
        offset_high: u32,
        h_event: isize,
    }

    #[link(name = "kernel32")]
    extern "system" {
        fn CreateNamedPipeW(
            lp_name: *const u16,
            dw_open_mode: u32,
            dw_pipe_mode: u32,
            n_max_instances: u32,
            n_out_buffer_size: u32,
            n_in_buffer_size: u32,
            n_default_time_out: u32,
            lp_security_attributes: *const c_void,
        ) -> isize;
        fn ConnectNamedPipe(h_named_pipe: isize, lp_overlapped: *mut Overlapped) -> i32;
        fn DisconnectNamedPipe(h_named_pipe: isize) -> i32;
        fn WaitNamedPipeW(lp_named_pipe_name: *const u16, n_time_out: u32) -> i32;
        fn CreateFileW(
            lp_file_name: *const u16,
            dw_desired_access: u32,
            dw_share_mode: u32,
            lp_security_attributes: *const c_void,
            dw_creation_disposition: u32,
            dw_flags_and_attributes: u32,
            h_template_file: isize,
        ) -> isize;
        fn ReadFile(
            h_file: isize,
            lp_buffer: *mut u8,
            n_number_of_bytes_to_read: u32,
            lp_number_of_bytes_read: *mut u32,
            lp_overlapped: *mut Overlapped,
        ) -> i32;
        fn WriteFile(
            h_file: isize,
            lp_buffer: *const u8,
            n_number_of_bytes_to_write: u32,
            lp_number_of_bytes_written: *mut u32,
            lp_overlapped: *mut Overlapped,
        ) -> i32;
        fn GetOverlappedResult(
            h_file: isize,
            lp_overlapped: *mut Overlapped,
            lp_number_of_bytes_transferred: *mut u32,
            b_wait: i32,
        ) -> i32;
        fn CancelIoEx(h_file: isize, lp_overlapped: *mut Overlapped) -> i32;
        fn CreateEventW(
            lp_event_attributes: *const c_void,
            b_manual_reset: i32,
            b_initial_state: i32,
            lp_name: *const u16,
        ) -> isize;
        fn SetEvent(h_event: isize) -> i32;
        fn ResetEvent(h_event: isize) -> i32;
        fn WaitForSingleObject(h_handle: isize, dw_milliseconds: u32) -> u32;
        fn WaitForMultipleObjects(
            n_count: u32,
            lp_handles: *const isize,
            b_wait_all: i32,
            dw_milliseconds: u32,
        ) -> u32;
        fn CloseHandle(h_object: isize) -> i32;
        fn GetLastError() -> u32;
    }

    #[link(name = "user32")]
    extern "system" {
        fn AllowSetForegroundWindow(dw_process_id: u32) -> i32;
    }

    fn wide(s: &str) -> Vec<u16> {
        s.encode_utf16().chain(std::iter::once(0)).collect()
    }

    struct OwnedHandle(isize);

    impl OwnedHandle {
        fn new(raw: isize) -> Option<Self> {
            if raw == 0 || raw == INVALID_HANDLE_VALUE {
                None
            } else {
                Some(Self(raw))
            }
        }
        fn raw(&self) -> isize {
            self.0
        }
    }

    impl Drop for OwnedHandle {
        fn drop(&mut self) {
            // SAFETY: handle is valid and uniquely owned.
            unsafe {
                CloseHandle(self.0);
            }
        }
    }

    // SAFETY: Win32 kernel HANDLEs are process-wide and safe to transfer across threads.
    unsafe impl Send for OwnedHandle {}

    fn create_manual_event() -> Result<OwnedHandle, String> {
        // SAFETY: null attributes/name, manual reset, initially nonsignaled.
        let h = unsafe { CreateEventW(std::ptr::null(), 1, 0, std::ptr::null()) };
        OwnedHandle::new(h).ok_or_else(|| format!("CreateEventW failed ({})", unsafe { GetLastError() }))
    }

    pub struct WinGuard {
        shutdown_event: OwnedHandle,
        thread: Option<JoinHandle<()>>,
    }

    impl Drop for WinGuard {
        fn drop(&mut self) {
            // SAFETY: signals the manual-reset event so the listener thread wakes immediately.
            unsafe {
                SetEvent(self.shutdown_event.raw());
            }
            if let Some(t) = self.thread.take() {
                let _ = t.join();
            }
        }
    }

    enum ClientError {
        NoPrimary,
        Failed(String),
    }

    pub fn acquire<F>(
        pipe_name: &str,
        request: &IncomingRequest,
        on_request: F,
    ) -> Result<AcquireOutcome, String>
    where
        F: Fn(IncomingRequest) + Send + Sync + 'static,
    {
        let on_request = Arc::new(on_request);
        let wname = wide(pipe_name);

        for _attempt in 0..6 {
            // Try to claim exclusive ownership of the first pipe instance.
            // SAFETY: valid NUL-terminated UTF-16 pipe name.
            let raw_pipe = unsafe {
                CreateNamedPipeW(
                    wname.as_ptr(),
                    PIPE_ACCESS_DUPLEX | FILE_FLAG_FIRST_PIPE_INSTANCE | FILE_FLAG_OVERLAPPED,
                    PIPE_TYPE_BYTE | PIPE_READMODE_BYTE | PIPE_WAIT | PIPE_REJECT_REMOTE_CLIENTS,
                    1,
                    4096,
                    65536,
                    1000,
                    std::ptr::null(),
                )
            };

            if let Some(pipe) = OwnedHandle::new(raw_pipe) {
                let shutdown_event = create_manual_event()?;
                let shutdown_raw = shutdown_event.raw();
                let io_event = create_manual_event()?;
                let cb = on_request.clone();
                let thread = std::thread::Builder::new()
                    .name("fpdf-ipc".into())
                    .spawn(move || server_loop(pipe, io_event, shutdown_raw, cb))
                    .map_err(|e| format!("spawn ipc listener: {e}"))?;
                return Ok(AcquireOutcome::Primary(InstanceGuard {
                    _inner: WinGuard {
                        shutdown_event,
                        thread: Some(thread),
                    },
                }));
            }

            let err = unsafe { GetLastError() };
            if !matches!(err, ERROR_ACCESS_DENIED | ERROR_PIPE_BUSY | ERROR_ALREADY_EXISTS) {
                return Err(format!("CreateNamedPipeW({pipe_name}) failed (code {err})"));
            }

            // Another instance owns the pipe; forward our request to it.
            match send_to_primary(&wname, request) {
                Ok(()) => return Ok(AcquireOutcome::Forwarded),
                Err(ClientError::NoPrimary) => {
                    // Primary exited right between CreateNamedPipeW and CreateFileW: retry election.
                    continue;
                }
                Err(ClientError::Failed(e)) => return Err(e),
            }
        }

        Err("failed to acquire or contact primary instance after retries".into())
    }

    fn server_loop(
        pipe: OwnedHandle,
        io_event: OwnedHandle,
        shutdown_event: isize,
        on_request: Arc<dyn Fn(IncomingRequest) + Send + Sync>,
    ) {
        loop {
            if !wait_for_client(pipe.raw(), io_event.raw(), shutdown_event) {
                break;
            }
            if let Ok(req) = read_frame_overlapped(pipe.raw(), io_event.raw(), Some(shutdown_event)) {
                on_request(req);
                if write_all_overlapped(
                    pipe.raw(),
                    FRAME_ACK,
                    io_event.raw(),
                    Some(shutdown_event),
                    IO_TIMEOUT_MS,
                )
                .is_ok()
                {
                    // Wait briefly for the client to read the ACK and close its handle before
                    // calling DisconnectNamedPipe (which discards unread pipe bytes).
                    let mut dummy = [0u8; 1];
                    let _ = read_exact_overlapped(
                        pipe.raw(),
                        &mut dummy,
                        io_event.raw(),
                        Some(shutdown_event),
                        DRAIN_TIMEOUT_MS,
                    );
                }
            }
            // SAFETY: valid server pipe handle.
            unsafe {
                DisconnectNamedPipe(pipe.raw());
            }
            // Check shutdown before starting the next accept.
            if unsafe { WaitForSingleObject(shutdown_event, 0) } == WAIT_OBJECT_0 {
                break;
            }
        }
    }

    /// Waits for a client to connect to `pipe`. Returns `false` if shutdown was signaled.
    fn wait_for_client(pipe: isize, io_event: isize, shutdown_event: isize) -> bool {
        unsafe {
            ResetEvent(io_event);
        }
        let mut ov = Overlapped {
            internal: 0,
            internal_high: 0,
            offset: 0,
            offset_high: 0,
            h_event: io_event,
        };
        // SAFETY: `ov` stays pinned on the stack until the overlapped operation completes or is
        // cancelled and waited on via GetOverlappedResult.
        let ok = unsafe { ConnectNamedPipe(pipe, &mut ov) };
        if ok != 0 {
            return true;
        }
        let err = unsafe { GetLastError() };
        if err == ERROR_PIPE_CONNECTED {
            return true;
        }
        if err != ERROR_IO_PENDING {
            return false;
        }
        let handles = [shutdown_event, io_event];
        let wait = unsafe { WaitForMultipleObjects(2, handles.as_ptr(), 0, INFINITE) };
        if wait == WAIT_OBJECT_0 + 1 {
            let mut transferred = 0u32;
            unsafe { GetOverlappedResult(pipe, &mut ov, &mut transferred, 1) != 0 }
        } else {
            unsafe {
                CancelIoEx(pipe, &mut ov);
                let mut transferred = 0u32;
                let _ = GetOverlappedResult(pipe, &mut ov, &mut transferred, 1);
            }
            false
        }
    }

    fn send_to_primary(wname: &[u16], request: &IncomingRequest) -> Result<(), ClientError> {
        let frame = encode_frame(request).map_err(ClientError::Failed)?;
        let deadline = Instant::now() + CLIENT_CONNECT_DEADLINE;

        let pipe = loop {
            // SAFETY: valid NUL-terminated UTF-16 pipe name.
            let raw = unsafe {
                CreateFileW(
                    wname.as_ptr(),
                    GENERIC_READ | GENERIC_WRITE,
                    0,
                    std::ptr::null(),
                    OPEN_EXISTING,
                    FILE_FLAG_OVERLAPPED,
                    0,
                )
            };
            if let Some(h) = OwnedHandle::new(raw) {
                break h;
            }
            let err = unsafe { GetLastError() };
            if err == ERROR_FILE_NOT_FOUND {
                return Err(ClientError::NoPrimary);
            }
            if err == ERROR_PIPE_BUSY {
                let now = Instant::now();
                if now >= deadline {
                    return Err(ClientError::Failed("timed out waiting for busy primary pipe".into()));
                }
                let rem_ms = (deadline - now).as_millis().clamp(50, 500) as u32;
                // SAFETY: valid NUL-terminated UTF-16 pipe name.
                unsafe {
                    WaitNamedPipeW(wname.as_ptr(), rem_ms);
                }
                continue;
            }
            return Err(ClientError::Failed(format!("CreateFileW on pipe failed (code {err})")));
        };

        // Grant Windows foreground permission before waking the primary so SetForegroundWindow
        // succeeds cleanly even when the primary was in the background or minimized.
        if request.activate {
            unsafe {
                AllowSetForegroundWindow(ASFW_ANY);
            }
        }

        let io_event = create_manual_event().map_err(ClientError::Failed)?;
        write_all_overlapped(pipe.raw(), &frame, io_event.raw(), None, IO_TIMEOUT_MS)
            .map_err(ClientError::Failed)?;

        let mut ack = [0u8; FRAME_ACK.len()];
        read_exact_overlapped(pipe.raw(), &mut ack, io_event.raw(), None, IO_TIMEOUT_MS)
            .map_err(ClientError::Failed)?;
        if &ack != FRAME_ACK {
            return Err(ClientError::Failed("unexpected IPC ACK from primary".into()));
        }
        Ok(())
    }

    fn wait_overlapped(
        handle: isize,
        ov: &mut Overlapped,
        io_event: isize,
        shutdown_event: Option<isize>,
        timeout_ms: u32,
    ) -> Result<usize, String> {
        let completed = match shutdown_event {
            Some(stop) => {
                let handles = [stop, io_event];
                let w = unsafe { WaitForMultipleObjects(2, handles.as_ptr(), 0, timeout_ms) };
                w == WAIT_OBJECT_0 + 1
            }
            None => unsafe { WaitForSingleObject(io_event, timeout_ms) == WAIT_OBJECT_0 },
        };
        if !completed {
            unsafe {
                CancelIoEx(handle, ov);
                let mut transferred = 0u32;
                let _ = GetOverlappedResult(handle, ov, &mut transferred, 1);
            }
            return Err("overlapped IPC I/O timed out or cancelled".into());
        }
        let mut transferred = 0u32;
        if unsafe { GetOverlappedResult(handle, ov, &mut transferred, 1) } == 0 {
            let err = unsafe { GetLastError() };
            return Err(format!("GetOverlappedResult failed (code {err})"));
        }
        Ok(transferred as usize)
    }

    fn read_exact_overlapped(
        handle: isize,
        buf: &mut [u8],
        io_event: isize,
        shutdown_event: Option<isize>,
        timeout_ms: u32,
    ) -> Result<(), String> {
        let mut offset = 0usize;
        while offset < buf.len() {
            unsafe {
                ResetEvent(io_event);
            }
            let mut ov = Overlapped {
                internal: 0,
                internal_high: 0,
                offset: 0,
                offset_high: 0,
                h_event: io_event,
            };
            let mut read_now = 0u32;
            let rem = &mut buf[offset..];
            let ok = unsafe {
                ReadFile(
                    handle,
                    rem.as_mut_ptr(),
                    rem.len() as u32,
                    &mut read_now,
                    &mut ov,
                )
            };
            let n = if ok != 0 {
                read_now as usize
            } else {
                let err = unsafe { GetLastError() };
                if err != ERROR_IO_PENDING {
                    return Err(format!("ReadFile failed (code {err})"));
                }
                wait_overlapped(handle, &mut ov, io_event, shutdown_event, timeout_ms)?
            };
            if n == 0 {
                return Err("unexpected EOF on IPC pipe".into());
            }
            offset += n;
        }
        Ok(())
    }

    fn write_all_overlapped(
        handle: isize,
        buf: &[u8],
        io_event: isize,
        shutdown_event: Option<isize>,
        timeout_ms: u32,
    ) -> Result<(), String> {
        let mut offset = 0usize;
        while offset < buf.len() {
            unsafe {
                ResetEvent(io_event);
            }
            let mut ov = Overlapped {
                internal: 0,
                internal_high: 0,
                offset: 0,
                offset_high: 0,
                h_event: io_event,
            };
            let mut written_now = 0u32;
            let rem = &buf[offset..];
            let ok = unsafe {
                WriteFile(
                    handle,
                    rem.as_ptr(),
                    rem.len() as u32,
                    &mut written_now,
                    &mut ov,
                )
            };
            let n = if ok != 0 {
                written_now as usize
            } else {
                let err = unsafe { GetLastError() };
                if err != ERROR_IO_PENDING {
                    return Err(format!("WriteFile failed (code {err})"));
                }
                wait_overlapped(handle, &mut ov, io_event, shutdown_event, timeout_ms)?
            };
            if n == 0 {
                return Err("zero-byte write on IPC pipe".into());
            }
            offset += n;
        }
        Ok(())
    }

    fn read_frame_overlapped(
        handle: isize,
        io_event: isize,
        shutdown_event: Option<isize>,
    ) -> Result<IncomingRequest, String> {
        let mut header = [0u8; 12];
        read_exact_overlapped(handle, &mut header, io_event, shutdown_event, IO_TIMEOUT_MS)?;
        let payload_len = parse_header(&header)?;
        let mut payload = vec![0u8; payload_len];
        read_exact_overlapped(handle, &mut payload, io_event, shutdown_event, IO_TIMEOUT_MS)?;
        decode_payload(&payload)
    }
}

// ============================================================================
// Unix backend (Linux & macOS): flock lock file + Unix domain socket
// ============================================================================

#[cfg(unix)]
mod unix {
    use std::ffi::c_int;
    use std::fs::{self, File, OpenOptions};
    use std::io::{self, Read, Write};
    use std::os::unix::fs::{OpenOptionsExt, PermissionsExt};
    use std::os::unix::io::AsRawFd;
    use std::os::unix::net::{UnixListener, UnixStream};
    use std::path::{Path, PathBuf};
    use std::sync::Arc;
    use std::sync::atomic::{AtomicBool, Ordering};
    use std::thread::JoinHandle;
    use std::time::{Duration, Instant};

    use super::{
        AcquireOutcome, FRAME_ACK, IncomingRequest, InstanceGuard, encode_frame, read_frame_from,
        write_ack_to,
    };

    const LOCK_EX: c_int = 2;
    const LOCK_NB: c_int = 4;
    const IO_TIMEOUT: Duration = Duration::from_secs(2);
    const CONNECT_DEADLINE: Duration = Duration::from_millis(2_500);

    extern "C" {
        fn flock(fd: c_int, operation: c_int) -> c_int;
        fn geteuid() -> u32;
    }

    pub fn current_euid() -> u32 {
        // SAFETY: POSIX `geteuid` takes no arguments and always succeeds.
        unsafe { geteuid() }
    }

    pub struct UnixGuard {
        sock_path: PathBuf,
        shutdown: Arc<AtomicBool>,
        thread: Option<JoinHandle<()>>,
        // Dropped last (after `thread.join()` unlinks `sock_path`) so no rival process can race
        // during teardown.
        _lock_file: File,
    }

    impl Drop for UnixGuard {
        fn drop(&mut self) {
            self.shutdown.store(true, Ordering::Release);
            // Wake `listener.accept()` with a quick local connection.
            let _ = UnixStream::connect(&self.sock_path);
            if let Some(t) = self.thread.take() {
                let _ = t.join();
            }
            let _ = fs::remove_file(&self.sock_path);
        }
    }

    pub fn acquire<F>(
        sock_path: &Path,
        request: &IncomingRequest,
        on_request: F,
    ) -> Result<AcquireOutcome, String>
    where
        F: Fn(IncomingRequest) + Send + Sync + 'static,
    {
        if let Some(parent) = sock_path.parent() {
            fs::create_dir_all(parent).map_err(|e| format!("create ipc dir: {e}"))?;
        }
        let lock_path = sock_path.with_extension("lock");
        let on_request = Arc::new(on_request);

        for _attempt in 0..6 {
            let lock_file = OpenOptions::new()
                .read(true)
                .write(true)
                .create(true)
                .truncate(false)
                .mode(0o600)
                .open(&lock_path)
                .map_err(|e| format!("open lock file {}: {e}", lock_path.display()))?;

            // SAFETY: valid open file descriptor with standard flock flags.
            let locked = unsafe { flock(lock_file.as_raw_fd(), LOCK_EX | LOCK_NB) } == 0;
            if locked {
                // Sole owner of the lock: any pre-existing socket file is guaranteed stale.
                let _ = fs::remove_file(sock_path);
                let listener = UnixListener::bind(sock_path)
                    .map_err(|e| format!("bind unix socket {}: {e}", sock_path.display()))?;
                let _ = fs::set_permissions(sock_path, fs::Permissions::from_mode(0o600));

                let shutdown = Arc::new(AtomicBool::new(false));
                let stop = shutdown.clone();
                let cb = on_request.clone();
                let path_for_thread = sock_path.to_path_buf();
                let thread = std::thread::Builder::new()
                    .name("fpdf-ipc".into())
                    .spawn(move || server_loop(listener, path_for_thread, stop, cb))
                    .map_err(|e| format!("spawn ipc listener: {e}"))?;

                return Ok(AcquireOutcome::Primary(InstanceGuard {
                    _inner: UnixGuard {
                        sock_path: sock_path.to_path_buf(),
                        shutdown,
                        thread: Some(thread),
                        _lock_file: lock_file,
                    },
                }));
            }

            let err = io::Error::last_os_error();
            if err.kind() != io::ErrorKind::WouldBlock {
                return Err(format!("flock({}) failed: {err}", lock_path.display()));
            }
            drop(lock_file);

            // Another live primary holds the lock; connect and forward our request.
            match send_to_primary(sock_path, request) {
                Ok(()) => return Ok(AcquireOutcome::Forwarded),
                Err(ClientError::PrimaryGone) => continue,
                Err(ClientError::Failed(e)) => return Err(e),
            }
        }

        Err("failed to acquire or contact primary instance after retries".into())
    }

    fn server_loop(
        listener: UnixListener,
        sock_path: PathBuf,
        shutdown: Arc<AtomicBool>,
        on_request: Arc<dyn Fn(IncomingRequest) + Send + Sync>,
    ) {
        for incoming in listener.incoming() {
            if shutdown.load(Ordering::Acquire) {
                break;
            }
            let Ok(mut stream) = incoming else { continue };
            let _ = stream.set_read_timeout(Some(IO_TIMEOUT));
            let _ = stream.set_write_timeout(Some(IO_TIMEOUT));
            if let Ok(req) = read_frame_from(&mut stream) {
                on_request(req);
                if write_ack_to(&mut stream).is_ok() {
                    let _ = stream.set_read_timeout(Some(Duration::from_millis(500)));
                    let mut dummy = [0u8; 1];
                    let _ = stream.read(&mut dummy);
                }
            }
        }
        drop(listener);
        let _ = fs::remove_file(&sock_path);
    }

    enum ClientError {
        PrimaryGone,
        Failed(String),
    }

    fn send_to_primary(sock_path: &Path, request: &IncomingRequest) -> Result<(), ClientError> {
        let frame = encode_frame(request).map_err(ClientError::Failed)?;
        let deadline = Instant::now() + CONNECT_DEADLINE;
        let mut stream = loop {
            match UnixStream::connect(sock_path) {
                Ok(s) => break s,
                Err(e)
                    if matches!(
                        e.kind(),
                        io::ErrorKind::NotFound | io::ErrorKind::ConnectionRefused
                    ) =>
                {
                    if Instant::now() >= deadline {
                        return Err(ClientError::PrimaryGone);
                    }
                    std::thread::sleep(Duration::from_millis(20));
                }
                Err(e) => return Err(ClientError::Failed(format!("connect {}: {e}", sock_path.display()))),
            }
        };
        let _ = stream.set_read_timeout(Some(IO_TIMEOUT));
        let _ = stream.set_write_timeout(Some(IO_TIMEOUT));
        stream
            .write_all(&frame)
            .and_then(|_| stream.flush())
            .map_err(|e| ClientError::Failed(format!("write IPC frame: {e}")))?;
        let mut ack = [0u8; FRAME_ACK.len()];
        stream
            .read_exact(&mut ack)
            .map_err(|e| ClientError::Failed(format!("read IPC ACK: {e}")))?;
        if &ack != FRAME_ACK {
            return Err(ClientError::Failed("unexpected IPC ACK from primary".into()));
        }
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use std::io::Cursor;
    use std::sync::{Arc, Condvar, Mutex};
    use std::time::{Duration, Instant};

    use super::*;

    fn wait_until<T>(
        shared: &Arc<(Mutex<Vec<T>>, Condvar)>,
        want: usize,
        timeout: Duration,
    ) -> Vec<T>
    where
        T: Clone,
    {
        let deadline = Instant::now() + timeout;
        let (lock, cv) = &**shared;
        let mut guard = lock.lock().unwrap();
        while guard.len() < want {
            let now = Instant::now();
            if now >= deadline {
                break;
            }
            let (g, _) = cv.wait_timeout(guard, deadline - now).unwrap();
            guard = g;
        }
        guard.clone()
    }

    #[test]
    fn frame_roundtrip_handles_multiple_unicode_paths_and_empty_activation() {
        let req = IncomingRequest {
            paths: vec![
                r"C:\Users\luca\Documenti\Contratto 2026 già firmato.pdf".into(),
                "/tmp/with spaces & accents/résumé.pdf".into(),
            ],
            activate: true,
        };
        let bytes = encode_frame(&req).expect("encode");
        let decoded = read_frame_from(&mut Cursor::new(bytes)).expect("decode");
        assert_eq!(decoded, req);

        let focus_only = IncomingRequest {
            paths: Vec::new(),
            activate: true,
        };
        let bytes = encode_frame(&focus_only).expect("encode focus-only");
        let decoded = read_frame_from(&mut Cursor::new(bytes)).expect("decode focus-only");
        assert_eq!(decoded, focus_only);

        let mut ack_buf = Vec::new();
        write_ack_to(&mut ack_buf).unwrap();
        assert_eq!(ack_buf, FRAME_ACK);
    }

    #[test]
    fn frame_rejects_bad_magic_and_oversized_length() {
        let mut bad = b"NOTFPDF1".to_vec();
        bad.extend_from_slice(&5u32.to_le_bytes());
        assert!(read_frame_from(&mut Cursor::new(bad)).is_err());

        let mut huge = FRAME_MAGIC.to_vec();
        huge.extend_from_slice(&((MAX_FRAME_BYTES as u32) + 1).to_le_bytes());
        assert!(read_frame_from(&mut Cursor::new(huge)).is_err());
    }

    #[test]
    fn excludes_cli_snap_and_scene_modes_from_single_instance() {
        let s = |xs: &[&str]| xs.iter().map(|x| x.to_string()).collect::<Vec<_>>();
        assert!(should_use_single_instance(&s(&[])));
        assert!(should_use_single_instance(&s(&["a.pdf"])));
        assert!(should_use_single_instance(&s(&["a.pdf", "b.pdf"])));
        assert!(should_use_single_instance(&s(&["--size", "1280x720", "a.pdf"])));

        assert!(!should_use_single_instance(&s(&["--snap", "out.png"])));
        assert!(!should_use_single_instance(&s(&["--snap=out.png", "a.pdf"])));
        assert!(!should_use_single_instance(&s(&["--scene", "home"])));
        assert!(!should_use_single_instance(&s(&["--scene=diag", "--snap", "d.png"])));
        assert!(!should_use_single_instance(&s(&["--info", "a.pdf"])));
        assert!(!should_use_single_instance(&s(&["--bench"])));
        assert!(!should_use_single_instance(&s(&["--register-default", "--no-settings"])));
        assert!(!should_use_single_instance(&s(&["--help"])));
    }

    #[test]
    fn forwards_multiple_pdfs_and_empty_activation_to_primary() {
        let ep = Endpoint::for_test("multi-forward");
        let received: Arc<(Mutex<Vec<IncomingRequest>>, Condvar)> =
            Arc::new((Mutex::new(Vec::new()), Condvar::new()));

        let rx = received.clone();
        let initial = IncomingRequest {
            paths: vec!["first.pdf".into()],
            activate: true,
        };
        let primary = match acquire_at(ep.clone(), &initial, move |req| {
            let (lock, cv) = &*rx;
            lock.lock().unwrap().push(req);
            cv.notify_all();
        })
        .expect("acquire primary")
        {
            AcquireOutcome::Primary(g) => g,
            AcquireOutcome::Forwarded => panic!("first instance should be primary"),
        };

        // Secondary #1 forwards two PDFs.
        let req1 = IncomingRequest {
            paths: vec!["/docs/second.pdf".into(), "/docs/third già.pdf".into()],
            activate: true,
        };
        let out1 = acquire_at(ep.clone(), &req1, |_| {}).expect("forward #1");
        assert!(matches!(out1, AcquireOutcome::Forwarded));

        // Secondary #2 launches with no PDFs (focus-only).
        let req2 = IncomingRequest {
            paths: Vec::new(),
            activate: true,
        };
        let out2 = acquire_at(ep.clone(), &req2, |_| {}).expect("forward #2");
        assert!(matches!(out2, AcquireOutcome::Forwarded));

        let got = wait_until(&received, 2, Duration::from_secs(3));
        assert_eq!(got, vec![req1, req2]);

        drop(primary);
    }

    #[test]
    fn concurrent_secondary_burst_delivers_all_pdfs_without_loss() {
        let ep = Endpoint::for_test("concurrent-burst");
        let received: Arc<(Mutex<Vec<IncomingRequest>>, Condvar)> =
            Arc::new((Mutex::new(Vec::new()), Condvar::new()));

        let rx = received.clone();
        let primary = match acquire_at(
            ep.clone(),
            &IncomingRequest { paths: Vec::new(), activate: true },
            move |req| {
                let (lock, cv) = &*rx;
                lock.lock().unwrap().push(req);
                cv.notify_all();
            },
        )
        .expect("acquire primary")
        {
            AcquireOutcome::Primary(g) => g,
            AcquireOutcome::Forwarded => panic!("expected primary"),
        };

        let n = 8usize;
        let handles: Vec<_> = (0..n)
            .map(|i| {
                let ep = ep.clone();
                std::thread::spawn(move || {
                    let req = IncomingRequest {
                        paths: vec![format!("batch-{i}.pdf")],
                        activate: true,
                    };
                    let out = acquire_at(ep, &req, |_| {}).expect("forward in burst");
                    assert!(matches!(out, AcquireOutcome::Forwarded));
                })
            })
            .collect();
        for h in handles {
            h.join().unwrap();
        }

        let got = wait_until(&received, n, Duration::from_secs(4));
        let mut names: Vec<String> = got.into_iter().flat_map(|r| r.paths).collect();
        names.sort();
        let expected: Vec<String> = (0..n).map(|i| format!("batch-{i}.pdf")).collect();
        assert_eq!(names, expected);

        drop(primary);
    }

    #[test]
    fn recovers_after_primary_exits_or_leaves_stale_socket() {
        let ep = Endpoint::for_test("stale-recovery");

        // On Unix, simulate a crashed primary that left a stale socket file behind without a live lock.
        #[cfg(unix)]
        {
            std::fs::write(ep.socket_path(), b"stale-socket-file").expect("plant stale socket");
            assert!(ep.socket_path().exists());
        }

        // First primary must recover cleanly and take ownership.
        let primary1 = match acquire_at(
            ep.clone(),
            &IncomingRequest { paths: Vec::new(), activate: true },
            |_| {},
        )
        .expect("acquire primary 1")
        {
            AcquireOutcome::Primary(g) => g,
            AcquireOutcome::Forwarded => panic!("expected primary 1 to recover stale endpoint"),
        };
        drop(primary1);

        // After primary 1 exits, a subsequent launch must become the new primary and accept clients.
        let received: Arc<(Mutex<Vec<IncomingRequest>>, Condvar)> =
            Arc::new((Mutex::new(Vec::new()), Condvar::new()));
        let rx = received.clone();
        let primary2 = match acquire_at(
            ep.clone(),
            &IncomingRequest { paths: Vec::new(), activate: true },
            move |req| {
                let (lock, cv) = &*rx;
                lock.lock().unwrap().push(req);
                cv.notify_all();
            },
        )
        .expect("acquire primary 2")
        {
            AcquireOutcome::Primary(g) => g,
            AcquireOutcome::Forwarded => panic!("expected primary 2 after primary 1 dropped"),
        };

        let req = IncomingRequest {
            paths: vec!["after-recovery.pdf".into()],
            activate: true,
        };
        let out = acquire_at(ep, &req, |_| {}).expect("forward to primary 2");
        assert!(matches!(out, AcquireOutcome::Forwarded));

        let got = wait_until(&received, 1, Duration::from_secs(3));
        assert_eq!(got, vec![req]);

        drop(primary2);
    }

    #[test]
    fn resolves_relative_and_file_url_launch_paths() {
        let cwd = std::env::current_dir().unwrap();
        let file_url = if cfg!(windows) {
            "file:///C:/Users/luca/Contratto%202026%20gi%C3%A0.pdf"
        } else {
            "file:///Users/luca/Contratto%202026%20gi%C3%A0.pdf"
        };
        let resolved = resolve_launch_paths(&[
            "Cargo.toml".into(),
            "   ".into(),
            file_url.into(),
        ]);
        assert_eq!(resolved.len(), 2);
        assert!(Path::new(&resolved[0]).is_absolute(), "got {}", resolved[0]);
        assert!(resolved[0].ends_with("Cargo.toml"));
        assert_eq!(
            cwd.join("Cargo.toml").file_name(),
            Path::new(&resolved[0]).file_name()
        );
        let expected_url_path = if cfg!(windows) {
            "C:/Users/luca/Contratto 2026 gi\u{E0}.pdf"
        } else {
            "/Users/luca/Contratto 2026 gi\u{E0}.pdf"
        };
        assert_eq!(resolved[1], expected_url_path);
    }
}
