//! Windows 11 system theme, Accent Color, and High Contrast live detection.

use std::ffi::c_void;
use std::mem::size_of;

use crate::core::{Color, ThemeTokens};
use windows::Win32::Foundation::{ERROR_SUCCESS, LPARAM};
use windows::Win32::Graphics::Dwm::DwmGetColorizationColor;
use windows::Win32::Graphics::Gdi::{
    COLOR_GRAYTEXT, COLOR_HIGHLIGHT, COLOR_HOTLIGHT, COLOR_WINDOW, COLOR_WINDOWTEXT, GetSysColor,
};
use windows::Win32::System::Registry::{
    HKEY_CURRENT_USER, REG_VALUE_TYPE, RRF_RT_REG_DWORD, RegGetValueW,
};
use windows::Win32::UI::Accessibility::{HCF_HIGHCONTRASTON, HIGHCONTRASTW, HIGHCONTRASTW_FLAGS};
use windows::Win32::UI::WindowsAndMessaging::{
    SPI_GETHIGHCONTRAST, SYSTEM_PARAMETERS_INFO_UPDATE_FLAGS, SystemParametersInfoW,
};
use windows::core::w;

/// Unpacks Win32 `ABGR` / `COLORREF` (`0xAABBGGRR` or `0x00BBGGRR`) into `(r, g, b)`.
#[inline]
pub const fn unpack_abgr(val: u32) -> (u8, u8, u8) {
    (
        (val & 0xFF) as u8,
        ((val >> 8) & 0xFF) as u8,
        ((val >> 16) & 0xFF) as u8,
    )
}

/// Unpacks Win32 `ARGB` (`0xAARRGGBB`) into `(r, g, b)`.
#[inline]
pub const fn unpack_argb(val: u32) -> (u8, u8, u8) {
    (
        ((val >> 16) & 0xFF) as u8,
        ((val >> 8) & 0xFF) as u8,
        (val & 0xFF) as u8,
    )
}

/// Queries `HKCU\Software\Microsoft\Windows\CurrentVersion\Themes\Personalize\AppsUseLightTheme`.
/// Defaults to `true` (dark) if the value is absent or unreadable.
pub fn system_is_dark() -> bool {
    let mut data: u32 = 0;
    let mut size: u32 = size_of::<u32>() as u32;
    let mut value_type = REG_VALUE_TYPE::default();
    let status = unsafe {
        RegGetValueW(
            HKEY_CURRENT_USER,
            w!("Software\\Microsoft\\Windows\\CurrentVersion\\Themes\\Personalize"),
            w!("AppsUseLightTheme"),
            RRF_RT_REG_DWORD,
            Some(&mut value_type),
            Some((&mut data as *mut u32).cast()),
            Some(&mut size),
        )
    };
    if status == ERROR_SUCCESS {
        data == 0
    } else {
        true
    }
}

/// Reads the live Windows 11 Accent Color (`DWM\AccentColor`, falling back to `DwmGetColorizationColor`).
pub fn system_accent_rgb() -> Option<(u8, u8, u8)> {
    let mut data: u32 = 0;
    let mut size: u32 = size_of::<u32>() as u32;
    let mut value_type = REG_VALUE_TYPE::default();
    let status = unsafe {
        RegGetValueW(
            HKEY_CURRENT_USER,
            w!("Software\\Microsoft\\Windows\\DWM"),
            w!("AccentColor"),
            RRF_RT_REG_DWORD,
            Some(&mut value_type),
            Some((&mut data as *mut u32).cast()),
            Some(&mut size),
        )
    };
    if status == ERROR_SUCCESS {
        return Some(unpack_abgr(data));
    }

    let mut argb: u32 = 0;
    let mut opaque = false.into();
    if unsafe { DwmGetColorizationColor(&mut argb, &mut opaque) }.is_ok() {
        return Some(unpack_argb(argb));
    }
    None
}

/// Returns `true` when Windows High Contrast / Contrast Theme is active.
pub fn system_high_contrast() -> bool {
    let mut hc = HIGHCONTRASTW {
        cbSize: size_of::<HIGHCONTRASTW>() as u32,
        ..Default::default()
    };
    let ok = unsafe {
        SystemParametersInfoW(
            SPI_GETHIGHCONTRAST,
            size_of::<HIGHCONTRASTW>() as u32,
            Some((&mut hc as *mut HIGHCONTRASTW).cast::<c_void>()),
            SYSTEM_PARAMETERS_INFO_UPDATE_FLAGS(0),
        )
    };
    ok.is_ok() && (hc.dwFlags & HCF_HIGHCONTRASTON) != HIGHCONTRASTW_FLAGS(0)
}

