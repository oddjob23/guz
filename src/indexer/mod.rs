//! Asynchronous application indexer merging Start Menu `.lnk`, `shell:AppsFolder`,
//! registry `App Paths`, and passive custom/`%PATH%` binaries.

pub mod app_paths;
pub mod apps_folder;
pub mod lnk;
pub mod path_bins;
pub mod watcher;

use std::collections::{HashMap, HashSet};
use std::ffi::c_void;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Condvar, Mutex, RwLock};
use std::thread::{self, JoinHandle};
use std::time::SystemTime;

use windows::Win32::Foundation::{HWND, LPARAM, WPARAM};
use windows::Win32::System::Com::CoTaskMemFree;
use windows::Win32::UI::WindowsAndMessaging::PostMessageW;
use windows::core::PWSTR;

use crate::core::{AppEntry, AppKind, IndexSnapshot, SharedIndex, WM_APP_INDEX_READY};

use self::path_bins::PathScanConfig;
use self::watcher::{DEFAULT_DEBOUNCE, DirWatcher};

/// Runtime configuration for Luma's background application indexer.
#[derive(Debug, Clone, Default)]
pub struct IndexerConfig {
    pub path_bins: PathScanConfig,
}

struct WakeState {
    reindex_pending: bool,
    shutdown: bool,
    config: IndexerConfig,
}

/// Manages background app discovery, broken-shortcut recovery, and live Start Menu watching.
pub struct Indexer {
    shared: Arc<RwLock<SharedIndex>>,
    wake: Arc<(Mutex<WakeState>, Condvar)>,
    worker: Option<JoinHandle<()>>,
    watcher: Option<DirWatcher>,
}

impl Indexer {
    /// Creates and starts the background indexing thread and Start Menu watcher.
    ///
    /// When `notify_hwnd` is provided, posts `WM_APP_INDEX_READY` after each published snapshot.
    pub fn new(notify_hwnd: Option<HWND>, config: IndexerConfig) -> Self {
        let shared = Arc::new(RwLock::new(Arc::new(IndexSnapshot::default())));
        let wake = Arc::new((
            Mutex::new(WakeState {
                reindex_pending: true,
                shutdown: false,
                config,
            }),
            Condvar::new(),
        ));

        let notify_raw = notify_hwnd
            .filter(|h| !h.is_invalid())
            .map(|h| h.0 as isize);

        let shared_bg = Arc::clone(&shared);
        let wake_bg = Arc::clone(&wake);
        let worker = thread::Builder::new()
            .name("luma-indexer".to_string())
            .spawn(move || {
                let mut generation = 0u64;
                loop {
                    let config_snap = {
                        let (lock, cvar) = &*wake_bg;
                        let mut state = lock.lock().unwrap_or_else(|e| e.into_inner());
                        while !state.reindex_pending && !state.shutdown {
                            state = cvar.wait(state).unwrap_or_else(|e| e.into_inner());
                        }
                        if state.shutdown {
                            break;
                        }
                        state.reindex_pending = false;
                        state.config.clone()
                    };

                    generation = generation.wrapping_add(1);
                    let snap = Arc::new(run_once(&config_snap, generation));
                    let entry_count = snap.entries.len();

                    if let Ok(mut guard) = shared_bg.write() {
                        *guard = snap;
                    }

                    if let Some(raw) = notify_raw {
                        unsafe {
                            let _ = PostMessageW(
                                Some(HWND(raw as *mut c_void)),
                                WM_APP_INDEX_READY,
                                WPARAM(generation as usize),
                                LPARAM(entry_count as isize),
                            );
                        }
                    }
                }
            })
            .ok();

        let watch_dirs = lnk::start_menu_dirs();
        let wake_watch = Arc::clone(&wake);
        let watcher = if watch_dirs.is_empty() {
            None
        } else {
            Some(DirWatcher::start(watch_dirs, DEFAULT_DEBOUNCE, move || {
                let (lock, cvar) = &*wake_watch;
                let mut state = lock.lock().unwrap_or_else(|e| e.into_inner());
                if !state.shutdown {
                    state.reindex_pending = true;
                    cvar.notify_one();
                }
            }))
        };

        Self {
            shared,
            wake,
            worker,
            watcher,
        }
    }

