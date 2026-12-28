//! Asynchronous application indexer merging Start Menu `.lnk`, `shell:AppsFolder`,
//! registry `App Paths`, and passive custom/`%PATH%` binaries.

pub mod app_paths;
pub mod apps_folder;
pub mod lnk;
pub mod path_bins;
pub mod watcher;

use std::collections::{HashMap, HashSet};
use std::ffi::c_void;
use std::fs::{self, File};
use std::io::{BufWriter, Read, Write};
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex, RwLock};
use std::thread::{self, JoinHandle};
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use windows::Win32::Foundation::{HWND, LPARAM, WPARAM};
use windows::Win32::System::Com::CoTaskMemFree;
use windows::Win32::UI::WindowsAndMessaging::PostMessageW;
use windows::core::PWSTR;

use crate::core::{AppEntry, AppKind, IndexSnapshot, SharedIndex, WM_APP_INDEX_READY};

use self::path_bins::PathScanConfig;
use self::watcher::{DEFAULT_DEBOUNCE, DirWatcher};

const APPS_CACHE_MAGIC: &[u8; 8] = b"GUZAPP01";
const APPS_CACHE_VERSION: u32 = 1;
const MAX_CACHED_APPS: usize = 4_096;

/// Runtime configuration for Guz's background application indexer.
#[derive(Debug, Clone, Default)]
pub struct IndexerConfig {
    pub path_bins: PathScanConfig,
}

struct WorkerControl {
    running: bool,
    reindex_pending: bool,
    shutdown: bool,
    generation: u64,
    config: IndexerConfig,
    handle: Option<JoinHandle<()>>,
}

/// Manages instant cold-cached app discovery, exit-on-idle background refresh, and Start Menu watching.
pub struct Indexer {
    shared: Arc<RwLock<SharedIndex>>,
    ctrl: Arc<Mutex<WorkerControl>>,
    notify_raw: Option<isize>,
    watcher: Option<DirWatcher>,
}

