//! Enumeration of `shell:AppsFolder` for Win32 and UWP/MSIX Store apps.

use std::collections::HashSet;
use std::path::Path;

use windows::Win32::UI::Shell::{
    BHID_EnumItems, IEnumShellItems, IShellItem, SHCreateItemFromParsingName,
    SIGDN_DESKTOPABSOLUTEPARSING, SIGDN_FILESYSPATH, SIGDN_NORMALDISPLAY,
};
use windows::core::PCWSTR;

use crate::core::{AppEntry, AppKind};

use super::lnk::{ComGuard, is_noise_shortcut};
use super::{build_app_entry, pwstr_to_string_and_free, to_wide};

const MAX_APPS_FOLDER_ITEMS: usize = 2_000;

/// Discovers installed Win32 and UWP/MSIX apps exposed under `shell:AppsFolder`.
///
/// Uses `SIGDN_NORMALDISPLAY` for the human-readable title and
/// `SIGDN_DESKTOPABSOLUTEPARSING` (the AUMID/parsing-name constant in Windows SDK /
/// `windows 0.101.0`) for launch activation.
pub fn scan_apps_folder() -> Vec<AppEntry> {
    let empty_names = HashSet::new();
    let empty_targets = HashSet::new();
    scan_apps_folder_filtered(&empty_names, &empty_targets)
}

/// Discovers installed Win32 and UWP/MSIX apps exposed under `shell:AppsFolder`,
/// skipping redundant `SIGDN_FILESYSPATH` + `Path::exists()` probes for items already
/// resolved from Start Menu `.lnk` files.
pub fn scan_apps_folder_filtered(
    seen_names: &HashSet<String>,
    seen_targets: &HashSet<String>,
) -> Vec<AppEntry> {
    let _com = ComGuard::init_sta();
    let mut entries = Vec::new();

    let parsing_root = to_wide("shell:AppsFolder");
    let folder: IShellItem = match unsafe {
        SHCreateItemFromParsingName(PCWSTR::from_raw(parsing_root.as_ptr()), None)
    } {
        Ok(item) => item,
        Err(_) => return entries,
    };

    let enum_items: IEnumShellItems = match unsafe { folder.BindToHandler(None, &BHID_EnumItems) } {
        Ok(e) => e,
        Err(_) => return entries,
    };

    let mut batch: [Option<IShellItem>; 32] = Default::default();
    loop {
        if entries.len() >= MAX_APPS_FOLDER_ITEMS {
            break;
        }
        let mut fetched = 0u32;
        let _ = unsafe { enum_items.Next(&mut batch, Some(&mut fetched)) };
        if fetched == 0 {
            break;
        }

        for slot in batch.iter_mut().take(fetched as usize) {
            let Some(item) = slot.take() else {
                continue;
            };
            if entries.len() >= MAX_APPS_FOLDER_ITEMS {
                break;
            }

            let name = unsafe { item.GetDisplayName(SIGDN_NORMALDISPLAY) }
                .ok()
                .map(pwstr_to_string_and_free)
                .unwrap_or_default();
            let name = name.trim().to_string();
            if name.is_empty() || is_noise_shortcut(&name) {
                continue;
            }

            let parsing_name = unsafe { item.GetDisplayName(SIGDN_DESKTOPABSOLUTEPARSING) }
                .ok()
                .map(pwstr_to_string_and_free)
                .unwrap_or_default();
            let parsing_name = parsing_name.trim().to_string();
            if parsing_name.is_empty() {
                continue;
            }

            let is_uwp_aumid = parsing_name.contains('!');
            if !is_uwp_aumid {
                let compact = super::compact_name_key(&name);
                if (!compact.is_empty() && seen_names.contains(&compact))
                    || seen_targets.contains(&parsing_name.to_ascii_lowercase())
                {
                    continue;
                }
            }

            let shell_icon = format!("shell:AppsFolder\\{parsing_name}");

            if is_uwp_aumid {
                entries.push(build_app_entry(
                    format!("uwp:{}", parsing_name.to_ascii_lowercase()),
                    name,
                    "Microsoft Store App".to_string(),
                    shell_icon.clone(),
                    None,
                    None,
                    Some(parsing_name),
                    Some(shell_icon),
                    AppKind::Uwp,
                    None,
                ));
                continue;
            }

            let fs_path = unsafe { item.GetDisplayName(SIGDN_FILESYSPATH) }
                .ok()
                .map(pwstr_to_string_and_free)
                .map(|s| s.trim().to_string())
                .filter(|s| !s.is_empty());

            if let Some(ref p) = fs_path
                && seen_targets.contains(&p.to_ascii_lowercase())
            {
                continue;
            }

            if let Some(exe_path) = fs_path.filter(|p| Path::new(p).exists()) {
                entries.push(build_app_entry(
                    format!("apps:{}", exe_path.to_ascii_lowercase()),
                    name,
                    "Application".to_string(),
                    exe_path.clone(),
                    None,
                    None,
                    None,
                    Some(exe_path),
                    AppKind::Win32,
                    None,
                ));
            } else {
                let is_uwp = parsing_name.contains('!') || !looks_like_fs_path(&parsing_name);
                if is_uwp {
                    entries.push(build_app_entry(
                        format!("uwp:{}", parsing_name.to_ascii_lowercase()),
                        name,
                        "Microsoft Store App".to_string(),
                        shell_icon.clone(),
                        None,
                        None,
                        Some(parsing_name),
                        Some(shell_icon),
                        AppKind::Uwp,
                        None,
                    ));
                } else {
                    entries.push(build_app_entry(
                        format!("apps:{}", parsing_name.to_ascii_lowercase()),
                        name,
                        "Application".to_string(),
                        parsing_name.clone(),
                        None,
                        None,
                        None,
                        Some(parsing_name),
                        AppKind::Win32,
                        None,
                    ));
                }
            }
        }
    }

    entries
}

fn looks_like_fs_path(s: &str) -> bool {
    let bytes = s.as_bytes();
    (bytes.len() >= 3 && bytes[0].is_ascii_alphabetic() && bytes[1] == b':')
        || s.starts_with("\\\\")
}
