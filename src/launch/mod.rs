//! Win32 target launching (Shell + UWP AUMID), Explorer reveal, foreground focus handoff,
//! Recycle Bin deletion, and clipboard copy.

use std::ffi::c_void;
use std::mem::size_of;
use std::path::Path;
use std::thread;
use std::time::{Duration, Instant};

use windows::Win32::Foundation::{CloseHandle, GlobalFree, HANDLE, HWND, LPARAM, WAIT_OBJECT_0};
use windows::Win32::Graphics::Dwm::{DWMWA_CLOAKED, DwmGetWindowAttribute};
use windows::Win32::System::Com::{CLSCTX_LOCAL_SERVER, CoCreateInstance};
use windows::Win32::System::DataExchange::{
    CloseClipboard, EmptyClipboard, OpenClipboard, SetClipboardData,
};
use windows::Win32::System::Memory::{GMEM_MOVEABLE, GlobalAlloc, GlobalLock, GlobalUnlock};
use windows::Win32::System::Threading::{
    AttachThreadInput, GetCurrentProcessId, GetCurrentThreadId, GetProcessId, OpenProcess,
    PROCESS_NAME_WIN32, PROCESS_QUERY_LIMITED_INFORMATION, QueryFullProcessImageNameW,
    WaitForSingleObject,
};
use windows::Win32::UI::Shell::{
    AO_NONE, ApplicationActivationManager, FO_DELETE, FOF_ALLOWUNDO, FOF_NOCONFIRMATION,
    FOF_NOERRORUI, FOF_SILENT, IApplicationActivationManager, ILCreateFromPathW, ILFree,
    SEE_MASK_FLAG_NO_UI, SEE_MASK_NOCLOSEPROCESS, SEE_MASK_UNICODE, SHELLEXECUTEINFOW,
    SHFILEOPSTRUCTW, SHFileOperationW, SHOpenFolderAndSelectItems, ShellExecuteExW,
};
use windows::Win32::UI::WindowsAndMessaging::{
    ASFW_ANY, AllowSetForegroundWindow, BringWindowToTop, EnumChildWindows, EnumWindows, GW_OWNER,
    GWL_EXSTYLE, GetForegroundWindow, GetWindow, GetWindowLongW, GetWindowTextW,
    GetWindowThreadProcessId, HWND_NOTOPMOST, HWND_TOPMOST, IsIconic, IsWindow,
    IsWindowVisible, SW_RESTORE, SW_SHOW, SW_SHOWNORMAL, SWP_NOMOVE, SWP_NOSIZE, SWP_SHOWWINDOW,
    SetForegroundWindow, SetWindowPos, ShowWindow, WS_EX_TOOLWINDOW, WS_EX_TOPMOST,
};
use windows::core::{BOOL, PCWSTR, PWSTR};

use crate::indexer::{lnk::ComGuard, to_wide};

const CF_UNICODETEXT: u32 = 13;
const FOCUS_INITIAL_DELAY: Duration = Duration::from_millis(50);
const FOCUS_POLL_INTERVAL: Duration = Duration::from_millis(40);
const FOCUS_MAX_WAIT: Duration = Duration::from_millis(2500);
const FOCUS_FALLBACK_AFTER: Duration = Duration::from_millis(250);
const FOCUS_RECHECK_DELAY: Duration = Duration::from_millis(80);

/// `Send`-safe RAII wrapper for a Win32 process `HANDLE`.
struct OwnedProc(isize);

impl OwnedProc {
    #[inline]
    fn from_handle(handle: HANDLE) -> Option<Self> {
        let raw = handle.0 as isize;
        if raw == 0 || handle.is_invalid() {
            None
        } else {
            Some(Self(raw))
        }
    }

    #[inline]
    fn as_handle(&self) -> HANDLE {
        HANDLE(self.0 as *mut c_void)
    }

    #[inline]
    fn pid(&self) -> Option<u32> {
        let pid = unsafe { GetProcessId(self.as_handle()) };
        (pid != 0).then_some(pid)
    }

