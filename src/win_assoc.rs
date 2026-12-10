//! Windows per-user `.pdf` file-association registration (no external crates).
//!
//! Registers FPDF cleanly under `HKCU\Software\Classes`, `HKCU\Software\FPDF\Capabilities`,
//! and `HKCU\Software\RegisteredApplications` so Windows Explorer, "Open With", and Settings ->
//! Default Apps recognize FPDF with its embedded icon and friendly name.
//!
//! Note: Windows 10/11 protects the active `.pdf` `UserChoice` association from silent overrides.
//! After registering, we open Windows Default Apps directly to FPDF's settings page so the
//! user can confirm "Imposta come predefinita" with a single click.

use std::path::Path;

pub const PROG_ID: &str = "FPDF.Document";
#[cfg(windows)]
pub const APP_NAME: &str = "FPDF";
#[cfg(windows)]
pub const APP_DESCRIPTION: &str = "Visualizzatore PDF nativo veloce";
#[cfg(windows)]
pub const FILE_TYPE_NAME: &str = "Documento PDF";
#[cfg(windows)]
pub const CAPABILITIES_KEY: &str = r"Software\FPDF\Capabilities";

/// Formats the `DefaultIcon` registry value (`<exe>,0`).
#[cfg(any(windows, test))]
pub fn format_icon_location(exe: &Path) -> String {
    format!("{},0", exe.to_string_lossy().replace('/', "\\"))
}

/// Formats the `shell\open\command` registry value (`"<exe>" "%1"`).
#[cfg(any(windows, test))]
pub fn format_open_command(exe: &Path) -> String {
    format!("\"{}\" \"%1\"", exe.to_string_lossy().replace('/', "\\"))
}

#[cfg(windows)]
mod win {
    use std::ffi::c_void;
    use std::path::Path;

    use super::{
        APP_DESCRIPTION, APP_NAME, CAPABILITIES_KEY, FILE_TYPE_NAME, PROG_ID, format_icon_location,
        format_open_command,
    };

    const HKEY_CURRENT_USER: isize = 0x8000_0001u32 as isize;
    const KEY_SET_VALUE: u32 = 0x0002;
    const KEY_WRITE: u32 = 0x20006;
    const REG_NONE: u32 = 0;
    const REG_SZ: u32 = 1;
    const RRF_RT_REG_SZ: u32 = 0x0000_0002;
    const ERROR_SUCCESS: i32 = 0;
    const ERROR_FILE_NOT_FOUND: i32 = 2;

    const SHCNE_ASSOCCHANGED: i32 = 0x0800_0000;
    const SHCNF_IDLIST: u32 = 0x0000;

    #[link(name = "advapi32")]
    extern "system" {
        fn RegCreateKeyExW(
            hkey: isize,
            lp_sub_key: *const u16,
            reserved: u32,
            lp_class: *const u16,
            dw_options: u32,
            sam_desired: u32,
            lp_security_attributes: *const c_void,
            phk_result: *mut isize,
            lpdw_disposition: *mut u32,
        ) -> i32;
        fn RegOpenKeyExW(
            hkey: isize,
            lp_sub_key: *const u16,
            ul_options: u32,
            sam_desired: u32,
            phk_result: *mut isize,
        ) -> i32;
        fn RegSetValueExW(
            hkey: isize,
            lp_value_name: *const u16,
            reserved: u32,
            dw_type: u32,
            lp_data: *const u8,
            cb_data: u32,
        ) -> i32;
        fn RegDeleteValueW(hkey: isize, lp_value_name: *const u16) -> i32;
        fn RegDeleteTreeW(hkey: isize, lp_sub_key: *const u16) -> i32;
        fn RegCloseKey(hkey: isize) -> i32;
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
        fn SHChangeNotify(w_event_id: i32, u_flags: u32, dw_item1: *const c_void, dw_item2: *const c_void);
        fn ShellExecuteW(
            hwnd: isize,
            lp_operation: *const u16,
            lp_file: *const u16,
            lp_parameters: *const u16,
            lp_directory: *const u16,
            n_show_cmd: i32,
        ) -> isize;
    }

