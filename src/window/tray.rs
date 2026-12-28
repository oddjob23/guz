//! System tray icon, procedural HICON (zero `.ico` resource bloat), context menu, and balloons.

use windows::Win32::Foundation::{HWND, LPARAM, POINT, WPARAM};
use windows::Win32::Graphics::Gdi::{CreateBitmap, DeleteObject, HGDIOBJ};
use windows::Win32::UI::Shell::{
    NIF_ICON, NIF_INFO, NIF_MESSAGE, NIF_TIP, NIIF_INFO, NIIF_WARNING, NIM_ADD, NIM_DELETE,
    NIM_MODIFY, NOTIFY_ICON_INFOTIP_FLAGS, NOTIFYICONDATAW, Shell_NotifyIconW,
};
use windows::Win32::UI::WindowsAndMessaging::{
    AppendMenuW, CreateIconIndirect, CreatePopupMenu, DestroyIcon, DestroyMenu, GetCursorPos,
    HICON, ICONINFO, IDI_APPLICATION, LoadIconW, MF_SEPARATOR, MF_STRING, PostMessageW,
    SetForegroundWindow, TPM_BOTTOMALIGN, TPM_LEFTALIGN, TPM_NONOTIFY, TPM_RETURNCMD,
    TPM_RIGHTBUTTON, TrackPopupMenuEx,
};
use windows::core::{PCWSTR, w};

/// Custom callback message delivered to `WndProc` when the user interacts with the tray icon.
pub const WM_APP_TRAY_ICON: u32 = 0x8010;

const TRAY_ICON_ID: u32 = 1;
const CMD_OPEN: usize = 1001;
const CMD_PERF_HUD: usize = 1002;
const CMD_RELOAD: usize = 1003;
const CMD_QUIT: usize = 1004;
const CMD_TOGGLE_PAUSE: usize = 1005;
const CMD_RESET_POSITION: usize = 1006;

/// Command selected from the tray context menu.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum TrayAction {
    Open,
    TogglePause,
    ResetPosition,
    TogglePerfHud,
    ReloadConfig,
    Quit,
}

/// RAII wrapper around `Shell_NotifyIconW` with a procedural luminous prism icon.
pub struct TrayIcon {
    hwnd: HWND,
    icon: HICON,
    owns_icon: bool,
    added: std::cell::Cell<bool>,
}

impl TrayIcon {
    pub fn new(hwnd: HWND, tooltip: &str) -> Self {
        let (icon, owns_icon) = create_procedural_icon().unwrap_or_else(|| {
            let fallback = unsafe { LoadIconW(None, IDI_APPLICATION).unwrap_or_default() };
            (fallback, false)
        });

        let mut data = NOTIFYICONDATAW::default();
        data.cbSize = std::mem::size_of::<NOTIFYICONDATAW>() as u32;
        data.hWnd = hwnd;
        data.uID = TRAY_ICON_ID;
        data.uFlags = NIF_MESSAGE | NIF_ICON | NIF_TIP;
        data.uCallbackMessage = WM_APP_TRAY_ICON;
        data.hIcon = icon;
        write_utf16_trunc(&mut data.szTip, tooltip);

        let added = unsafe { Shell_NotifyIconW(NIM_ADD, &data).as_bool() };
        Self {
            hwnd,
            icon,
            owns_icon,
            added: std::cell::Cell::new(added),
        }
    }

    /// Re-adds the tray icon (e.g. after Explorer restarts and broadcasts `TaskbarCreated`).
    pub fn recreate(&self, tooltip: &str) {
        let mut data = NOTIFYICONDATAW::default();
        data.cbSize = std::mem::size_of::<NOTIFYICONDATAW>() as u32;
        data.hWnd = self.hwnd;
        data.uID = TRAY_ICON_ID;
        data.uFlags = NIF_MESSAGE | NIF_ICON | NIF_TIP;
        data.uCallbackMessage = WM_APP_TRAY_ICON;
        data.hIcon = self.icon;
        write_utf16_trunc(&mut data.szTip, tooltip);
        self.added
            .set(unsafe { Shell_NotifyIconW(NIM_ADD, &data).as_bool() });
    }