/// Builds an opaque, crisp `ThemeTokens` palette from Windows High Contrast system colors.
pub fn high_contrast_tokens() -> ThemeTokens {
    let (wr, wg, wb) = unpack_abgr(unsafe { GetSysColor(COLOR_WINDOW) });
    let (tr, tg, tb) = unpack_abgr(unsafe { GetSysColor(COLOR_WINDOWTEXT) });
    let (hr, hg, hb) = unpack_abgr(unsafe { GetSysColor(COLOR_HIGHLIGHT) });
    let (lr, lg, lb) = unpack_abgr(unsafe { GetSysColor(COLOR_HOTLIGHT) });
    let (gr, gg, gb) = unpack_abgr(unsafe { GetSysColor(COLOR_GRAYTEXT) });

    let win_lum = (0.2126 * wr as f32 + 0.7152 * wg as f32 + 0.0722 * wb as f32) / 255.0;
    let is_dark = win_lum < 0.5;
    let border = Color::rgba(tr, tg, tb, 0.75);
    let accent = if (hr, hg, hb) != (wr, wg, wb) {
        (hr, hg, hb)
    } else {
        (lr, lg, lb)
    };

    ThemeTokens {
        is_dark,
        glass_tint: Color::rgba(wr, wg, wb, 0.98),
        elevated_card: Color::rgba(wr, wg, wb, 0.98),
        border_top: border,
        border_bottom: border,
        divider: Color::rgba(tr, tg, tb, 0.45),
        selection_fill: Color::rgba(accent.0, accent.1, accent.2, 0.35),
        accent: Color::rgba(accent.0, accent.1, accent.2, 1.0),
        accent_soft: Color::rgba(accent.0, accent.1, accent.2, 0.25),
        text_primary: Color::rgba(tr, tg, tb, 1.0),
        text_secondary: Color::rgba(tr, tg, tb, 0.92),
        text_muted: Color::rgba(gr, gg, gb, 1.0),
        keycap_fill: Color::rgba(wr, wg, wb, 1.0),
        keycap_border: border,
        success: Color::rgba(lr, lg, lb, 1.0),
        warning: Color::rgba(lr, lg, lb, 1.0),
        danger: Color::rgba(accent.0, accent.1, accent.2, 1.0),
    }
}

/// Returns `true` if a `WM_SETTINGCHANGE` `lparam` references `"ImmersiveColorSet"`.
pub fn is_immersive_color_set_change(lparam: LPARAM) -> bool {
    const TARGET: &[u8] = b"ImmersiveColorSet";
    if lparam.0 == 0 {
        return false;
    }
    let ptr = lparam.0 as *const u16;
    for (idx, &expected) in TARGET.iter().enumerate() {
        let unit = unsafe { *ptr.add(idx) };
        if unit != expected as u16 {
            return false;
        }
    }
    unsafe { *ptr.add(TARGET.len()) == 0 }
}

/// Builds live theme tokens: High Contrast if active, otherwise Dark/Light + Windows Accent Color.
pub fn tokens_for_mode(is_dark: bool) -> ThemeTokens {
    if system_high_contrast() {
        return high_contrast_tokens();
    }
    let base = ThemeTokens::for_dark(is_dark);
    if let Some((r, g, b)) = system_accent_rgb() {
        base.with_accent(r, g, b)
    } else {
        base
    }
}

/// Returns the semantic color palette matching the given dark/light mode (without live OS accent).
#[inline]
pub const fn tokens_for_dark(is_dark: bool) -> ThemeTokens {
    ThemeTokens::for_dark(is_dark)
}

/// Reads the current system dark/light, accent, and high-contrast preferences.
#[inline]
pub fn current_theme_tokens() -> ThemeTokens {
    tokens_for_mode(system_is_dark())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn abgr_and_argb_unpack_correctly() {
        // #60A5FA in ABGR is 0xFFFAA560; in ARGB is 0xFF60A5FA.
        assert_eq!(unpack_abgr(0xFFFA_A560), (0x60, 0xA5, 0xFA));
        assert_eq!(unpack_argb(0xFF60_A5FA), (0x60, 0xA5, 0xFA));
    }

    #[test]
    fn accent_contrast_adjustment_keeps_readable_luminance() {
        let dark_navy = ThemeTokens::DARK.with_accent(10, 20, 60);
        let dark_lum = 0.2126 * dark_navy.accent.r
            + 0.7152 * dark_navy.accent.g
            + 0.0722 * dark_navy.accent.b;
        assert!(dark_lum >= 0.35, "dark accent too dim: {dark_lum}");

        let bright_yellow = ThemeTokens::LIGHT.with_accent(250, 245, 140);
        let light_lum = 0.2126 * bright_yellow.accent.r
            + 0.7152 * bright_yellow.accent.g
            + 0.0722 * bright_yellow.accent.b;
        assert!(light_lum <= 0.62, "light accent too bright: {light_lum}");
    }
}
