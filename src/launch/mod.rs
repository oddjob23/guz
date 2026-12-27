//! Win32 target launching (Shell + UWP AUMID), Explorer reveal, and clipboard copy.

use std::mem::size_of;
use std::thread;
use std::time::Duration;

use windows::Win32::Foundation::{GlobalFree, HANDLE, HWND};
use windows::Win32::System::Com::{CLSCTX_LOCAL_SERVER, CoCreateInstance};
use windows::Win32::System::DataExchange::{
    CloseClipboard, EmptyClipboard, OpenClipboard, SetClipboardData,
};
use windows::Win32::System::Memory::{GMEM_MOVEABLE, GlobalAlloc, GlobalLock, GlobalUnlock};
use windows::Win32::UI::Shell::{
    AO_NONE, ApplicationActivationManager, FO_DELETE, FOF_ALLOWUNDO, FOF_NOCONFIRMATION,
    FOF_NOERRORUI, FOF_SILENT, IApplicationActivationManager, ILCreateFromPathW, ILFree,
    SEE_MASK_FLAG_NO_UI, SEE_MASK_UNICODE, SHELLEXECUTEINFOW, SHFILEOPSTRUCTW, SHFileOperationW,
    SHOpenFolderAndSelectItems, ShellExecuteExW,
};
use windows::Win32::UI::WindowsAndMessaging::SW_SHOWNORMAL;
use windows::core::PCWSTR;

use crate::indexer::{lnk::ComGuard, to_wide};

const CF_UNICODETEXT: u32 = 13;

/// Launches a Win32 executable/file via `ShellExecuteExW` or a UWP/MSIX app via
/// `IApplicationActivationManager::ActivateApplication`.
pub fn launch_target(
    target: &str,
    args: Option<&str>,
    working_dir: Option<&str>,
    elevated: bool,
    aumid: Option<&str>,
) -> Result<(), String> {
    if let Some(app_id) = aumid.map(str::trim).filter(|s| !s.is_empty()) {
        return launch_uwp_aumid(app_id, args);
    }

    let target = target.trim();
    if target.is_empty() {
        return Err("Target path is empty.".to_string());
    }

    shell_execute(target, args, working_dir, elevated)
}

fn launch_uwp_aumid(aumid: &str, args: Option<&str>) -> Result<(), String> {
    let _com = ComGuard::init_sta();
    let mgr: IApplicationActivationManager = unsafe {
        CoCreateInstance(&ApplicationActivationManager, None, CLSCTX_LOCAL_SERVER)
    }
    .map_err(|e| format!("Failed to create ApplicationActivationManager: {e}"))?;

    let aumid_w = to_wide(aumid);
    let args_w = args.filter(|s| !s.is_empty()).map(to_wide);
    let args_ptr = args_w
        .as_ref()
        .map(|w| PCWSTR::from_raw(w.as_ptr()))
        .unwrap_or_else(PCWSTR::null);

    unsafe {
        mgr.ActivateApplication(PCWSTR::from_raw(aumid_w.as_ptr()), args_ptr, AO_NONE)
    }
    .map(|_pid| ())
    .map_err(|e| format!("Failed to activate '{aumid}': {e}"))
}

fn shell_execute(
    target: &str,
    args: Option<&str>,
    working_dir: Option<&str>,
    elevated: bool,
) -> Result<(), String> {
    let verb_w = to_wide(if elevated { "runas" } else { "open" });
    let file_w = to_wide(target);
    let args_w = args.filter(|s| !s.is_empty()).map(to_wide);
    let dir_w = working_dir.filter(|s| !s.is_empty()).map(to_wide);

    let mut info = SHELLEXECUTEINFOW {
        cbSize: size_of::<SHELLEXECUTEINFOW>() as u32,
        fMask: if elevated {
            SEE_MASK_UNICODE
        } else {
            SEE_MASK_UNICODE | SEE_MASK_FLAG_NO_UI
        },
        lpVerb: PCWSTR::from_raw(verb_w.as_ptr()),
        lpFile: PCWSTR::from_raw(file_w.as_ptr()),
        lpParameters: args_w
            .as_ref()
            .map(|w| PCWSTR::from_raw(w.as_ptr()))
            .unwrap_or_else(PCWSTR::null),
        lpDirectory: dir_w
            .as_ref()
            .map(|w| PCWSTR::from_raw(w.as_ptr()))
            .unwrap_or_else(PCWSTR::null),
        nShow: SW_SHOWNORMAL.0,
        ..Default::default()
    };

    unsafe { ShellExecuteExW(&mut info) }
        .map_err(|e| format!("Failed to launch '{target}': {e}"))
}

/// Opens File Explorer with `path` selected using `SHOpenFolderAndSelectItems`,
/// falling back to `explorer.exe /select,"<path>"` when needed.
pub fn reveal_in_explorer(path: &str) -> Result<(), String> {
    let trimmed = path.trim();
    if trimmed.is_empty() {
        return Err("Cannot reveal an empty path.".to_string());
    }

    let _com = ComGuard::init_sta();
    let wide = to_wide(trimmed);
    let pidl = unsafe { ILCreateFromPathW(PCWSTR::from_raw(wide.as_ptr())) };
    if !pidl.is_null() {
        let res = unsafe { SHOpenFolderAndSelectItems(pidl, None, 0) };
        unsafe { ILFree(Some(pidl)) };
        if res.is_ok() {
            return Ok(());
        }
    }

    let arg = format!("/select,\"{trimmed}\"");
    shell_execute("explorer.exe", Some(&arg), None, false)
}