    #[inline]
    fn has_exited(&self) -> bool {
        unsafe { WaitForSingleObject(self.as_handle(), 0) == WAIT_OBJECT_0 }
    }
}

impl Drop for OwnedProc {
    fn drop(&mut self) {
        if self.0 != 0 {
            unsafe {
                let _ = CloseHandle(HANDLE(self.0 as *mut c_void));
            }
        }
    }
}

/// Reliably restores (if minimized) and brings `hwnd` to the Win32 foreground.
pub fn bring_window_to_foreground(hwnd: HWND) -> bool {
    unsafe {
        if !IsWindow(Some(hwnd)).as_bool() {
            return false;
        }
        if IsIconic(hwnd).as_bool() {
            let _ = ShowWindow(hwnd, SW_RESTORE);
        } else if !IsWindowVisible(hwnd).as_bool() {
            let _ = ShowWindow(hwnd, SW_SHOW);
        }
        if GetForegroundWindow() == hwnd {
            return true;
        }

        let mut target_pid: u32 = 0;
        let target_tid = GetWindowThreadProcessId(hwnd, Some(&mut target_pid));
        let fg_hwnd = GetForegroundWindow();
        let fg_tid = if !fg_hwnd.0.is_null() {
            GetWindowThreadProcessId(fg_hwnd, None)
        } else {
            0
        };
        let my_tid = GetCurrentThreadId();

        if target_pid != 0 {
            let _ = AllowSetForegroundWindow(target_pid);
        }
        let _ = BringWindowToTop(hwnd);
        let _ = SetForegroundWindow(hwnd);
        if GetForegroundWindow() == hwnd {
            return true;
        }

        let was_topmost = (GetWindowLongW(hwnd, GWL_EXSTYLE) as u32 & WS_EX_TOPMOST.0) != 0;

        let attached_fg = fg_tid != 0 && fg_tid != my_tid
            && AttachThreadInput(my_tid, fg_tid, true).as_bool();
        let attached_target = target_tid != 0 && target_tid != my_tid && target_tid != fg_tid
            && AttachThreadInput(my_tid, target_tid, true).as_bool();

        let _ = BringWindowToTop(hwnd);
        let _ = SetWindowPos(
            hwnd,
            Some(HWND_TOPMOST),
            0,
            0,
            0,
            0,
            SWP_NOMOVE | SWP_NOSIZE | SWP_SHOWWINDOW,
        );
        if !was_topmost {
            let _ = SetWindowPos(
                hwnd,
                Some(HWND_NOTOPMOST),
                0,
                0,
                0,
                0,
                SWP_NOMOVE | SWP_NOSIZE | SWP_SHOWWINDOW,
            );
        }
        let _ = SetForegroundWindow(hwnd);

        if attached_target {
            let _ = AttachThreadInput(my_tid, target_tid, false);
        }
        if attached_fg {
            let _ = AttachThreadInput(my_tid, fg_tid, false);
        }

        GetForegroundWindow() == hwnd
    }
}

fn extract_exe_name_lower(target: &str) -> Option<String> {
    let cleaned = target.trim().trim_matches('"');
    if cleaned.is_empty() {
        return None;
    }
    let name = Path::new(cleaned).file_name()?.to_str()?;
    let lower = name.to_ascii_lowercase();
    if lower.ends_with(".exe") {
        Some(lower)
    } else {
        None
    }
}

fn is_cloaked(hwnd: HWND) -> bool {
    let mut cloaked: u32 = 0;
    let hr = unsafe {
        DwmGetWindowAttribute(
            hwnd,
            DWMWA_CLOAKED,
            (&mut cloaked as *mut u32).cast::<c_void>(),
            size_of::<u32>() as u32,
        )
    };
    hr.is_ok() && cloaked != 0
}

