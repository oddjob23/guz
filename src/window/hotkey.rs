//! Global hotkey registration with automatic conflict fallback (`Alt+Space` -> `Ctrl+Space`).

use windows::Win32::Foundation::{GetLastError, HWND};
use windows::Win32::UI::Input::KeyboardAndMouse::{
    HOT_KEY_MODIFIERS, MOD_ALT, MOD_CONTROL, MOD_NOREPEAT, MOD_SHIFT, MOD_WIN, RegisterHotKey,
    UnregisterHotKey, VK_ESCAPE, VK_OEM_1, VK_OEM_2, VK_OEM_3, VK_OEM_COMMA, VK_OEM_MINUS,
    VK_OEM_PERIOD, VK_OEM_PLUS, VK_RETURN, VK_SPACE, VK_TAB,
};

pub const DEFAULT_HOTKEY_SPEC: &str = "Alt+Space";
pub const HOTKEY_ID: i32 = 1;
const FALLBACK_LABEL: &str = "Ctrl+Space";

/// Outcome of registering the global wake hotkey.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum HotkeyRegistration {
    Primary,
    Fallback(&'static str),
    Failed(u32),
}

/// RAII wrapper around `RegisterHotKey` / `UnregisterHotKey`.
pub struct HotkeyManager {
    hwnd: HWND,
    registered: bool,
    configured: bool,
    modifiers: u32,
    vk: u32,
    label: String,
}

impl HotkeyManager {
    pub fn new(hwnd: HWND) -> Self {
        Self {
            hwnd,
            registered: false,
            configured: false,
            modifiers: MOD_ALT.0 | MOD_NOREPEAT.0,
            vk: VK_SPACE.0 as u32,
            label: "Alt + Space".to_string(),
        }
    }

    /// Registers `(modifiers, vk)` (automatically adding `MOD_NOREPEAT`).
    /// Falls back to `Ctrl+Space` if registration fails due to a conflict.
    pub fn register(&mut self, modifiers: u32, vk: u32, label: String) -> HotkeyRegistration {
        self.unregister();

        let mods = modifiers | MOD_NOREPEAT.0;
        if unsafe { RegisterHotKey(Some(self.hwnd), HOTKEY_ID, HOT_KEY_MODIFIERS(mods), vk).is_ok() }
        {
            self.registered = true;
            self.configured = true;
            self.modifiers = mods;
            self.vk = vk;
            self.label = label;
            return HotkeyRegistration::Primary;
        }

        let primary_err = unsafe { GetLastError().0 };
        let fb_mods = MOD_CONTROL.0 | MOD_NOREPEAT.0;
        let fb_vk = VK_SPACE.0 as u32;
        if (mods, vk) != (fb_mods, fb_vk)
            && unsafe {
                RegisterHotKey(Some(self.hwnd), HOTKEY_ID, HOT_KEY_MODIFIERS(fb_mods), fb_vk)
                    .is_ok()
            }
        {
            self.registered = true;
            self.configured = true;
            self.modifiers = fb_mods;
            self.vk = fb_vk;
            self.label = "Ctrl + Space".to_string();
            return HotkeyRegistration::Fallback(FALLBACK_LABEL);
        }

        self.label = label;
        HotkeyRegistration::Failed(primary_err)
    }

    /// Re-registers the previously configured hotkey after dynamic pause/unregister.
    pub fn reregister(&mut self) -> bool {
        if self.registered {
            return true;
        }
        if !self.configured {
            return false;
        }
        let ok = unsafe {
            RegisterHotKey(
                Some(self.hwnd),
                HOTKEY_ID,
                HOT_KEY_MODIFIERS(self.modifiers),
                self.vk,
            )
            .is_ok()
        };
        self.registered = ok;
        ok
    }

    /// Parses a human-readable spec like `"Alt+Space"` or `"Ctrl+Shift+K"` and registers it.
    /// Falls back to `Alt+Space` when `spec` cannot be parsed.
    pub fn register_spec(&mut self, spec: &str) -> HotkeyRegistration {
        let (mods, vk, label) = parse_hotkey(spec)
            .unwrap_or_else(|| (MOD_ALT.0 | MOD_NOREPEAT.0, VK_SPACE.0 as u32, "Alt + Space".to_string()));
        self.register(mods, vk, label)
    }

    pub fn unregister(&mut self) {
        if self.registered {
            unsafe {
                let _ = UnregisterHotKey(Some(self.hwnd), HOTKEY_ID);
            }
            self.registered = false;
        }
    }

    #[inline]
    pub fn label(&self) -> &str {
        &self.label
    }

    #[inline]
    pub fn is_registered(&self) -> bool {
        self.registered
    }
}

impl Drop for HotkeyManager {
    fn drop(&mut self) {
        self.unregister();
    }
}

