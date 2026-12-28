//! Foreground fullscreen / borderless-game and per-app exclusion guard for the global hotkey.

use std::path::Path;

use windows::Win32::Foundation::{CloseHandle, HANDLE, HWND, RECT};
use windows::Win32::Graphics::Gdi::{
    GetMonitorInfoW, MONITOR_DEFAULTTONEAREST, MONITORINFO, MonitorFromWindow,
};
use windows::Win32::System::Threading::{
    GetCurrentProcessId, OpenProcess, PROCESS_NAME_WIN32, PROCESS_QUERY_LIMITED_INFORMATION,
    QueryFullProcessImageNameW,
};
use windows::Win32::UI::Shell::{
    QUNS_BUSY, QUNS_PRESENTATION_MODE, QUNS_RUNNING_D3D_FULL_SCREEN, SHQueryUserNotificationState,
};
use windows::Win32::UI::WindowsAndMessaging::{
    GWL_STYLE, GetClassNameW, GetForegroundWindow, GetWindowLongW, GetWindowRect,
    GetWindowThreadProcessId, WS_CAPTION,
};
use windows::core::PWSTR;

struct OwnedHandle(HANDLE);

impl Drop for OwnedHandle {
    fn drop(&mut self) {
        if !self.0.is_invalid() {
            unsafe {
                let _ = CloseHandle(self.0);
            }
        }
    }
}

/// Returns `true` when `exe_name` matches any trimmed entry in `disabled_apps`.
/// Supports full paths, exact exe names, or stems without `.exe`, case-insensitively.
pub fn is_excluded_exe(exe_name: &str, disabled_apps: &[String]) -> bool {
    let target = exe_name.trim().to_ascii_lowercase();
    if target.is_empty() || disabled_apps.is_empty() {
        return false;
    }
    let target_stem = target.strip_suffix(".exe").unwrap_or(&target);

    disabled_apps.iter().any(|raw| {
        let trimmed = raw.trim().trim_matches('"');
        if trimmed.is_empty() {
            return false;
        }
        let base = trimmed
            .rsplit(['\\', '/'])
            .next()
            .unwrap_or(trimmed)
            .to_ascii_lowercase();
        if base.ends_with(".exe") {
            base == target
        } else {
            base == target || base == target_stem
        }
    })
}

/// Returns `true` for Windows desktop / taskbar shell window classes.
pub fn is_shell_desktop_class(class_name: &str) -> bool {
    matches!(
        class_name,
        "Progman" | "WorkerW" | "Shell_TrayWnd" | "Shell_SecondaryTrayWnd"
    )
}

/// Distinguishes borderless fullscreen games / F11 fullscreen from normal maximized windows.
pub fn is_borderless_fullscreen_rect(
    win_rect: RECT,
    mon_rect: RECT,
    style: u32,
    is_shell_desktop: bool,
) -> bool {
    if is_shell_desktop || mon_rect.right <= mon_rect.left || mon_rect.bottom <= mon_rect.top {
        return false;
    }
    let covers_monitor = win_rect.left <= mon_rect.left
        && win_rect.top <= mon_rect.top
        && win_rect.right >= mon_rect.right
        && win_rect.bottom >= mon_rect.bottom;
    let has_caption = (style & WS_CAPTION.0) == WS_CAPTION.0;
    covers_monitor && !has_caption
}