fn is_candidate_top_window(hwnd: HWND, self_pid: u32, allow_iconic: bool) -> Option<(u32, isize)> {
    unsafe {
        if !IsWindowVisible(hwnd).as_bool() {
            return None;
        }
        let ex_style = GetWindowLongW(hwnd, GWL_EXSTYLE) as u32;
        if (ex_style & WS_EX_TOOLWINDOW.0) != 0 {
            return None;
        }
        let has_owner = GetWindow(hwnd, GW_OWNER)
            .map(|o| !o.0.is_null())
            .unwrap_or(false);
        if has_owner {
            return None;
        }
        let iconic = IsIconic(hwnd).as_bool();
        if is_cloaked(hwnd) && !(allow_iconic && iconic) {
            return None;
        }
        let mut pid: u32 = 0;
        GetWindowThreadProcessId(hwnd, Some(&mut pid));
        if pid == 0 || pid == self_pid {
            return None;
        }
        let mut buf = [0u16; 64];
        let written = GetWindowTextW(hwnd, &mut buf);
        if written > 0 && &buf[..written as usize] == [
            b'P' as u16, b'r' as u16, b'o' as u16, b'g' as u16, b'r' as u16,
            b'a' as u16, b'm' as u16, b' ' as u16, b'M' as u16, b'a' as u16,
            b'n' as u16, b'a' as u16, b'g' as u16, b'e' as u16, b'r' as u16,
        ] {
            return None;
        }
        Some((pid, hwnd.0 as isize))
    }
}

struct EnumCandidatesState {
    self_pid: u32,
    allow_iconic: bool,
    out: Vec<(u32, isize)>,
}

unsafe extern "system" fn enum_candidates_proc(hwnd: HWND, lparam: LPARAM) -> BOOL {
    let state = unsafe { &mut *(lparam.0 as *mut EnumCandidatesState) };
    if let Some(pair) = is_candidate_top_window(hwnd, state.self_pid, state.allow_iconic) {
        state.out.push(pair);
    }
    BOOL(1)
}

fn enumerate_candidate_top_windows(self_pid: u32, allow_iconic: bool) -> Vec<(u32, isize)> {
    let mut state = EnumCandidatesState {
        self_pid,
        allow_iconic,
        out: Vec::new(),
    };
    unsafe {
        let _ = EnumWindows(
            Some(enum_candidates_proc),
            LPARAM(&mut state as *mut EnumCandidatesState as isize),
        );
    }
    state.out
}

fn snapshot_visible_top_windows(self_pid: u32) -> Vec<isize> {
    enumerate_candidate_top_windows(self_pid, false)
        .into_iter()
        .map(|(_, hwnd_raw)| hwnd_raw)
        .collect()
}

struct ChildPidState {
    target_pid: u32,
    matched: bool,
}

unsafe extern "system" fn enum_child_pid_proc(hwnd: HWND, lparam: LPARAM) -> BOOL {
    let state = unsafe { &mut *(lparam.0 as *mut ChildPidState) };
    let mut pid: u32 = 0;
    unsafe {
        GetWindowThreadProcessId(hwnd, Some(&mut pid));
    }
    if pid == state.target_pid {
        state.matched = true;
        return BOOL(0);
    }
    BOOL(1)
}

fn window_matches_pid(hwnd: HWND, pid: u32) -> bool {
    let mut top_pid: u32 = 0;
    unsafe {
        GetWindowThreadProcessId(hwnd, Some(&mut top_pid));
    }
    if top_pid == pid {
        return true;
    }
    let mut state = ChildPidState {
        target_pid: pid,
        matched: false,
    };
    unsafe {
        let _ = EnumChildWindows(
            Some(hwnd),
            Some(enum_child_pid_proc),
            LPARAM(&mut state as *mut ChildPidState as isize),
        );
    }
    state.matched
}