    /// Returns a cheap cloned `Arc` to the latest immutable `IndexSnapshot`.
    pub fn snapshot(&self) -> SharedIndex {
        self.shared
            .read()
            .map(|g| Arc::clone(&g))
            .unwrap_or_else(|e| Arc::clone(&e.into_inner()))
    }

    /// Schedules an asynchronous re-index on the background worker.
    pub fn trigger_reindex(&self) {
        let (lock, cvar) = &*self.wake;
        let mut state = lock.lock().unwrap_or_else(|e| e.into_inner());
        if !state.shutdown {
            state.reindex_pending = true;
            cvar.notify_one();
        }
    }

    /// Updates scan configuration (for example custom directories) and re-indexes.
    pub fn update_config(&self, config: IndexerConfig) {
        let (lock, cvar) = &*self.wake;
        let mut state = lock.lock().unwrap_or_else(|e| e.into_inner());
        state.config = config;
        if !state.shutdown {
            state.reindex_pending = true;
            cvar.notify_one();
        }
    }

    /// Cleanly stops the directory watcher and joins the background indexer thread.
    pub fn shutdown(&mut self) {
        if let Some(mut watcher) = self.watcher.take() {
            watcher.shutdown();
        }
        {
            let (lock, cvar) = &*self.wake;
            let mut state = lock.lock().unwrap_or_else(|e| e.into_inner());
            state.shutdown = true;
            cvar.notify_all();
        }
        if let Some(worker) = self.worker.take() {
            let _ = worker.join();
        }
    }
}

impl Drop for Indexer {
    fn drop(&mut self) {
        self.shutdown();
    }
}

/// Executes a single synchronous indexing pass across all sources.
pub fn run_once(config: &IndexerConfig, generation: u64) -> IndexSnapshot {
    let mut broken_shortcuts = 0usize;
    let lnk_entries = lnk::scan_start_menu(&mut broken_shortcuts);
    let app_path_entries = app_paths::scan_app_paths();
    let apps_folder_entries = apps_folder::scan_apps_folder();
    let path_bin_entries = path_bins::scan_path_bins(&config.path_bins);

    merge_and_dedup(
        lnk_entries,
        app_path_entries,
        apps_folder_entries,
        path_bin_entries,
        broken_shortcuts,
        generation,
    )
}

fn merge_and_dedup(
    mut lnk_entries: Vec<AppEntry>,
    app_path_entries: Vec<AppEntry>,
    apps_folder_entries: Vec<AppEntry>,
    path_bin_entries: Vec<AppEntry>,
    broken_shortcuts: usize,
    generation: u64,
) -> IndexSnapshot {
    // Build fast recovery lookup from registry App Paths keyed by exe stem and display name.
    let mut recovery_by_stem: HashMap<String, &AppEntry> = HashMap::new();
    for entry in &app_path_entries {
        if let Some(stem) = Path::new(&entry.target)
            .file_stem()
            .and_then(|s| s.to_str())
        {
            recovery_by_stem
                .entry(stem.to_ascii_lowercase())
                .or_insert(entry);
        }
        recovery_by_stem
            .entry(entry.search_key.clone())
            .or_insert(entry);
    }

    // Attempt to recover zero-filled / broken shortcuts using App Paths.
    for entry in &mut lnk_entries {
        if entry.kind != AppKind::BrokenShortcut {
            continue;
        }
        if let Some(recovered) = find_recovery_target(&entry.search_key, &recovery_by_stem) {
            entry.target = recovered.target.clone();
            entry.working_dir = recovered.working_dir.clone();
            entry.icon_path = recovered.icon_path.clone();
            entry.kind = AppKind::AppPath;
            entry.subtitle = "Recovered from App Paths".to_string();
        }
    }

    let mut entries = Vec::with_capacity(
        lnk_entries.len() + app_path_entries.len() + apps_folder_entries.len() + path_bin_entries.len(),
    );
    let mut seen_targets: HashSet<String> = HashSet::new();
    let mut seen_names: HashSet<String> = HashSet::new();

    // Prefer Start Menu .lnk and modern shell:AppsFolder (Store/MSIX) over legacy App Paths stubs.
    for group in [lnk_entries, apps_folder_entries, app_path_entries, path_bin_entries] {
        for entry in group {
            let target_key = entry.target.trim().to_ascii_lowercase();
            let compact_name = compact_name_key(&entry.search_key);

            if !target_key.is_empty() && !seen_targets.insert(target_key) {
                continue;
            }
            if entry.kind != AppKind::Executable && !seen_names.insert(compact_name.clone()) {
                continue;
            }
            // Also avoid duplicating an executable whose name already exists as a primary app.
            if entry.kind == AppKind::Executable && seen_names.contains(&compact_name) {
                continue;
            }
            if entry.kind == AppKind::Executable {
                seen_names.insert(compact_name);
            }
            entries.push(entry);
        }
    }

    entries.sort_by(|a, b| a.search_key.cmp(&b.search_key).then_with(|| a.id.cmp(&b.id)));

    IndexSnapshot {
        entries,
        broken_shortcuts,
        generation,
    }
}