/// Parses a hotkey string such as `"Alt+Space"`, `"Ctrl+Shift+P"`, or `"Win+F2"`.
/// Returns `(modifiers_with_norepeat, vk_code, display_label)`.
pub fn parse_hotkey(spec: &str) -> Option<(u32, u32, String)> {
    let mut mods: u32 = 0;
    let mut key_vk: Option<u32> = None;
    let mut key_label = String::new();

    for raw in spec.split('+') {
        let part = raw.trim();
        if part.is_empty() {
            continue;
        }
        let lower = part.to_ascii_lowercase();
        match lower.as_str() {
            "alt" | "menu" => mods |= MOD_ALT.0,
            "ctrl" | "control" => mods |= MOD_CONTROL.0,
            "shift" => mods |= MOD_SHIFT.0,
            "win" | "super" | "meta" => mods |= MOD_WIN.0,
            "space" => {
                key_vk = Some(VK_SPACE.0 as u32);
                key_label.clear();
                key_label.push_str("Space");
            }
            "enter" | "return" => {
                key_vk = Some(VK_RETURN.0 as u32);
                key_label.clear();
                key_label.push_str("Enter");
            }
            "tab" => {
                key_vk = Some(VK_TAB.0 as u32);
                key_label.clear();
                key_label.push_str("Tab");
            }
            "esc" | "escape" => {
                key_vk = Some(VK_ESCAPE.0 as u32);
                key_label.clear();
                key_label.push_str("Esc");
            }
            ";" | "semicolon" => {
                key_vk = Some(VK_OEM_1.0 as u32);
                key_label.clear();
                key_label.push(';');
            }
            "/" | "slash" => {
                key_vk = Some(VK_OEM_2.0 as u32);
                key_label.clear();
                key_label.push('/');
            }
            "`" | "grave" | "tilde" => {
                key_vk = Some(VK_OEM_3.0 as u32);
                key_label.clear();
                key_label.push('`');
            }
            "," | "comma" => {
                key_vk = Some(VK_OEM_COMMA.0 as u32);
                key_label.clear();
                key_label.push(',');
            }
            "-" | "minus" => {
                key_vk = Some(VK_OEM_MINUS.0 as u32);
                key_label.clear();
                key_label.push('-');
            }
            "." | "period" => {
                key_vk = Some(VK_OEM_PERIOD.0 as u32);
                key_label.clear();
                key_label.push('.');
            }
            "=" | "plus" | "equal" => {
                key_vk = Some(VK_OEM_PLUS.0 as u32);
                key_label.clear();
                key_label.push('=');
            }
            s if s.starts_with('f') && s.len() >= 2 => {
                let n: u32 = s[1..].parse().ok()?;
                if !(1..=24).contains(&n) {
                    return None;
                }
                key_vk = Some(0x70 + (n - 1));
                key_label.clear();
                key_label.push('F');
                key_label.push_str(&s[1..]);
            }
            s if s.len() == 1 => {
                let b = s.as_bytes()[0];
                if b.is_ascii_alphanumeric() {
                    let up = b.to_ascii_uppercase();
                    key_vk = Some(up as u32);
                    key_label.clear();
                    key_label.push(up as char);
                } else {
                    return None;
                }
            }
            _ => return None,
        }
    }

    let vk = key_vk?;
    if mods == 0 {
        return None;
    }

    let mut label = String::with_capacity(24);
    let mut push_mod = |name: &str| {
        if !label.is_empty() {
            label.push_str(" + ");
        }
        label.push_str(name);
    };
    if (mods & MOD_CONTROL.0) != 0 {
        push_mod("Ctrl");
    }
    if (mods & MOD_ALT.0) != 0 {
        push_mod("Alt");
    }
    if (mods & MOD_SHIFT.0) != 0 {
        push_mod("Shift");
    }
    if (mods & MOD_WIN.0) != 0 {
        push_mod("Win");
    }
    push_mod(&key_label);

    Some((mods | MOD_NOREPEAT.0, vk, label))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parse_standard_hotkeys() {
        let (mods, vk, label) = parse_hotkey("Alt+Space").expect("valid");
        assert_eq!(mods, MOD_ALT.0 | MOD_NOREPEAT.0);
        assert_eq!(vk, VK_SPACE.0 as u32);
        assert_eq!(label, "Alt + Space");

        let (mods, vk, label) = parse_hotkey("ctrl + shift + f12").expect("valid");
        assert_eq!(mods, MOD_CONTROL.0 | MOD_SHIFT.0 | MOD_NOREPEAT.0);
        assert_eq!(vk, 0x7B);
        assert_eq!(label, "Ctrl + Shift + F12");

        assert!(parse_hotkey("Space").is_none());
    }
}