fn process_exe_name_lower(pid: u32) -> Option<String> {
    let proc_handle =
        unsafe { OpenProcess(PROCESS_QUERY_LIMITED_INFORMATION, false, pid).ok() }?;
    let owned = OwnedProc::from_handle(proc_handle)?;
    let mut buf = [0u16; 512];
    let mut len = buf.len() as u32;
    let ok = unsafe {
        QueryFullProcessImageNameW(
            owned.as_handle(),
            PROCESS_NAME_WIN32,
            PWSTR::from_raw(buf.as_mut_ptr()),
            &mut len,
        )
    };
    if ok.is_err() || len == 0 {
        return None;
    }
    let full = String::from_utf16_lossy(&buf[..len as usize]);
    let name = Path::new(&full).file_name()?.to_str()?;
    Some(name.to_ascii_lowercase())
}

fn spawn_focus_handoff(
    luma_hwnd: Option<HWND>,
    proc_handle: Option<OwnedProc>,
    launched_pid: Option<u32>,
    target_exe_lower: Option<String>,
    pre_windows: Vec<isize>,
) {
    let luma_raw = luma_hwnd.map(|h| h.0 as isize);
    let self_pid = unsafe { GetCurrentProcessId() };
    let _ = thread::Builder::new()
        .name("guz-focus".into())
        .spawn(move || {
            let luma_is_visible = || {
                luma_raw
                    .map(|raw| unsafe { IsWindowVisible(HWND(raw as *mut c_void)).as_bool() })
                    .unwrap_or(false)
            };

            thread::sleep(FOCUS_INITIAL_DELAY);
            let started = Instant::now();

            while started.elapsed() < FOCUS_MAX_WAIT {
                if luma_is_visible() {
                    return;
                }

                let non_iconic = enumerate_candidate_top_windows(self_pid, false);

                // Priority 1: Exact launched PID match (or UWP CoreWindow child PID).
                let mut found: Option<HWND> = launched_pid.and_then(|pid| {
                    non_iconic.iter().find_map(|(_, raw)| {
                        let hwnd = HWND(*raw as *mut c_void);
                        window_matches_pid(hwnd, pid).then_some(hwnd)
                    })
                });

                // Priority 2: Any newly appeared visible non-cloaked top-level window.
                if found.is_none() {
                    found = non_iconic.iter().find_map(|(_, raw)| {
                        (!pre_windows.contains(raw)).then_some(HWND(*raw as *mut c_void))
                    });
                }

                // Priority 3: Single-instance fallback matching executable basename.
                let proc_exited = proc_handle.as_ref().map(OwnedProc::has_exited).unwrap_or(false);
                if found.is_none()
                    && (started.elapsed() >= FOCUS_FALLBACK_AFTER || proc_exited)
                    && let Some(ref exe_lower) = target_exe_lower
                {
                    let with_iconic = enumerate_candidate_top_windows(self_pid, true);
                    found = with_iconic.iter().find_map(|(win_pid, raw)| {
                        process_exe_name_lower(*win_pid)
                            .filter(|name| name == exe_lower)
                            .map(|_| HWND(*raw as *mut c_void))
                    });
                }

                if let Some(cand) = found {
                    let _ = bring_window_to_foreground(cand);
                    thread::sleep(FOCUS_RECHECK_DELAY);
                    if !luma_is_visible() && unsafe { GetForegroundWindow() } != cand {
                        let _ = bring_window_to_foreground(cand);
                    }
                    return;
                }

                thread::sleep(FOCUS_POLL_INTERVAL);
            }
        });
}