fn compact_name_key(s: &str) -> String {
    s.chars()
        .filter(|c| c.is_ascii_alphanumeric())
        .map(|c| c.to_ascii_lowercase())
        .collect()
}

fn find_recovery_target<'a>(
    search_key: &str,
    lookup: &HashMap<String, &'a AppEntry>,
) -> Option<&'a AppEntry> {
    if let Some(hit) = lookup.get(search_key) {
        return Some(*hit);
    }
    let compact: String = search_key.chars().filter(|c| c.is_alphanumeric()).collect();
    if let Some(hit) = lookup.get(&compact) {
        return Some(*hit);
    }
    if let Some(first_word) = search_key.split_whitespace().next() {
        if first_word.len() >= 3 {
            if let Some(hit) = lookup.get(first_word) {
                return Some(*hit);
            }
        }
    }
    None
}

/// Constructs an `AppEntry` with precomputed lowercased `search_key` and `acronym`.
#[allow(clippy::too_many_arguments)]
pub(crate) fn build_app_entry(
    id: String,
    name: String,
    subtitle: String,
    target: String,
    args: Option<String>,
    working_dir: Option<String>,
    aumid: Option<String>,
    icon_path: Option<String>,
    kind: AppKind,
    modified: Option<SystemTime>,
) -> AppEntry {
    let search_key = name.trim().to_lowercase();
    let acronym = compute_acronym(&name);
    AppEntry {
        id,
        name,
        subtitle,
        target,
        args,
        working_dir,
        aumid,
        icon_path,
        kind,
        modified,
        search_key,
        acronym,
    }
}

/// Computes a lowercase acronym for fast launcher queries (e.g. `"Windows Terminal"` -> `"wt"`).
pub fn compute_acronym(name: &str) -> String {
    let mut out = String::new();
    let mut word_start = true;
    let mut prev_lower = false;

    for ch in name.chars() {
        if ch.is_alphanumeric() {
            let is_upper = ch.is_uppercase();
            if word_start || (is_upper && prev_lower) {
                for lc in ch.to_lowercase() {
                    out.push(lc);
                }
            }
            word_start = false;
            prev_lower = ch.is_lowercase();
        } else {
            word_start = true;
            prev_lower = false;
        }
    }

    out
}

/// Encodes a Rust `&str` as a NUL-terminated UTF-16 vector for Win32 calls.
pub(crate) fn to_wide(s: &str) -> Vec<u16> {
    let mut wide: Vec<u16> = s.encode_utf16().collect();
    wide.push(0);
    wide
}

/// Decodes a NUL-terminated UTF-16 buffer into a `String`.
pub(crate) fn utf16_z_to_string(buf: &[u16]) -> String {
    let len = buf.iter().position(|&c| c == 0).unwrap_or(buf.len());
    String::from_utf16_lossy(&buf[..len])
}

/// Converts a COM-allocated `PWSTR` to a `String` and frees it with `CoTaskMemFree`.
pub(crate) fn pwstr_to_string_and_free(pwstr: PWSTR) -> String {
    if pwstr.is_null() {
        return String::new();
    }
    let out = unsafe {
        let mut len = 0usize;
        while *pwstr.0.add(len) != 0 {
            len += 1;
        }
        String::from_utf16_lossy(std::slice::from_raw_parts(pwstr.0, len))
    };
    unsafe { CoTaskMemFree(Some(pwstr.0 as *const c_void)) };
    out
}

