//! Per-monitor DPI v2, DWM Mica/Acrylic backdrop, rounded corners, and display geometry.

use windows::Win32::Foundation::{HWND, POINT, RECT};
use windows::Win32::Graphics::Dwm::{
    DWMSBT_MAINWINDOW, DWMSBT_TRANSIENTWINDOW, DWMWA_BORDER_COLOR, DWMWA_COLOR_NONE,
    DWMWA_SYSTEMBACKDROP_TYPE, DWMWA_USE_IMMERSIVE_DARK_MODE, DWMWA_WINDOW_CORNER_PREFERENCE,
    DWMWCP_ROUND, DwmExtendFrameIntoClientArea, DwmSetWindowAttribute,
};
use windows::Win32::Graphics::Gdi::{
    DEVMODEW, ENUM_CURRENT_SETTINGS, EnumDisplaySettingsW, GetMonitorInfoW, MONITOR_DEFAULTTONEAREST,
    MONITORINFOEXW, MonitorFromPoint,
};
use windows::Win32::UI::Controls::MARGINS;
use windows::Win32::UI::HiDpi::{
    DPI_AWARENESS_CONTEXT_PER_MONITOR_AWARE_V2, GetDpiForMonitor, GetDpiForWindow,
    MDT_EFFECTIVE_DPI, SetProcessDpiAwarenessContext,
};
use windows::Win32::UI::WindowsAndMessaging::{GetCursorPos, GetWindowRect};
use windows::core::PCWSTR;

/// Geometry, DPI scale, and refresh rate of the target display.
#[derive(Debug, Clone, Copy)]
pub struct MonitorInfo {
    pub work_rect: RECT,
    pub monitor_rect: RECT,
    pub dpi_x: u32,
    pub dpi_y: u32,
    pub dpi_scale: f32,
    pub refresh_hz: f32,
}

impl Default for MonitorInfo {
    fn default() -> Self {
        Self {
            work_rect: RECT {
                left: 0,
                top: 0,
                right: 1920,
                bottom: 1080,
            },
            monitor_rect: RECT {
                left: 0,
                top: 0,
                right: 1920,
                bottom: 1080,
            },
            dpi_x: 96,
            dpi_y: 96,
            dpi_scale: 1.0,
            refresh_hz: 60.0,
        }
    }
}

impl MonitorInfo {
    /// Converts device-independent pixels (`dp`) to physical pixels using this monitor's DPI scale.
    #[inline]
    pub fn dp_to_px(&self, dp: f32) -> i32 {
        (dp * self.dpi_scale).round().max(1.0) as i32
    }

    /// Computes a horizontally centered, upper-third window origin inside `work_rect`.
    /// Anchoring near ~22% down keeps the overlay comfortable when expanding between
    /// compact and full result heights.
    pub fn center_upper_third_origin(&self, width_px: i32, height_px: i32) -> (i32, i32) {
        let work_w = self.work_rect.right - self.work_rect.left;
        let work_h = self.work_rect.bottom - self.work_rect.top;
        let x = self.work_rect.left + (work_w - width_px) / 2;

        let desired_y = self.work_rect.top + ((work_h as f32) * 0.22).round() as i32;
        let max_y = (self.work_rect.bottom - height_px).max(self.work_rect.top);
        let y = desired_y.clamp(self.work_rect.top, max_y);
        (x, y)
    }
}

/// Opts the process into Per-Monitor DPI Awareness v2 before creating any window.
pub fn enable_per_monitor_dpi_v2() {
    unsafe {
        let _ = SetProcessDpiAwarenessContext(DPI_AWARENESS_CONTEXT_PER_MONITOR_AWARE_V2);
    }
}

/// Returns the DPI scale factor for `hwnd` (`1.0` at 96 DPI).
#[inline]
pub fn dpi_scale_for_hwnd(hwnd: HWND) -> f32 {
    let dpi = unsafe { GetDpiForWindow(hwnd) };
    if dpi >= 48 {
        dpi as f32 / 96.0
    } else {
        1.0
    }
}