/// Launches a Win32 executable/file via `ShellExecuteExW` or a UWP/MSIX app via
/// `IApplicationActivationManager::ActivateApplication`, granting and handing off
/// foreground focus to the launched window.
pub fn launch_target(
    target: &str,
    args: Option<&str>,
    working_dir: Option<&str>,
    elevated: bool,
    aumid: Option<&str>,
    luma_hwnd: Option<HWND>,
) -> Result<(), String> {
    unsafe {
        let _ = AllowSetForegroundWindow(ASFW_ANY);
    }
    let pre_windows = snapshot_visible_top_windows(unsafe { GetCurrentProcessId() });

    if let Some(app_id) = aumid.map(str::trim).filter(|s| !s.is_empty()) {
        let pid = launch_uwp_aumid(app_id, args)?;
        if pid != 0 {
            unsafe {
                let _ = AllowSetForegroundWindow(pid);
            }
        }
        spawn_focus_handoff(
            luma_hwnd,
            None,
            (pid != 0).then_some(pid),
            None,
            pre_windows,
        );
        return Ok(());
    }

    let target = target.trim();
    if target.is_empty() {
        return Err("Target path is empty.".to_string());
    }

    let proc_opt = shell_execute(target, args, working_dir, elevated)?;
    let launched_pid = proc_opt.as_ref().and_then(OwnedProc::pid);
    if let Some(pid) = launched_pid {
        unsafe {
            let _ = AllowSetForegroundWindow(pid);
        }
    }
    spawn_focus_handoff(
        luma_hwnd,
        proc_opt,
        launched_pid,
        extract_exe_name_lower(target),
        pre_windows,
    );
    Ok(())
}

fn launch_uwp_aumid(aumid: &str, args: Option<&str>) -> Result<u32, String> {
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
    .map_err(|e| format!("Failed to activate '{aumid}': {e}"))
}