struct ClipboardGuard;

impl Drop for ClipboardGuard {
    fn drop(&mut self) {
        unsafe {
            let _ = CloseClipboard();
        }
    }
}

/// Copies UTF-8 text to the Windows clipboard as `CF_UNICODETEXT`.
pub fn copy_text_to_clipboard(hwnd: Option<HWND>, text: &str) -> Result<(), String> {
    let wide = to_wide(text);
    let byte_len = wide.len().checked_mul(2).ok_or("Clipboard text too large.")?;

    let mut opened = false;
    for attempt in 0..3 {
        if unsafe { OpenClipboard(hwnd) }.is_ok() {
            opened = true;
            break;
        }
        if attempt < 2 {
            thread::sleep(Duration::from_millis(5));
        }
    }
    if !opened {
        return Err("Clipboard is currently locked by another application.".to_string());
    }
    let _guard = ClipboardGuard;

    unsafe { EmptyClipboard() }.map_err(|e| format!("Failed to empty clipboard: {e}"))?;

    let hmem = unsafe { GlobalAlloc(GMEM_MOVEABLE, byte_len) }
        .map_err(|e| format!("Failed to allocate clipboard memory: {e}"))?;

    let locked = unsafe { GlobalLock(hmem) };
    if locked.is_null() {
        unsafe {
            let _ = GlobalFree(Some(hmem));
        }
        return Err("Failed to lock clipboard memory.".to_string());
    }

    unsafe {
        std::ptr::copy_nonoverlapping(wide.as_ptr() as *const u8, locked as *mut u8, byte_len);
        let _ = GlobalUnlock(hmem);
    }

    if let Err(e) = unsafe { SetClipboardData(CF_UNICODETEXT, Some(HANDLE(hmem.0))) }
    {
        unsafe {
            let _ = GlobalFree(Some(hmem));
        }
        return Err(format!("Failed to set clipboard data: {e}"));
    }

    // Clipboard now owns `hmem`; do not free it.
    Ok(())
}

/// Validates that a path is safe to send to the Recycle Bin (never drive roots or OS roots).
pub fn is_safe_recycle_path(raw_path: &str) -> bool {
    let trimmed = raw_path.trim().trim_matches('"');
    if trimmed.is_empty() || trimmed.to_ascii_lowercase().starts_with("shell:") {
        return false;
    }
    let norm = trimmed.replace('/', "\\");
    let stripped = norm.trim_end_matches('\\');
    if stripped.len() <= 2 && stripped.ends_with(':') {
        return false; // Drive root like C:\
    }
    let lower = stripped.to_ascii_lowercase();
    let blocked_exact = [
        "c:\\windows",
        "c:\\program files",
        "c:\\program files (x86)",
        "c:\\programdata",
        "c:\\users",
    ];
    if blocked_exact.contains(&lower.as_str()) {
        return false;
    }
    true
}

/// Safely moves a file or shortcut to the Windows Recycle Bin (`FOF_ALLOWUNDO`).
pub fn move_to_recycle_bin(path: &str) -> Result<(), String> {
    if !is_safe_recycle_path(path) {
        return Err("Refusing to delete protected or empty path.".to_string());
    }
    let norm = path.trim().trim_matches('"').replace('/', "\\");
    if !std::path::Path::new(&norm).exists() {
        return Err("File no longer exists.".to_string());
    }

    // SHFileOperationW requires a double-NUL-terminated UTF-16 string.
    let mut wide: Vec<u16> = norm.encode_utf16().collect();
    wide.push(0);
    wide.push(0);

    let mut op = SHFILEOPSTRUCTW {
        hwnd: HWND::default(),
        wFunc: FO_DELETE,
        pFrom: PCWSTR::from_raw(wide.as_ptr()),
        pTo: PCWSTR::null(),
        fFlags: (FOF_ALLOWUNDO | FOF_NOCONFIRMATION | FOF_SILENT | FOF_NOERRORUI).0 as u16,
        fAnyOperationsAborted: false.into(),
        hNameMappings: std::ptr::null_mut(),
        lpszProgressTitle: PCWSTR::null(),
    };

    let res = unsafe { SHFileOperationW(&mut op) };
    if res != 0 {
        return Err(format!("Recycle Bin operation failed (code {res})."));
    }
    if op.fAnyOperationsAborted.as_bool() {
        return Err("Delete aborted.".to_string());
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn recycle_path_safety_guard() {
        assert!(!is_safe_recycle_path(""));
        assert!(!is_safe_recycle_path("C:\\"));
        assert!(!is_safe_recycle_path("C:\\Windows"));
        assert!(!is_safe_recycle_path("C:\\Program Files"));
        assert!(!is_safe_recycle_path("C:\\Users"));
        assert!(!is_safe_recycle_path("shell:AppsFolder\\Foo!App"));
        assert!(is_safe_recycle_path("C:\\Users\\milos-dev\\Downloads\\old_notes.txt"));
        assert!(is_safe_recycle_path("C:\\ProgramData\\Microsoft\\Windows\\Start Menu\\Programs\\Broken.lnk"));
    }
}
