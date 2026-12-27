//! Windows 11 system theme detection and live change matching.

use crate::core::ThemeTokens;
use windows::Win32::Foundation::{ERROR_SUCCESS, LPARAM};
use windows::Win32::System::Registry::{
    HKEY_CURRENT_USER, REG_VALUE_TYPE, RRF_RT_REG_DWORD, RegGetValueW,
};
use windows::core::w;

/// Queries `HKCU\Software\Microsoft\Windows\CurrentVersion\Themes\Personalize\AppsUseLightTheme`.
/// Defaults to `true` (dark) if the value is absent or unreadable.
pub fn system_is_dark() -> bool {
    let mut data: u32 = 0;
    let mut size: u32 = std::mem::size_of::<u32>() as u32;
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

/// Returns the semantic color palette matching the given dark/light mode.
#[inline]
pub const fn tokens_for_dark(is_dark: bool) -> ThemeTokens {
    ThemeTokens::for_dark(is_dark)
}

/// Reads the current system dark/light preference and returns its theme tokens.
#[inline]
pub fn current_theme_tokens() -> ThemeTokens {
    ThemeTokens::for_dark(system_is_dark())
}