fn shell_execute(
    target: &str,
    args: Option<&str>,
    working_dir: Option<&str>,
    elevated: bool,
) -> Result<Option<OwnedProc>, String> {
    let verb_w = to_wide(if elevated { "runas" } else { "open" });
    let file_w = to_wide(target);
    let args_w = args.filter(|s| !s.is_empty()).map(to_wide);
    let dir_w = working_dir.filter(|s| !s.is_empty()).map(to_wide);

    let mut info = SHELLEXECUTEINFOW {
        cbSize: size_of::<SHELLEXECUTEINFOW>() as u32,
        fMask: if elevated {
            SEE_MASK_UNICODE | SEE_MASK_NOCLOSEPROCESS
        } else {
            SEE_MASK_UNICODE | SEE_MASK_FLAG_NO_UI | SEE_MASK_NOCLOSEPROCESS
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
        .map_err(|e| format!("Failed to launch '{target}': {e}"))?;

    Ok(OwnedProc::from_handle(info.hProcess))
}

/// Opens File Explorer with `path` selected using `SHOpenFolderAndSelectItems`,
/// falling back to `explorer.exe /select,"<path>"` when needed, and hands off
/// foreground focus to Explorer.
pub fn reveal_in_explorer(path: &str, luma_hwnd: Option<HWND>) -> Result<(), String> {
    let trimmed = path.trim();
    if trimmed.is_empty() {
        return Err("Cannot reveal an empty path.".to_string());
    }

    unsafe {
        let _ = AllowSetForegroundWindow(ASFW_ANY);
    }
    let pre_windows = snapshot_visible_top_windows(unsafe { GetCurrentProcessId() });

    let _com = ComGuard::init_sta();
    let wide = to_wide(trimmed);
    let pidl = unsafe { ILCreateFromPathW(PCWSTR::from_raw(wide.as_ptr())) };
    if !pidl.is_null() {
        let res = unsafe { SHOpenFolderAndSelectItems(pidl, None, 0) };
        unsafe { ILFree(Some(pidl)) };
        if res.is_ok() {
            spawn_focus_handoff(
                luma_hwnd,
                None,
                None,
                Some("explorer.exe".to_string()),
                pre_windows,
            );
            return Ok(());
        }
    }

    let arg = format!("/select,\"{trimmed}\"");
    let explorer = windows_system_exe("explorer.exe");
    let proc_opt = shell_execute(&explorer, Some(&arg), None, false)?;
    let launched_pid = proc_opt.as_ref().and_then(OwnedProc::pid);
    spawn_focus_handoff(
        luma_hwnd,
        proc_opt,
        launched_pid,
        Some("explorer.exe".to_string()),
        pre_windows,
    );
    Ok(())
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

/// Validates that a path is safe to send to the Recycle Bin (never drive roots, wildcards, or OS roots).
pub fn is_safe_recycle_path(raw_path: &str) -> bool {
    let trimmed = raw_path.trim().trim_matches('"');
    if trimmed.is_empty()
        || trimmed.contains('*')
        || trimmed.contains('?')
        || trimmed.starts_with(r"\\")
        || trimmed.to_ascii_lowercase().starts_with("shell:")
    {
        return false;
    }
    let norm = trimmed.replace('/', "\\");
    let stripped = norm.trim_end_matches('\\');
    if stripped.len() <= 2 && stripped.ends_with(':') {
        return false; // Drive root like C:\ or D:\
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
    for env_key in ["SystemRoot", "WINDIR", "ProgramFiles", "ProgramFiles(x86)", "ProgramData", "USERPROFILE"] {
        if let Some(val) = std::env::var_os(env_key) {
            let val_s = val.to_string_lossy().replace('/', "\\");
            let val_l = val_s.trim_end_matches('\\').to_ascii_lowercase();
            if !val_l.is_empty() && lower == val_l {
                return false;
            }
        }
    }
    true
}

/// Resolves an absolute path inside `%SystemRoot%` to avoid CWD/PATH binary planting (CWE-426).
pub fn windows_system_exe(exe_name: &str) -> String {
    let root = std::env::var_os("SystemRoot")
        .map(|s| s.to_string_lossy().into_owned())
        .unwrap_or_else(|| r"C:\Windows".to_string());
    let root = root.trim_end_matches('\\');
    if exe_name.eq_ignore_ascii_case("explorer.exe") {
        format!(r"{root}\explorer.exe")
    } else {
        format!(r"{root}\System32\{exe_name}")
    }
}

/// Safely moves a single file or shortcut to the Windows Recycle Bin (`FOF_ALLOWUNDO`).
pub fn move_to_recycle_bin(path: &str) -> Result<(), String> {
    if !is_safe_recycle_path(path) {
        return Err("Refusing to delete protected or empty path.".to_string());
    }
    let norm = path.trim().trim_matches('"').replace('/', "\\");
    let meta_path = Path::new(&norm);
    if !meta_path.exists() {
        return Err("File no longer exists.".to_string());
    }
    if !meta_path.is_file() {
        return Err("Only individual files can be moved to the Recycle Bin.".to_string());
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
        assert!(!is_safe_recycle_path("D:\\"));
        assert!(!is_safe_recycle_path("C:\\Windows"));
        assert!(!is_safe_recycle_path("C:\\Program Files"));
        assert!(!is_safe_recycle_path("C:\\Users"));
        assert!(!is_safe_recycle_path(r"\\?\C:\Windows\System32\cmd.exe"));
        assert!(!is_safe_recycle_path(r"C:\Temp\*.txt"));
        assert!(!is_safe_recycle_path(r"C:\Temp\file?.txt"));
        assert!(!is_safe_recycle_path("shell:AppsFolder\\Foo!App"));
        assert!(is_safe_recycle_path("C:\\Users\\alice\\Downloads\\old_notes.txt"));
        assert!(is_safe_recycle_path("C:\\ProgramData\\Microsoft\\Windows\\Start Menu\\Programs\\Broken.lnk"));
    }

    #[test]
    fn extract_exe_name_lower_cases() {
        assert_eq!(
            extract_exe_name_lower(r#""C:\Program Files\Brave\brave.exe""#),
            Some("brave.exe".to_string())
        );
        assert_eq!(
            extract_exe_name_lower("explorer.EXE"),
            Some("explorer.exe".to_string())
        );
        assert_eq!(extract_exe_name_lower("ms-settings:display"), None);
        assert_eq!(extract_exe_name_lower(r"C:\Temp\notes.txt"), None);
        assert_eq!(extract_exe_name_lower(""), None);
    }
}