/// Expands `%VAR%` environment placeholders without requiring extra Win32 feature flags.
pub(crate) fn expand_env_vars(input: &str) -> String {
    if !input.contains('%') {
        return input.to_string();
    }

    let mut out = String::with_capacity(input.len());
    let chars: Vec<char> = input.chars().collect();
    let mut i = 0usize;
    while i < chars.len() {
        if chars[i] == '%' {
            if let Some(rel_end) = chars[i + 1..].iter().position(|&c| c == '%') {
                let end = i + 1 + rel_end;
                if end > i + 1 {
                    let var_name: String = chars[i + 1..end].iter().collect();
                    if let Ok(val) = std::env::var(&var_name) {
                        out.push_str(&val);
                        i = end + 1;
                        continue;
                    }
                }
            }
        }
        out.push(chars[i]);
        i += 1;
    }
    out
}

/// Builds a deterministic synthetic index for `--perf-smoke` and fuzzy-matcher benchmarks.
pub fn build_synthetic_index(count: usize) -> IndexSnapshot {
    const BASES: &[(&str, &str, AppKind)] = &[
        ("Windows Terminal", "C:\\Windows\\System32\\wt.exe", AppKind::Win32),
        ("Visual Studio Code", "C:\\Users\\Dev\\AppData\\Local\\Programs\\Microsoft VS Code\\Code.exe", AppKind::Win32),
        ("Brave Browser", "C:\\Program Files\\BraveSoftware\\Brave-Browser\\Application\\brave.exe", AppKind::AppPath),
        ("Microsoft Edge", "C:\\Program Files (x86)\\Microsoft\\Edge\\Application\\msedge.exe", AppKind::Win32),
        ("File Explorer", "C:\\Windows\\explorer.exe", AppKind::Win32),
        ("PowerShell", "C:\\Program Files\\PowerShell\\7\\pwsh.exe", AppKind::Win32),
        ("Task Manager", "C:\\Windows\\System32\\Taskmgr.exe", AppKind::Win32),
        ("Settings", "shell:AppsFolder\\windows.immersivecontrolpanel_cw5n1h2txyewy!microsoft.windows.immersivecontrolpanel", AppKind::Uwp),
        ("Calculator", "shell:AppsFolder\\Microsoft.WindowsCalculator_8wekyb3d8bbwe!App", AppKind::Uwp),
        ("Notepad", "C:\\Windows\\System32\\notepad.exe", AppKind::Win32),
        ("Dell Display Manager", "C:\\Program Files\\Dell\\Dell Display Manager\\ddm.exe", AppKind::Win32),
        ("Discord", "C:\\Users\\Dev\\AppData\\Local\\Discord\\Update.exe", AppKind::Win32),
        ("Spotify", "C:\\Users\\Dev\\AppData\\Roaming\\Spotify\\Spotify.exe", AppKind::Win32),
        ("Obsidian", "C:\\Users\\Dev\\AppData\\Local\\Obsidian\\Obsidian.exe", AppKind::Win32),
        ("Steam", "C:\\Program Files (x86)\\Steam\\steam.exe", AppKind::Win32),
        ("Git Bash", "C:\\Program Files\\Git\\git-bash.exe", AppKind::Win32),
        ("Docker Desktop", "C:\\Program Files\\Docker\\Docker\\Docker Desktop.exe", AppKind::Win32),
        ("Paint", "shell:AppsFolder\\Microsoft.Paint_8wekyb3d8bbwe!App", AppKind::Uwp),
        ("Snipping Tool", "shell:AppsFolder\\Microsoft.ScreenSketch_8wekyb3d8bbwe!App", AppKind::Uwp),
        ("Resource Monitor", "C:\\Windows\\System32\\perfmon.exe", AppKind::Win32),
    ];

    const PREFIXES: &[&str] = &[
        "Alpha", "Beta", "Core", "Delta", "Echo", "Forge", "Grid", "Hyper", "Ion", "Jade",
        "Kilo", "Luma", "Meta", "Nova", "Omni", "Pulse", "Quark", "Relay", "Spark", "Tempo",
    ];

    let mut entries = Vec::with_capacity(count);
    for i in 0..count {
        if i < BASES.len() {
            let (name, target, kind) = BASES[i];
            let aumid = if kind == AppKind::Uwp {
                target.strip_prefix("shell:AppsFolder\\").map(str::to_string)
            } else {
                None
            };
            entries.push(build_app_entry(
                format!("synth:{i}"),
                name.to_string(),
                "Synthetic App".to_string(),
                target.to_string(),
                None,
                None,
                aumid,
                Some(target.to_string()),
                kind,
                None,
            ));
        } else {
            let base = BASES[i % BASES.len()];
            let pfx = PREFIXES[(i / BASES.len()) % PREFIXES.len()];
            let name = format!("{pfx} {} {}", base.0, i);
            let target = format!("C:\\Apps\\synthetic_{i}\\app_{i}.exe");
            entries.push(build_app_entry(
                format!("synth:{i}"),
                name,
                "Synthetic Tool".to_string(),
                target.clone(),
                None,
                None,
                None,
                Some(target),
                base.2,
                None,
            ));
        }
    }

    IndexSnapshot {
        entries,
        broken_shortcuts: 0,
        generation: 1,
    }
}