impl Indexer {
    /// Creates the indexer, immediately seeding from `%LocalAppData%\guz\apps.cache` (< 1 ms)
    /// when present, and spawns a short-lived background refresh thread that exits when done.
    pub fn new(notify_hwnd: Option<HWND>, config: IndexerConfig) -> Self {
        let initial = load_apps_cache_default().unwrap_or_default();
        let shared = Arc::new(RwLock::new(Arc::new(initial)));
        let notify_raw = notify_hwnd
            .filter(|h| !h.is_invalid())
            .map(|h| h.0 as isize);
        let ctrl = Arc::new(Mutex::new(WorkerControl {
            running: false,
            reindex_pending: false,
            shutdown: false,
            generation: 0,
            config,
            handle: None,
        }));

        spawn_indexer_if_needed(&shared, &ctrl, notify_raw);

        let watch_dirs = lnk::start_menu_dirs();
        let shared_w = Arc::clone(&shared);
        let ctrl_w = Arc::clone(&ctrl);
        let watcher = if watch_dirs.is_empty() {
            None
        } else {
            Some(DirWatcher::start(watch_dirs, DEFAULT_DEBOUNCE, move || {
                spawn_indexer_if_needed(&shared_w, &ctrl_w, notify_raw);
            }))
        };

        Self {
            shared,
            ctrl,
            notify_raw,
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

    /// Schedules an asynchronous re-index on an on-demand background worker.
    pub fn trigger_reindex(&self) {
        spawn_indexer_if_needed(&self.shared, &self.ctrl, self.notify_raw);
    }

    /// Updates scan configuration (for example custom directories) and re-indexes.
    pub fn update_config(&self, config: IndexerConfig) {
        if let Ok(mut c) = self.ctrl.lock() {
            c.config = config;
        }
        spawn_indexer_if_needed(&self.shared, &self.ctrl, self.notify_raw);
    }

    /// Cleanly stops the directory watcher and joins any active background indexer thread.
    pub fn shutdown(&mut self) {
        if let Some(mut watcher) = self.watcher.take() {
            watcher.shutdown();
        }
        let handle = {
            let mut c = self.ctrl.lock().unwrap_or_else(|e| e.into_inner());
            c.shutdown = true;
            c.reindex_pending = false;
            c.handle.take()
        };
        if let Some(h) = handle {
            let _ = h.join();
        }
    }
}

fn spawn_indexer_if_needed(
    shared: &Arc<RwLock<SharedIndex>>,
    ctrl: &Arc<Mutex<WorkerControl>>,
    notify_raw: Option<isize>,
) {
    let mut c = ctrl.lock().unwrap_or_else(|e| e.into_inner());
    if c.shutdown {
        return;
    }
    if c.running {
        c.reindex_pending = true;
        return;
    }
    // Reap any previously finished exit-on-idle worker handle.
    if let Some(prev) = c.handle.take() {
        let _ = prev.join();
    }
    c.running = true;
    c.reindex_pending = false;

    let shared_bg = Arc::clone(shared);
    let ctrl_bg = Arc::clone(ctrl);
    c.handle = thread::Builder::new()
        .name("guz-indexer".to_string())
        .spawn(move || loop {
            let (cfg, generation) = {
                let mut state = ctrl_bg.lock().unwrap_or_else(|e| e.into_inner());
                if state.shutdown {
                    state.running = false;
                    return;
                }
                state.generation = state.generation.wrapping_add(1);
                (state.config.clone(), state.generation)
            };

            let snap = run_once(&cfg, generation);
            let _ = save_apps_cache_default(&snap);
            let entry_count = snap.entries.len();

            if let Ok(mut guard) = shared_bg.write() {
                *guard = Arc::new(snap);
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

            let mut state = ctrl_bg.lock().unwrap_or_else(|e| e.into_inner());
            if state.shutdown || !state.reindex_pending {
                state.running = false;
                return;
            }
            state.reindex_pending = false;
        })
        .ok();
    if c.handle.is_none() {
        c.running = false;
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

    let mut seen_names = HashSet::with_capacity(lnk_entries.len());
    let mut seen_targets = HashSet::with_capacity(lnk_entries.len());
    for e in &lnk_entries {
        if e.kind != AppKind::BrokenShortcut {
            let ck = compact_name_key(&e.search_key);
            if !ck.is_empty() {
                seen_names.insert(ck);
            }
            let t = e.target.trim().to_ascii_lowercase();
            if !t.is_empty() {
                seen_targets.insert(t);
            }
        }
    }

    let app_path_entries = app_paths::scan_app_paths();
    let apps_folder_entries = apps_folder::scan_apps_folder_filtered(&seen_names, &seen_targets);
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
            if !compact_name.is_empty() {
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

pub(crate) fn compact_name_key(s: &str) -> String {
    s.chars()
        .filter(|c| c.is_alphanumeric())
        .flat_map(|c| c.to_lowercase())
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

/// Helper returning `%LocalAppData%\guz` for persistent caches/stores.
pub(crate) fn guz_data_dir() -> Option<PathBuf> {
    std::env::var_os("LOCALAPPDATA").map(|p| PathBuf::from(p).join("guz"))
}

fn apps_cache_path() -> Option<PathBuf> {
    guz_data_dir().map(|d| d.join("apps.cache"))
}

fn load_apps_cache_default() -> Option<IndexSnapshot> {
    let path = apps_cache_path()?;
    let mut file = File::open(path).ok()?;
    let mut bytes = Vec::new();
    file.read_to_end(&mut bytes).ok()?;
    decode_apps_cache(&bytes)
}

fn save_apps_cache_default(snap: &IndexSnapshot) -> std::io::Result<()> {
    let Some(path) = apps_cache_path() else {
        return Ok(());
    };
    if let Some(parent) = path.parent() {
        fs::create_dir_all(parent)?;
    }
    let tmp = path.with_extension("cache.tmp");
    {
        let file = File::create(&tmp)?;
        let mut w = BufWriter::with_capacity(32 * 1024, file);
        encode_apps_cache(snap, &mut w)?;
        w.flush()?;
    }
    if fs::rename(&tmp, &path).is_err() {
        let _ = fs::remove_file(&tmp);
    }
    Ok(())
}

fn write_str_field<W: Write>(w: &mut W, s: &str) -> std::io::Result<()> {
    let mut len = s.len().min(u16::MAX as usize);
    while len > 0 && !s.is_char_boundary(len) {
        len -= 1;
    }
    w.write_all(&(len as u16).to_le_bytes())?;
    w.write_all(&s.as_bytes()[..len])
}

fn write_opt_str<W: Write>(w: &mut W, s: Option<&str>) -> std::io::Result<()> {
    match s {
        Some(v) if !v.is_empty() => write_str_field(w, v),
        _ => w.write_all(&0u16.to_le_bytes()),
    }
}

fn read_str_field(bytes: &[u8], pos: &mut usize) -> Option<String> {
    if *pos + 2 > bytes.len() {
        return None;
    }
    let len = u16::from_le_bytes(bytes[*pos..*pos + 2].try_into().ok()?) as usize;
    *pos += 2;
    if *pos + len > bytes.len() {
        return None;
    }
    let s = std::str::from_utf8(&bytes[*pos..*pos + len]).ok()?.to_string();
    *pos += len;
    Some(s)
}

fn read_opt_str(bytes: &[u8], pos: &mut usize) -> Option<Option<String>> {
    let s = read_str_field(bytes, pos)?;
    Some((!s.is_empty()).then_some(s))
}

fn encode_apps_cache<W: Write>(snap: &IndexSnapshot, w: &mut W) -> std::io::Result<()> {
    let count = snap.entries.len().min(MAX_CACHED_APPS) as u32;
    w.write_all(APPS_CACHE_MAGIC)?;
    w.write_all(&APPS_CACHE_VERSION.to_le_bytes())?;
    w.write_all(&count.to_le_bytes())?;
    w.write_all(&(snap.broken_shortcuts as u32).to_le_bytes())?;
    for e in snap.entries.iter().take(count as usize) {
        let kind_u8: u8 = match e.kind {
            AppKind::Win32 => 0,
            AppKind::Uwp => 1,
            AppKind::AppPath => 2,
            AppKind::Executable => 3,
            AppKind::BrokenShortcut => 4,
        };
        let mod_secs = e
            .modified
            .and_then(|t| t.duration_since(UNIX_EPOCH).ok())
            .map(|d| d.as_secs())
            .unwrap_or(0);
        w.write_all(&[kind_u8])?;
        w.write_all(&mod_secs.to_le_bytes())?;
        write_str_field(w, &e.id)?;
        write_str_field(w, &e.name)?;
        write_str_field(w, &e.subtitle)?;
        write_str_field(w, &e.target)?;
        write_opt_str(w, e.args.as_deref())?;
        write_opt_str(w, e.working_dir.as_deref())?;
        write_opt_str(w, e.aumid.as_deref())?;
        write_opt_str(w, e.icon_path.as_deref())?;
    }
    Ok(())
}

fn decode_apps_cache(bytes: &[u8]) -> Option<IndexSnapshot> {
    if bytes.len() < 20 || &bytes[0..8] != APPS_CACHE_MAGIC {
        return None;
    }
    let ver = u32::from_le_bytes(bytes[8..12].try_into().ok()?);
    if ver != APPS_CACHE_VERSION {
        return None;
    }
    let count = u32::from_le_bytes(bytes[12..16].try_into().ok()?) as usize;
    let broken_shortcuts = u32::from_le_bytes(bytes[16..20].try_into().ok()?) as usize;
    if count > MAX_CACHED_APPS {
        return None;
    }
    let mut pos = 20usize;
    let mut entries = Vec::with_capacity(count);
    for _ in 0..count {
        if pos + 9 > bytes.len() {
            return None;
        }
        let kind = match bytes[pos] {
            0 => AppKind::Win32,
            1 => AppKind::Uwp,
            2 => AppKind::AppPath,
            3 => AppKind::Executable,
            4 => AppKind::BrokenShortcut,
            _ => return None,
        };
        let mod_secs = u64::from_le_bytes(bytes[pos + 1..pos + 9].try_into().ok()?);
        pos += 9;
        let modified = (mod_secs > 0).then(|| UNIX_EPOCH + Duration::from_secs(mod_secs));
        let id = read_str_field(bytes, &mut pos)?;
        let name = read_str_field(bytes, &mut pos)?;
        let subtitle = read_str_field(bytes, &mut pos)?;
        let target = read_str_field(bytes, &mut pos)?;
        let args = read_opt_str(bytes, &mut pos)?;
        let working_dir = read_opt_str(bytes, &mut pos)?;
        let aumid = read_opt_str(bytes, &mut pos)?;
        let icon_path = read_opt_str(bytes, &mut pos)?;
        entries.push(build_app_entry(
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
        ));
    }
    if pos != bytes.len() {
        return None;
    }
    Some(IndexSnapshot {
        entries,
        broken_shortcuts,
        // Keep generation = 0 so callers know the background live refresh has not finished yet,
        // while still making all cached apps searchable in < 1 ms on cold launch.
        generation: 0,
    })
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

    #[test]
    fn apps_cache_roundtrip_and_corruption() {
        let snap = build_synthetic_index(12);
        let mut buf = Vec::new();
        encode_apps_cache(&snap, &mut buf).expect("encode");
        let decoded = decode_apps_cache(&buf).expect("decode");
        assert_eq!(decoded.entries.len(), 12);
        assert_eq!(decoded.entries[0].name, snap.entries[0].name);
        assert_eq!(decoded.entries[0].acronym, snap.entries[0].acronym);
        assert_eq!(decoded.generation, 0);

        let mut bad = buf.clone();
        bad[0] = b'X';
        assert!(decode_apps_cache(&bad).is_none());
    }
}
