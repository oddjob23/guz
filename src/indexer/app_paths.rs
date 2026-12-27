//! Registry `App Paths` discovery and broken-shortcut recovery lookup.

use std::path::Path;

use windows::Win32::Foundation::{ERROR_NO_MORE_ITEMS, ERROR_SUCCESS};
use windows::Win32::System::Registry::{
    HKEY, HKEY_CURRENT_USER, HKEY_LOCAL_MACHINE, KEY_READ, REG_EXPAND_SZ, REG_SZ,
    REG_VALUE_TYPE, RegCloseKey, RegEnumKeyExW, RegOpenKeyExW, RegQueryValueExW,
};
use windows::core::PCWSTR;

use crate::core::{AppEntry, AppKind};

use super::{build_app_entry, expand_env_vars, to_wide, utf16_z_to_string};

const APP_PATHS_SUBKEY: &str = "SOFTWARE\\Microsoft\\Windows\\CurrentVersion\\App Paths";
const MAX_APP_PATHS_KEYS: u32 = 1_000;

struct RegKeyGuard(HKEY);

impl Drop for RegKeyGuard {
    fn drop(&mut self) {
        if !self.0.is_invalid() {
            unsafe {
                let _ = RegCloseKey(self.0);
            }
        }
    }
}

/// Scans both `HKLM` and `HKCU` `App Paths` registry keys.
pub fn scan_app_paths() -> Vec<AppEntry> {
    let mut entries = Vec::new();
    scan_hive(HKEY_LOCAL_MACHINE, "hklm", &mut entries);
    scan_hive(HKEY_CURRENT_USER, "hkcu", &mut entries);
    entries
}

fn scan_hive(root: HKEY, hive_tag: &str, out: &mut Vec<AppEntry>) {
    let subkey_w = to_wide(APP_PATHS_SUBKEY);
    let mut parent = HKEY::default();
    let status = unsafe {
        RegOpenKeyExW(
            root,
            PCWSTR::from_raw(subkey_w.as_ptr()),
            None,
            KEY_READ,
            &mut parent,
        )
    };
    if status != ERROR_SUCCESS {
        return;
    }
    let parent_guard = RegKeyGuard(parent);

    let mut name_buf = [0u16; 256];
    let path_val_w = to_wide("Path");

    for index in 0..MAX_APP_PATHS_KEYS {
        let mut name_len = name_buf.len() as u32;
        let err = unsafe {
            RegEnumKeyExW(
                parent_guard.0,
                index,
                Some(windows::core::PWSTR::from_raw(name_buf.as_mut_ptr())),
                &mut name_len,
                None,
                None,
                None,
                None,
            )
        };
        if err == ERROR_NO_MORE_ITEMS {
            break;
        }
        if err != ERROR_SUCCESS {
            continue;
        }

        let subkey_name = String::from_utf16_lossy(&name_buf[..name_len as usize]);
        let mut child = HKEY::default();
        let child_w = to_wide(&subkey_name);
        if unsafe {
            RegOpenKeyExW(
                parent_guard.0,
                PCWSTR::from_raw(child_w.as_ptr()),
                None,
                KEY_READ,
                &mut child,
            )
        } != ERROR_SUCCESS
        {
            continue;
        }
        let child_guard = RegKeyGuard(child);

        let Some(raw_exe) = read_reg_string(child_guard.0, PCWSTR::null()) else {
            continue;
        };
        let exe_path = expand_env_vars(&raw_exe).trim().trim_matches('"').to_string();
        if exe_path.is_empty() || !Path::new(&exe_path).is_file() {
            continue;
        }

        let working_dir = read_reg_string(child_guard.0, PCWSTR::from_raw(path_val_w.as_ptr()))
            .map(|p| expand_env_vars(&p).trim().trim_matches('"').trim_end_matches(';').to_string())
            .filter(|p| !p.is_empty() && Path::new(p).is_dir());

        let display_name = friendly_name_from_key(&subkey_name);
        if display_name.is_empty() {
            continue;
        }

        let modified = std::fs::metadata(&exe_path)
            .ok()
            .and_then(|m| m.modified().ok());

        out.push(build_app_entry(
            format!("apppath:{hive_tag}:{}", subkey_name.to_ascii_lowercase()),
            display_name,
            "Installed App".to_string(),
            exe_path.clone(),
            None,
            working_dir,
            None,
            Some(exe_path),
            AppKind::AppPath,
            modified,
        ));
    }
}

fn read_reg_string(key: HKEY, value_name: PCWSTR) -> Option<String> {
    let mut val_type = REG_VALUE_TYPE::default();
    let mut byte_len = 0u32;
    let first = unsafe {
        RegQueryValueExW(
            key,
            value_name,
            None,
            Some(&mut val_type),
            None,
            Some(&mut byte_len),
        )
    };
    if first != ERROR_SUCCESS || byte_len == 0 || byte_len > 32 * 1024 {
        return None;
    }
    if val_type != REG_SZ && val_type != REG_EXPAND_SZ {
        return None;
    }

    let mut data = vec![0u8; byte_len as usize];
    let second = unsafe {
        RegQueryValueExW(
            key,
            value_name,
            None,
            Some(&mut val_type),
            Some(data.as_mut_ptr()),
            Some(&mut byte_len),
        )
    };
    if second != ERROR_SUCCESS {
        return None;
    }

    let units = (byte_len as usize).min(data.len()) / 2;
    let mut wide = Vec::with_capacity(units);
    for chunk in data[..units * 2].chunks_exact(2) {
        wide.push(u16::from_le_bytes([chunk[0], chunk[1]]));
    }
    let s = utf16_z_to_string(&wide);
    (!s.trim().is_empty()).then_some(s)
}

fn friendly_name_from_key(subkey: &str) -> String {
    let stem = Path::new(subkey)
        .file_stem()
        .and_then(|s| s.to_str())
        .unwrap_or(subkey)
        .trim();
    if stem.is_empty() {
        return String::new();
    }

    // Preserve intentionally mixed-case identifiers (e.g. "PowerShell", "VSCode");
    // capitalize the leading ASCII letter of all-lowercase names (e.g. "brave" -> "Brave").
    if stem.chars().all(|c| !c.is_ascii_uppercase()) {
        let mut chars = stem.chars();
        if let Some(first) = chars.next() {
            let mut out = String::with_capacity(stem.len());
            for up in first.to_uppercase() {
                out.push(up);
            }
            out.push_str(chars.as_str());
            return out;
        }
    }

    stem.to_string()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn friendly_name_casing() {
        assert_eq!(friendly_name_from_key("brave.exe"), "Brave");
        assert_eq!(friendly_name_from_key("WinRAR.exe"), "WinRAR");
        assert_eq!(friendly_name_from_key("chrome.EXE"), "Chrome");
    }
}
