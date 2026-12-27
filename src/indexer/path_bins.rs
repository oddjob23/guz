//! Passive, bounded filesystem scan of user-configured executable directories
//! and optional `%PATH%` `.exe` binaries.

use std::collections::HashSet;
use std::path::{Path, PathBuf};

use crate::core::{AppEntry, AppKind};

use super::build_app_entry;

/// Controls passive executable discovery outside Start Menu / `shell:AppsFolder`.
#[derive(Debug, Clone)]
pub struct PathScanConfig {
    /// User-configured portable tool folders or direct `.exe` file paths
    /// (for example, `C:\Program Files\Riot Vanguard\vgtray.exe` when opted in).
    pub custom_dirs: Vec<PathBuf>,
    /// When `true`, passively scans `%PATH%` directories for `.exe` tools.
    pub include_path_env: bool,
    /// Hard upper bound on total discovered executables.
    pub max_entries: usize,
    /// Hard upper bound per directory so `System32` never stalls startup.
    pub max_per_dir: usize,
}

impl Default for PathScanConfig {
    fn default() -> Self {
        Self {
            custom_dirs: Vec::new(),
            include_path_env: false,
            max_entries: 400,
            max_per_dir: 120,
        }
    }
}

/// Passively scans configured custom paths and optionally `%PATH%` for `.exe` files.
/// Never inspects or interacts with running processes.
pub fn scan_path_bins(config: &PathScanConfig) -> Vec<AppEntry> {
    let mut entries = Vec::new();
    let mut seen = HashSet::new();

    for target in &config.custom_dirs {
        if entries.len() >= config.max_entries {
            break;
        }
        if target.is_file() {
            maybe_push_exe(target, "Custom Executable", &mut seen, &mut entries);
        } else if target.is_dir() {
            scan_dir(
                target,
                "Portable Tool",
                config.max_per_dir,
                config.max_entries,
                &mut seen,
                &mut entries,
            );
        }
    }

    if config.include_path_env && entries.len() < config.max_entries {
        if let Ok(path_var) = std::env::var("PATH") {
            for part in path_var.split(';') {
                if entries.len() >= config.max_entries {
                    break;
                }
                let trimmed = part.trim().trim_matches('"');
                if trimmed.is_empty() {
                    continue;
                }
                let dir = Path::new(trimmed);
                if should_skip_path_dir(dir) || !dir.is_dir() {
                    continue;
                }
                scan_dir(
                    dir,
                    "PATH Command",
                    config.max_per_dir,
                    config.max_entries,
                    &mut seen,
                    &mut entries,
                );
            }
        }
    }

    entries
}

fn should_skip_path_dir(dir: &Path) -> bool {
    let lower = dir.to_string_lossy().to_ascii_lowercase();
    lower.contains("\\system32\\wbem")
        || lower.contains("\\system32\\downlevel")
        || lower.contains("\\windowsapps")
}

fn scan_dir(
    dir: &Path,
    subtitle: &str,
    max_per_dir: usize,
    max_total: usize,
    seen: &mut HashSet<String>,
    out: &mut Vec<AppEntry>,
) {
    let Ok(read_dir) = std::fs::read_dir(dir) else {
        return;
    };

    let mut per_dir = 0usize;
    for item in read_dir.flatten() {
        if out.len() >= max_total || per_dir >= max_per_dir {
            break;
        }
        let Ok(ft) = item.file_type() else {
            continue;
        };
        if !ft.is_file() {
            continue;
        }
        let path = item.path();
        if maybe_push_exe(&path, subtitle, seen, out) {
            per_dir += 1;
        }
    }
}

fn maybe_push_exe(
    path: &Path,
    subtitle: &str,
    seen: &mut HashSet<String>,
    out: &mut Vec<AppEntry>,
) -> bool {
    let is_exe = path
        .extension()
        .and_then(|e| e.to_str())
        .is_some_and(|e| e.eq_ignore_ascii_case("exe"));
    if !is_exe {
        return false;
    }

    let path_str = path.to_string_lossy().to_string();
    let dedup_key = path_str.to_ascii_lowercase();
    if !seen.insert(dedup_key.clone()) {
        return false;
    }

    let name = path
        .file_stem()
        .and_then(|s| s.to_str())
        .unwrap_or("")
        .trim()
        .to_string();
    if name.is_empty() {
        return false;
    }

    let working_dir = path.parent().map(|p| p.to_string_lossy().to_string());
    let modified = std::fs::metadata(path).ok().and_then(|m| m.modified().ok());

    out.push(build_app_entry(
        format!("bin:{dedup_key}"),
        name,
        subtitle.to_string(),
        path_str.clone(),
        None,
        working_dir,
        None,
        Some(path_str),
        AppKind::Executable,
        modified,
    ));
    true
}