/// Applies Windows 11 glass frame extension, dark/light immersive mode, rounded corners,
/// Mica or Acrylic system backdrop, and removes the DWM border so Direct2D can draw a
/// crisp top-lit 1 px specular stroke.
pub fn apply_backdrop(hwnd: HWND, is_dark: bool, use_acrylic: bool) {
    let margins = MARGINS {
        cxLeftWidth: -1,
        cxRightWidth: -1,
        cyTopHeight: -1,
        cyBottomHeight: -1,
    };
    let dark_mode: i32 = if is_dark { 1 } else { 0 };
    let corners: u32 = DWMWCP_ROUND.0 as u32;
    let backdrop: u32 = if use_acrylic {
        DWMSBT_TRANSIENTWINDOW.0 as u32
    } else {
        DWMSBT_MAINWINDOW.0 as u32
    };
    let border_none: u32 = DWMWA_COLOR_NONE;

    unsafe {
        let _ = DwmExtendFrameIntoClientArea(hwnd, &margins);
        let _ = DwmSetWindowAttribute(
            hwnd,
            DWMWA_USE_IMMERSIVE_DARK_MODE,
            (&dark_mode as *const i32).cast(),
            std::mem::size_of::<i32>() as u32,
        );
        let _ = DwmSetWindowAttribute(
            hwnd,
            DWMWA_WINDOW_CORNER_PREFERENCE,
            (&corners as *const u32).cast(),
            std::mem::size_of::<u32>() as u32,
        );
        let _ = DwmSetWindowAttribute(
            hwnd,
            DWMWA_SYSTEMBACKDROP_TYPE,
            (&backdrop as *const u32).cast(),
            std::mem::size_of::<u32>() as u32,
        );
        let _ = DwmSetWindowAttribute(
            hwnd,
            DWMWA_BORDER_COLOR,
            (&border_none as *const u32).cast(),
            std::mem::size_of::<u32>() as u32,
        );
    }
}

/// Returns work area, DPI scale, and current refresh rate of the monitor containing `(x, y)`.
pub fn monitor_geometry_at_xy(x: i32, y: i32) -> MonitorInfo {
    monitor_geometry_at_point(POINT { x, y })
}

/// Clamps a saved window origin `(x, y)` cleanly onto the nearest connected monitor's work area
/// so unplugging an external display never leaves Guz off-screen.
pub fn clamp_window_origin(
    x: i32,
    y: i32,
    width_px: i32,
    height_px: i32,
) -> (i32, i32, MonitorInfo) {
    let mon = monitor_geometry_at_point(POINT {
        x: x.saturating_add(width_px / 2),
        y: y.saturating_add(24),
    });
    let max_x = (mon.work_rect.right - width_px).max(mon.work_rect.left);
    let max_y = (mon.work_rect.bottom - height_px).max(mon.work_rect.top);
    let cx = x.clamp(mon.work_rect.left, max_x);
    let cy = y.clamp(mon.work_rect.top, max_y);
    (cx, cy, mon)
}

/// Returns work area, DPI scale, and current refresh rate of the monitor containing the cursor.
pub fn active_monitor_geometry() -> MonitorInfo {
    let mut pt = POINT::default();
    unsafe {
        let _ = GetCursorPos(&mut pt);
    }
    monitor_geometry_at_point(pt)
}

/// Returns work area, DPI scale, and current refresh rate of the monitor containing `hwnd`.
pub fn monitor_geometry_for_hwnd(hwnd: HWND) -> MonitorInfo {
    let mut rc = RECT::default();
    let pt = if unsafe { GetWindowRect(hwnd, &mut rc).is_ok() } {
        POINT {
            x: rc.left + (rc.right - rc.left) / 2,
            y: rc.top + (rc.bottom - rc.top) / 2,
        }
    } else {
        let mut cur = POINT::default();
        unsafe {
            let _ = GetCursorPos(&mut cur);
        }
        cur
    };
    monitor_geometry_at_point(pt)
}

fn monitor_geometry_at_point(pt: POINT) -> MonitorInfo {
    let mut out = MonitorInfo::default();
    let hmon = unsafe { MonitorFromPoint(pt, MONITOR_DEFAULTTONEAREST) };
    if hmon.0.is_null() {
        return out;
    }

    let mut info_ex = MONITORINFOEXW::default();
    info_ex.monitorInfo.cbSize = std::mem::size_of::<MONITORINFOEXW>() as u32;
    if unsafe { GetMonitorInfoW(hmon, (&mut info_ex as *mut MONITORINFOEXW).cast()).as_bool() } {
        out.work_rect = info_ex.monitorInfo.rcWork;
        out.monitor_rect = info_ex.monitorInfo.rcMonitor;

        let mut devmode = DEVMODEW::default();
        devmode.dmSize = std::mem::size_of::<DEVMODEW>() as u16;
        if unsafe {
            EnumDisplaySettingsW(
                PCWSTR(info_ex.szDevice.as_ptr()),
                ENUM_CURRENT_SETTINGS,
                &mut devmode,
            )
            .as_bool()
        } && devmode.dmDisplayFrequency >= 24
        {
            out.refresh_hz = devmode.dmDisplayFrequency as f32;
        }
    }

    let mut dpi_x: u32 = 96;
    let mut dpi_y: u32 = 96;
    if unsafe { GetDpiForMonitor(hmon, MDT_EFFECTIVE_DPI, &mut dpi_x, &mut dpi_y).is_ok() }
        && dpi_x >= 48
    {
        out.dpi_x = dpi_x;
        out.dpi_y = dpi_y.max(48);
        out.dpi_scale = dpi_x as f32 / 96.0;
    }

    out
}