/// Helper returning `%LocalAppData%\luma` for persistent caches/stores.
pub(crate) fn luma_data_dir() -> Option<PathBuf> {
    std::env::var_os("LOCALAPPDATA").map(|p| PathBuf::from(p).join("luma"))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn acronym_computation() {
        assert_eq!(compute_acronym("Windows Terminal"), "wt");
        assert_eq!(compute_acronym("Visual Studio Code"), "vsc");
        assert_eq!(compute_acronym("PowerShell"), "ps");
        assert_eq!(compute_acronym("Brave Browser"), "bb");
    }

    #[test]
    fn broken_shortcut_recovery() {
        let broken = build_app_entry(
            "broken:brave".into(),
            "Brave".into(),
            "Broken shortcut".into(),
            String::new(),
            None,
            None,
            None,
            None,
            AppKind::BrokenShortcut,
            None,
        );
        let app_path = build_app_entry(
            "apppath:brave".into(),
            "Brave".into(),
            "Installed App".into(),
            "C:\\Program Files\\BraveSoftware\\Brave-Browser\\Application\\brave.exe".into(),
            None,
            None,
            None,
            Some("C:\\Program Files\\BraveSoftware\\Brave-Browser\\Application\\brave.exe".into()),
            AppKind::AppPath,
            None,
        );
        let snap = merge_and_dedup(vec![broken], vec![app_path], vec![], vec![], 1, 1);
        assert_eq!(snap.broken_shortcuts, 1);
        assert_eq!(snap.entries.len(), 1);
        assert_eq!(snap.entries[0].kind, AppKind::AppPath);
        assert!(snap.entries[0].target.ends_with("brave.exe"));
    }

    #[test]
    fn deduplicates_snipping_tool_uwp_over_app_path() {
        let uwp = build_app_entry(
            "uwp:microsoft.screensketch!app".into(),
            "Snipping Tool".into(),
            "Microsoft Store App".into(),
            "shell:AppsFolder\\Microsoft.ScreenSketch!App".into(),
            None,
            None,
            Some("Microsoft.ScreenSketch!App".into()),
            None,
            AppKind::Uwp,
            None,
        );
        let app_path = build_app_entry(
            "apppath:snippingtool".into(),
            "SnippingTool".into(),
            "Installed App".into(),
            "C:\\Windows\\System32\\SnippingTool.exe".into(),
            None,
            None,
            None,
            None,
            AppKind::AppPath,
            None,
        );
        let snap = merge_and_dedup(vec![], vec![app_path], vec![uwp], vec![], 0, 1);
        assert_eq!(snap.entries.len(), 1);
        assert_eq!(snap.entries[0].kind, AppKind::Uwp);
        assert_eq!(snap.entries[0].name, "Snipping Tool");
    }

    #[test]
    fn synthetic_index_count() {
        let snap = build_synthetic_index(2_000);
        assert_eq!(snap.entries.len(), 2_000);
    }
}