    pub fn set_tooltip(&self, tooltip: &str) {
        if !self.added.get() {
            return;
        }
        let mut data = NOTIFYICONDATAW::default();
        data.cbSize = std::mem::size_of::<NOTIFYICONDATAW>() as u32;
        data.hWnd = self.hwnd;
        data.uID = TRAY_ICON_ID;
        data.uFlags = NIF_TIP;
        write_utf16_trunc(&mut data.szTip, tooltip);
        unsafe {
            let _ = Shell_NotifyIconW(NIM_MODIFY, &data);
        }
    }

    /// Shows an informational tray balloon (used for hotkey conflict fallback notices, etc.).
    pub fn show_balloon(&self, title: &str, text: &str) {
        self.show_balloon_with_flags(title, text, NIIF_INFO);
    }

    /// Shows a warning tray balloon.
    pub fn show_warning_balloon(&self, title: &str, text: &str) {
        self.show_balloon_with_flags(title, text, NIIF_WARNING);
    }

    fn show_balloon_with_flags(&self, title: &str, text: &str, flags: NOTIFY_ICON_INFOTIP_FLAGS) {
        if !self.added.get() {
            return;
        }
        let mut data = NOTIFYICONDATAW::default();
        data.cbSize = std::mem::size_of::<NOTIFYICONDATAW>() as u32;
        data.hWnd = self.hwnd;
        data.uID = TRAY_ICON_ID;
        data.uFlags = NIF_INFO;
        data.dwInfoFlags = flags;
        data.Anonymous.uTimeout = 5000;
        write_utf16_trunc(&mut data.szInfoTitle, title);
        write_utf16_trunc(&mut data.szInfo, text);
        unsafe {
            let _ = Shell_NotifyIconW(NIM_MODIFY, &data);
        }
    }

    /// Displays the tray context menu at the cursor position and returns the chosen action.
    pub fn show_context_menu(&self, manual_paused: bool) -> Option<TrayAction> {
        let menu = unsafe { CreatePopupMenu().ok()? };
        unsafe {
            let _ = AppendMenuW(menu, MF_STRING, CMD_OPEN, w!("Open Guz"));
            let pause_label = if manual_paused {
                w!("Resume Hotkey (Game Mode ON)")
            } else {
                w!("Pause Hotkey (Game Mode)")
            };
            let _ = AppendMenuW(menu, MF_STRING, CMD_TOGGLE_PAUSE, pause_label);
            let _ = AppendMenuW(
                menu,
                MF_STRING,
                CMD_PERF_HUD,
                w!("Toggle Perf HUD\tCtrl+Shift+P"),
            );
            let _ = AppendMenuW(
                menu,
                MF_STRING,
                CMD_RESET_POSITION,
                w!("Reset Window Position"),
            );
            let _ = AppendMenuW(menu, MF_STRING, CMD_RELOAD, w!("Reload Config"));
            let _ = AppendMenuW(menu, MF_SEPARATOR, 0, PCWSTR::null());
            let _ = AppendMenuW(menu, MF_STRING, CMD_QUIT, w!("Quit"));
        }

        let mut pt = POINT::default();
        unsafe {
            let _ = GetCursorPos(&mut pt);
            let _ = SetForegroundWindow(self.hwnd);
        }

        let flags = (TPM_RETURNCMD | TPM_NONOTIFY | TPM_RIGHTBUTTON | TPM_BOTTOMALIGN | TPM_LEFTALIGN).0;
        let selected = unsafe { TrackPopupMenuEx(menu, flags, pt.x, pt.y, self.hwnd, None).0 as usize };

        unsafe {
            let _ = PostMessageW(Some(self.hwnd), 0, WPARAM(0), LPARAM(0));
            let _ = DestroyMenu(menu);
        }

        match selected {
            CMD_OPEN => Some(TrayAction::Open),
            CMD_TOGGLE_PAUSE => Some(TrayAction::TogglePause),
            CMD_RESET_POSITION => Some(TrayAction::ResetPosition),
            CMD_PERF_HUD => Some(TrayAction::TogglePerfHud),
            CMD_RELOAD => Some(TrayAction::ReloadConfig),
            CMD_QUIT => Some(TrayAction::Quit),
            _ => None,
        }
    }
}