fn process_exe_name(pid: u32) -> Option<String> {
    let handle = unsafe { OpenProcess(PROCESS_QUERY_LIMITED_INFORMATION, false, pid).ok() }?;
    let owned = OwnedHandle(handle);
    let mut buf = [0u16; 512];
    let mut len = buf.len() as u32;
    let ok = unsafe {
        QueryFullProcessImageNameW(
            owned.0,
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
    Some(name.to_owned())
}

/// Returns the lowercase executable filename (e.g. `"code.exe"`) of the current foreground
/// window, ignoring Guz itself and desktop shell surfaces.
pub fn foreground_exe_name(self_hwnd: HWND) -> Option<String> {
    let fg = unsafe { GetForegroundWindow() };
    if fg.0.is_null() || fg == self_hwnd {
        return None;
    }

    let mut fg_pid: u32 = 0;
    unsafe {
        GetWindowThreadProcessId(fg, Some(&mut fg_pid));
    }
    let self_pid = unsafe { GetCurrentProcessId() };
    if fg_pid == 0 || fg_pid == self_pid {
        return None;
    }

    let mut class_buf = [0u16; 128];
    let class_len = unsafe { GetClassNameW(fg, &mut class_buf) };
    if class_len > 0 {
        let cls = String::from_utf16_lossy(&class_buf[..class_len as usize]);
        if is_shell_desktop_class(&cls) {
            return None;
        }
    }

    let exe = process_exe_name(fg_pid)?.to_ascii_lowercase();
    if exe.is_empty() || exe == "explorer.exe" {
        return None;
    }
    Some(exe)
}

/// Returns a short reason string when Guz's global wake hotkey should be suppressed
/// for the current foreground window (e.g. `"excluded_app"` or `"fullscreen"`).
pub fn should_suppress_hotkey(
    self_hwnd: HWND,
    pause_in_fullscreen: bool,
    disabled_apps: &[String],
) -> Option<&'static str> {
    let fg = unsafe { GetForegroundWindow() };
    if fg.0.is_null() || fg == self_hwnd {
        return None;
    }

    let mut fg_pid: u32 = 0;
    unsafe {
        GetWindowThreadProcessId(fg, Some(&mut fg_pid));
    }
    let self_pid = unsafe { GetCurrentProcessId() };
    if fg_pid == 0 || fg_pid == self_pid {
        return None;
    }

    if !disabled_apps.is_empty()
        && let Some(exe) = process_exe_name(fg_pid)
        && is_excluded_exe(&exe, disabled_apps)
    {
        return Some("excluded_app");
    }

    if !pause_in_fullscreen {
        return None;
    }

    let mut class_buf = [0u16; 128];
    let class_len = unsafe { GetClassNameW(fg, &mut class_buf) };
    if class_len > 0 {
        let cls = String::from_utf16_lossy(&class_buf[..class_len as usize]);
        if is_shell_desktop_class(&cls) {
            return None;
        }
    }

    if let Ok(state) = unsafe { SHQueryUserNotificationState() }
        && matches!(
            state,
            QUNS_RUNNING_D3D_FULL_SCREEN | QUNS_BUSY | QUNS_PRESENTATION_MODE
        )
    {
        return Some("fullscreen");
    }

    let mut win_rect = RECT::default();
    if unsafe { GetWindowRect(fg, &mut win_rect) }.is_ok() {
        let hmon = unsafe { MonitorFromWindow(fg, MONITOR_DEFAULTTONEAREST) };
        let mut mi = MONITORINFO {
            cbSize: std::mem::size_of::<MONITORINFO>() as u32,
            ..Default::default()
        };
        if unsafe { GetMonitorInfoW(hmon, &mut mi) }.as_bool() {
            let style = unsafe { GetWindowLongW(fg, GWL_STYLE) } as u32;
            if is_borderless_fullscreen_rect(win_rect, mi.rcMonitor, style, false) {
                return Some("fullscreen");
            }
        }
    }

    None
}

#[cfg(test)]
mod tests {
    use super::*;
    use windows::Win32::UI::WindowsAndMessaging::{WS_MAXIMIZE, WS_POPUP, WS_VISIBLE};

    #[test]
    fn excluded_exe_matches_case_stem_and_path() {
        let list = vec![
            "League of Legends.exe".to_string(),
            "cs2".to_string(),
            r"C:\Windows\System32\mstsc.exe".to_string(),
        ];
        assert!(is_excluded_exe("league of legends.exe", &list));
        assert!(is_excluded_exe("CS2.EXE", &list));
        assert!(is_excluded_exe("mstsc.exe", &list));
        assert!(!is_excluded_exe("brave.exe", &list));
        assert!(!is_excluded_exe("", &list));
        assert!(!is_excluded_exe("cs2.exe", &[]));
    }

    #[test]
    fn borderless_fullscreen_distinguishes_games_from_maximized_and_desktop() {
        let mon = RECT {
            left: 0,
            top: 0,
            right: 3840,
            bottom: 2160,
        };
        let borderless_style = WS_POPUP.0 | WS_VISIBLE.0;
        let maximized_style = WS_CAPTION.0 | WS_MAXIMIZE.0 | WS_VISIBLE.0;

        // Borderless fullscreen game covering monitor without caption -> true.
        assert!(is_borderless_fullscreen_rect(
            mon,
            mon,
            borderless_style,
            false
        ));
        // Normal maximized app with caption (even if taskbar auto-hides) -> false.
        assert!(!is_borderless_fullscreen_rect(
            mon,
            mon,
            maximized_style,
            false
        ));
        // Desktop / shell window -> false.
        assert!(!is_borderless_fullscreen_rect(
            mon,
            mon,
            borderless_style,
            true
        ));
        // Windowed popup smaller than monitor -> false.
        let smaller = RECT {
            left: 100,
            top: 100,
            right: 1920,
            bottom: 1080,
        };
        assert!(!is_borderless_fullscreen_rect(
            smaller,
            mon,
            borderless_style,
            false
        ));
    }
}