    fn wide(s: &str) -> Vec<u16> {
        s.encode_utf16().chain(std::iter::once(0)).collect()
    }

    struct RegKey(isize);

    impl RegKey {
        fn create_hkcu(sub_key: &str) -> Result<Self, String> {
            let sub = wide(sub_key);
            let mut handle: isize = 0;
            // SAFETY: NUL-terminated UTF-16 subkey and valid out handle pointer.
            let rc = unsafe {
                RegCreateKeyExW(
                    HKEY_CURRENT_USER,
                    sub.as_ptr(),
                    0,
                    std::ptr::null(),
                    0,
                    KEY_WRITE,
                    std::ptr::null(),
                    &mut handle,
                    std::ptr::null_mut(),
                )
            };
            if rc != ERROR_SUCCESS {
                return Err(format!("impossibile creare HKCU\\{sub_key} (codice Windows {rc})"));
            }
            Ok(Self(handle))
        }

        fn open_hkcu_write(sub_key: &str) -> Option<Self> {
            let sub = wide(sub_key);
            let mut handle: isize = 0;
            // SAFETY: NUL-terminated UTF-16 subkey and valid out handle pointer.
            let rc = unsafe { RegOpenKeyExW(HKEY_CURRENT_USER, sub.as_ptr(), 0, KEY_SET_VALUE, &mut handle) };
            (rc == ERROR_SUCCESS).then_some(Self(handle))
        }

        fn set_sz(&self, name: Option<&str>, value: &str) -> Result<(), String> {
            let wname = name.map(wide);
            let wval = wide(value);
            let ptr = wname.as_ref().map_or(std::ptr::null(), |v| v.as_ptr());
            let bytes = (wval.len() * std::mem::size_of::<u16>()) as u32;
            // SAFETY: valid HKEY and NUL-terminated UTF-16 buffers.
            let rc = unsafe { RegSetValueExW(self.0, ptr, 0, REG_SZ, wval.as_ptr() as *const u8, bytes) };
            if rc != ERROR_SUCCESS {
                return Err(format!("impossibile scrivere il valore {:?} (codice Windows {rc})", name.unwrap_or("(Default)")));
            }
            Ok(())
        }

        fn set_none(&self, name: &str) -> Result<(), String> {
            let wname = wide(name);
            // SAFETY: valid HKEY and NUL-terminated UTF-16 name with zero-byte REG_NONE payload.
            let rc = unsafe { RegSetValueExW(self.0, wname.as_ptr(), 0, REG_NONE, std::ptr::null(), 0) };
            if rc != ERROR_SUCCESS {
                return Err(format!("impossibile scrivere il valore {name} (codice Windows {rc})"));
            }
            Ok(())
        }

        fn delete_value(&self, name: &str) {
            let wname = wide(name);
            // SAFETY: valid HKEY and NUL-terminated UTF-16 name.
            unsafe {
                let _ = RegDeleteValueW(self.0, wname.as_ptr());
            }
        }
    }

    impl Drop for RegKey {
        fn drop(&mut self) {
            // SAFETY: handle was returned by RegCreateKeyExW/RegOpenKeyExW.
            unsafe {
                RegCloseKey(self.0);
            }
        }
    }

    fn delete_tree_hkcu(sub_key: &str) -> Result<(), String> {
        let sub = wide(sub_key);
        // SAFETY: NUL-terminated UTF-16 subkey.
        let rc = unsafe { RegDeleteTreeW(HKEY_CURRENT_USER, sub.as_ptr()) };
        if rc != ERROR_SUCCESS && rc != ERROR_FILE_NOT_FOUND {
            return Err(format!("impossibile rimuovere HKCU\\{sub_key} (codice Windows {rc})"));
        }
        Ok(())
    }