impl Drop for TrayIcon {
    fn drop(&mut self) {
        if self.added.get() {
            let mut data = NOTIFYICONDATAW::default();
            data.cbSize = std::mem::size_of::<NOTIFYICONDATAW>() as u32;
            data.hWnd = self.hwnd;
            data.uID = TRAY_ICON_ID;
            unsafe {
                let _ = Shell_NotifyIconW(NIM_DELETE, &data);
            }
            self.added.set(false);
        }
        if self.owns_icon && !self.icon.0.is_null() {
            unsafe {
                let _ = DestroyIcon(self.icon);
            }
        }
    }
}

fn write_utf16_trunc(dst: &mut [u16], src: &str) {
    let max_units = dst.len().saturating_sub(1);
    let mut written = 0usize;
    for unit in src.encode_utf16() {
        if written >= max_units {
            break;
        }
        dst[written] = unit;
        written += 1;
    }
    if !dst.is_empty() {
        dst[written.min(max_units)] = 0;
    }
}

/// Renders a crisp 32x32 BGRA rounded-glass prism icon with a four-point luminous star.
fn create_procedural_icon() -> Option<(HICON, bool)> {
    const SIZE: usize = 32;
    let mut bgra = [0u8; SIZE * SIZE * 4];
    let mask = [0u8; (SIZE / 8) * SIZE];

    let center = (SIZE as f32 - 1.0) * 0.5;
    let half = 13.5f32;
    let radius = 6.5f32;

    for y in 0..SIZE {
        for x in 0..SIZE {
            let px = x as f32 - center;
            let py = y as f32 - center;

            // Signed distance to rounded square.
            let qx = px.abs() - (half - radius);
            let qy = py.abs() - (half - radius);
            let dist = (qx.max(0.0).hypot(qy.max(0.0)) + qx.max(qy).min(0.0)) - radius;
            let alpha_bg = (0.5 - dist).clamp(0.0, 1.0);

            if alpha_bg <= 0.0 {
                continue;
            }

            let t = ((x as f32 + y as f32) / ((SIZE - 1) as f32 * 2.0)).clamp(0.0, 1.0);
            let mut r = 24.0 + t * 22.0;
            let mut g = 34.0 + t * 44.0;
            let mut b = 56.0 + t * 76.0;

            // Subtle top-lit rim.
            if dist > -1.35 {
                let rim = ((dist + 1.35) / 1.35).clamp(0.0, 1.0) * (1.0 - (y as f32 / SIZE as f32) * 0.55);
                r += 160.0 * rim;
                g += 190.0 * rim;
                b += 255.0 * rim;
            }

            // Central crisp four-point star glyph.
            let ax = px.abs() / 8.8;
            let ay = py.abs() / 8.8;
            let star_d = (ax.powf(0.55) + ay.powf(0.55)) - 1.0;
            let star_cov = (0.14 - star_d * 1.4).clamp(0.0, 1.0);
            if star_cov > 0.0 {
                r = r * (1.0 - star_cov) + 186.0 * star_cov;
                g = g * (1.0 - star_cov) + 224.0 * star_cov;
                b = b * (1.0 - star_cov) + 255.0 * star_cov;
            }

            let idx = (y * SIZE + x) * 4;
            bgra[idx] = b.clamp(0.0, 255.0) as u8;
            bgra[idx + 1] = g.clamp(0.0, 255.0) as u8;
            bgra[idx + 2] = r.clamp(0.0, 255.0) as u8;
            bgra[idx + 3] = (alpha_bg * 255.0).clamp(0.0, 255.0) as u8;
        }
    }

    unsafe {
        let color_bmp = CreateBitmap(SIZE as i32, SIZE as i32, 1, 32, Some(bgra.as_ptr().cast()));
        if color_bmp.0.is_null() {
            return None;
        }
        let mask_bmp = CreateBitmap(SIZE as i32, SIZE as i32, 1, 1, Some(mask.as_ptr().cast()));
        if mask_bmp.0.is_null() {
            let _ = DeleteObject(HGDIOBJ::from(color_bmp));
            return None;
        }

        let icon_info = ICONINFO {
            fIcon: true.into(),
            xHotspot: 0,
            yHotspot: 0,
            hbmMask: mask_bmp,
            hbmColor: color_bmp,
        };
        let icon = CreateIconIndirect(&icon_info).ok();
        let _ = DeleteObject(HGDIOBJ::from(color_bmp));
        let _ = DeleteObject(HGDIOBJ::from(mask_bmp));
        icon.map(|h| (h, true))
    }
}