    fn read_hkcu_sz(sub_key: &str, value_name: &str) -> Option<String> {
        let sub = wide(sub_key);
        let val = wide(value_name);
        let mut size: u32 = 0;
        // SAFETY: querying required byte length with null output buffer.
        let rc = unsafe {
            RegGetValueW(
                HKEY_CURRENT_USER,
                sub.as_ptr(),
                val.as_ptr(),
                RRF_RT_REG_SZ,
                std::ptr::null_mut(),
                std::ptr::null_mut(),
                &mut size,
            )
        };
        if rc != ERROR_SUCCESS || size < 2 {
            return None;
        }
        let mut buf = vec![0u16; (size as usize).div_ceil(2)];
        // SAFETY: `buf` is large enough for `size` bytes.
        let rc = unsafe {
            RegGetValueW(
                HKEY_CURRENT_USER,
                sub.as_ptr(),
                val.as_ptr(),
                RRF_RT_REG_SZ,
                std::ptr::null_mut(),
                buf.as_mut_ptr() as *mut c_void,
                &mut size,
            )
        };
        if rc != ERROR_SUCCESS {
            return None;
        }
        let len = buf.iter().position(|&c| c == 0).unwrap_or(buf.len());
        Some(String::from_utf16_lossy(&buf[..len]))
    }

    pub fn notify_shell_associations() {
        // SAFETY: standard Win32 shell notification with null items.
        unsafe {
            SHChangeNotify(SHCNE_ASSOCCHANGED, SHCNF_IDLIST, std::ptr::null(), std::ptr::null());
        }
    }

    pub fn register_pdf_association(exe: &Path) -> Result<(), String> {
        let abs_exe = std::fs::canonicalize(exe).unwrap_or_else(|_| exe.to_path_buf());
        // Strip Win32 extended-length prefix `\\?\` so Explorer and ShellExecute accept the path cleanly.
        let clean_str = abs_exe.to_string_lossy();
        let clean_exe = Path::new(clean_str.strip_prefix(r"\\?\").unwrap_or(&clean_str));
        let exe_name = clean_exe
            .file_name()
            .and_then(|n| n.to_str())
            .unwrap_or("fpdf.exe");
        let icon = format_icon_location(clean_exe);
        let cmd = format_open_command(clean_exe);

        // 1. ProgID: HKCU\Software\Classes\FPDF.Document
        let prog_root = format!(r"Software\Classes\{PROG_ID}");
        let k = RegKey::create_hkcu(&prog_root)?;
        k.set_sz(None, FILE_TYPE_NAME)?;
        k.set_sz(Some("FriendlyTypeName"), FILE_TYPE_NAME)?;
        RegKey::create_hkcu(&format!(r"{prog_root}\DefaultIcon"))?.set_sz(None, &icon)?;
        let open_k = RegKey::create_hkcu(&format!(r"{prog_root}\shell\open"))?;
        open_k.set_sz(None, "Apri con FPDF")?;
        open_k.set_sz(Some("Icon"), &icon)?;
        RegKey::create_hkcu(&format!(r"{prog_root}\shell\open\command"))?.set_sz(None, &cmd)?;

        // 2. Applications\<exe_name> for "Open With" dialog
        let app_root = format!(r"Software\Classes\Applications\{exe_name}");
        let ak = RegKey::create_hkcu(&app_root)?;
        ak.set_sz(Some("FriendlyAppName"), APP_NAME)?;
        RegKey::create_hkcu(&format!(r"{app_root}\DefaultIcon"))?.set_sz(None, &icon)?;
        RegKey::create_hkcu(&format!(r"{app_root}\SupportedTypes"))?.set_sz(Some(".pdf"), "")?;
        let app_open = RegKey::create_hkcu(&format!(r"{app_root}\shell\open"))?;
        app_open.set_sz(None, "Apri con FPDF")?;
        app_open.set_sz(Some("Icon"), &icon)?;
        RegKey::create_hkcu(&format!(r"{app_root}\shell\open\command"))?.set_sz(None, &cmd)?;

        // 3. .pdf\OpenWithProgids
        RegKey::create_hkcu(r"Software\Classes\.pdf\OpenWithProgids")?.set_none(PROG_ID)?;

        // 4. Default Programs Capabilities + RegisteredApplications
        let cap = RegKey::create_hkcu(CAPABILITIES_KEY)?;
        cap.set_sz(Some("ApplicationName"), APP_NAME)?;
        cap.set_sz(Some("ApplicationDescription"), APP_DESCRIPTION)?;
        cap.set_sz(Some("ApplicationIcon"), &icon)?;
        RegKey::create_hkcu(&format!(r"{CAPABILITIES_KEY}\FileAssociations"))?.set_sz(Some(".pdf"), PROG_ID)?;

        RegKey::create_hkcu(r"Software\RegisteredApplications")?.set_sz(Some(APP_NAME), CAPABILITIES_KEY)?;

        notify_shell_associations();
        Ok(())
    }

    pub fn unregister_pdf_association() -> Result<(), String> {
        delete_tree_hkcu(&format!(r"Software\Classes\{PROG_ID}"))?;
        delete_tree_hkcu(r"Software\Classes\Applications\fpdf.exe")?;
        delete_tree_hkcu(r"Software\FPDF")?;
        if let Some(k) = RegKey::open_hkcu_write(r"Software\Classes\.pdf\OpenWithProgids") {
            k.delete_value(PROG_ID);
        }
        if let Some(k) = RegKey::open_hkcu_write(r"Software\RegisteredApplications") {
            k.delete_value(APP_NAME);
        }
        notify_shell_associations();
        Ok(())
    }

    /// Reads the currently active Windows `.pdf` handler ProgID, checking Windows 11 24H2+
    /// `UserChoiceLatest\ProgId` first and falling back to `UserChoice`.
    pub fn current_pdf_default_progid() -> Option<String> {
        read_hkcu_sz(
            r"Software\Microsoft\Windows\CurrentVersion\Explorer\FileExts\.pdf\UserChoiceLatest\ProgId",
            "ProgId",
        )
        .or_else(|| {
            read_hkcu_sz(
                r"Software\Microsoft\Windows\CurrentVersion\Explorer\FileExts\.pdf\UserChoice",
                "ProgId",
            )
        })
    }

    /// Opens Windows Settings -> Default Apps directly on FPDF's entry.
    pub fn open_default_apps_settings() -> bool {
        let op = wide("open");
        let uri = wide("ms-settings:defaultapps?registeredAppUser=FPDF");
        // SAFETY: NUL-terminated UTF-16 strings; SW_SHOWNORMAL = 1.
        let rc = unsafe { ShellExecuteW(0, op.as_ptr(), uri.as_ptr(), std::ptr::null(), std::ptr::null(), 1) };
        rc > 32
    }
}

#[cfg(windows)]
pub use win::{
    current_pdf_default_progid, open_default_apps_settings, register_pdf_association,
    unregister_pdf_association,
};

#[cfg(not(windows))]
pub fn register_pdf_association(_exe: &Path) -> Result<(), String> {
    Err("la registrazione come app predefinita PDF è supportata solo su Windows".into())
}

#[cfg(not(windows))]
pub fn unregister_pdf_association() -> Result<(), String> {
    Err("la rimozione della registrazione PDF è supportata solo su Windows".into())
}

#[cfg(not(windows))]
pub fn current_pdf_default_progid() -> Option<String> {
    None
}

#[cfg(not(windows))]
pub fn open_default_apps_settings() -> bool {
    false
}

pub fn is_default_pdf_app() -> bool {
    current_pdf_default_progid().as_deref() == Some(PROG_ID)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn formats_icon_and_open_command_cleanly() {
        let exe = Path::new(r"C:\Users\luca\AppData\Local\Programs\fpdf\fpdf.exe");
        assert_eq!(
            format_icon_location(exe),
            r"C:\Users\luca\AppData\Local\Programs\fpdf\fpdf.exe,0"
        );
        assert_eq!(
            format_open_command(exe),
            "\"C:\\Users\\luca\\AppData\\Local\\Programs\\fpdf\\fpdf.exe\" \"%1\""
        );
    }
}
