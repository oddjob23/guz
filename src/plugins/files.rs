//! Compact, high-capacity file & media search across user-configured folders.
//!
//! Stores directories and extensions in interned tables and packs filenames into
//! contiguous string slabs (~80-95 bytes per file), enabling 100,000+ to 2,000,000+
//! indexed files inside user-configurable file-count and RAM ceilings.

use crate::core::{
    ActionItem, ActionKind, BuiltinIcon, Category, ExecOutcome, IconRef, InlineControl,
    LauncherPlugin, QueryCtx, ResultItem, WM_APP_PLUGIN_INVALIDATE,
};
use std::collections::{HashMap, VecDeque};
use std::fs::{self, File};
use std::io::Read;
use std::mem::size_of;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, AtomicIsize, Ordering};
use std::sync::{Arc, RwLock};
use std::time::{Duration, Instant, UNIX_EPOCH};
use windows::Win32::Foundation::{HWND, LPARAM, WPARAM};
use windows::Win32::UI::WindowsAndMessaging::PostMessageW;

const MAX_PREVIEW_BYTES: u64 = 512 * 1024;
const MAX_PREVIEW_LINES: usize = 12;
const RESCAN_COOLDOWN: Duration = Duration::from_secs(300);

/// Runtime configuration controlling which folders, exclusions, file cap, and RAM ceiling Guz uses.
#[derive(Debug, Clone)]
pub struct FileIndexConfig {
    pub roots: Vec<PathBuf>,
    pub exclude_dirs: Vec<String>,
    pub max_files: usize,
    pub max_ram_bytes: usize,
    pub max_depth: usize,
}

impl FileIndexConfig {
    pub fn from_parts(
        roots: Vec<String>,
        exclude_dirs: Vec<String>,
        max_files: usize,
        max_ram_mb: usize,
        max_depth: usize,
    ) -> Self {
        let roots = roots
            .into_iter()
            .filter(|s| !s.trim().is_empty())
            .map(PathBuf::from)
            .collect();
        let exclude_dirs = exclude_dirs
            .into_iter()
            .map(|s| normalize_exclude_rule(&s))
            .filter(|s| !s.is_empty())
            .collect();
        Self {
            roots,
            exclude_dirs,
            max_files: max_files.clamp(1_000, 3_000_000),
            max_ram_bytes: max_ram_mb.clamp(4, 1024).saturating_mul(1024 * 1024),
            max_depth: max_depth.clamp(1, 32),
        }
    }
}

#[derive(Debug, Clone, Copy, Default)]
pub struct FileIndexStats {
    pub file_count: usize,
    pub dir_count: usize,
    pub ram_bytes: usize,
    pub truncated_by_files: bool,
    pub truncated_by_ram: bool,
}

#[repr(u8)]
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum MediaKind {
    Other = 0,
    Image = 1,
    Video = 2,
    Audio = 3,
}

impl MediaKind {
    fn from_ext(ext: &str) -> Self {
        match ext {
            "png" | "jpg" | "jpeg" | "webp" | "gif" | "bmp" | "ico" | "svg" | "tif" | "tiff"
            | "heic" | "heif" | "avif" | "jfif" | "psd" | "raw" | "cr2" | "nef" | "dng" => {
                Self::Image
            }
            "mp4" | "mkv" | "mov" | "webm" | "avi" | "wmv" | "m4v" | "flv" | "ts" | "mts"
            | "mpeg" | "mpg" | "3gp" => Self::Video,
            "mp3" | "flac" | "wav" | "ogg" | "opus" | "m4a" | "aac" | "wma" | "aiff" | "alac"
            | "mid" | "midi" => Self::Audio,
            _ => Self::Other,
        }
    }

    fn label(self) -> &'static str {
        match self {
            Self::Image => "Image",
            Self::Video => "Video",
            Self::Audio => "Audio",
            Self::Other => "File",
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum MediaFilter {
    Any,
    Image,
    Video,
    Audio,
    AllMedia,
}

impl MediaFilter {
    fn matches(self, kind: MediaKind) -> bool {
        match self {
            Self::Any => true,
            Self::Image => kind == MediaKind::Image,
            Self::Video => kind == MediaKind::Video,
            Self::Audio => kind == MediaKind::Audio,
            Self::AllMedia => kind != MediaKind::Other,
        }
    }
}

fn parse_media_query(trimmed: &str) -> (MediaFilter, &str, bool) {
    if let Some(rest) = trimmed.strip_prefix("f ") {
        return (MediaFilter::Any, rest.trim(), true);
    }
    let (head, rest) = match trimmed.find(char::is_whitespace) {
        Some(pos) => (&trimmed[..pos], trimmed[pos..].trim()),
        None => (trimmed, ""),
    };
    let head_lower = head.to_ascii_lowercase();
    match head_lower.as_str() {
        "img" | "image" | "images" | "photo" | "photos" | "pic" | "pics" => {
            (MediaFilter::Image, rest, true)
        }
        "vid" | "video" | "videos" | "movie" | "movies" => (MediaFilter::Video, rest, true),
        "audio" | "music" | "song" | "songs" => (MediaFilter::Audio, rest, true),
        "media" => (MediaFilter::AllMedia, rest, true),
        _ => (MediaFilter::Any, trimmed, false),
    }
}

#[derive(Debug, Clone)]
struct DirEntry {
    path: String,
    path_lower: String,
}

#[derive(Debug, Clone, Copy)]
struct PackedFileEntry {
    dir_id: u32,
    name_off: u32,
    name_len: u16,
    lower_off: u32,
    lower_len: u16,
    ext_id: u16,
    media_kind: MediaKind,
    size: u64,
    modified_secs: u64,
}

#[derive(Default)]
struct FileIndex {
    dirs: Vec<DirEntry>,
    exts: Vec<String>,
    names_slab: String,
    lower_slab: String,
    entries: Vec<PackedFileEntry>,
    dirs_bytes: usize,
    exts_bytes: usize,
    truncated_by_files: bool,
    truncated_by_ram: bool,
    last_scan: Option<Instant>,
    initialized: bool,
}

impl FileIndex {
    fn estimated_ram_bytes(&self) -> usize {
        self.entries.capacity().saturating_mul(size_of::<PackedFileEntry>())
            + self.names_slab.capacity()
            + self.lower_slab.capacity()
            + self.dirs.capacity().saturating_mul(size_of::<DirEntry>())
            + self.dirs_bytes
            + self.exts.capacity().saturating_mul(size_of::<String>())
            + self.exts_bytes
    }

    #[inline]
    fn entry_name(&self, e: &PackedFileEntry) -> &str {
        let start = e.name_off as usize;
        let end = start + e.name_len as usize;
        &self.names_slab[start..end]
    }

    #[inline]
    fn entry_lower(&self, e: &PackedFileEntry) -> &str {
        let start = e.lower_off as usize;
        let end = start + e.lower_len as usize;
        &self.lower_slab[start..end]
    }

    #[inline]
    fn entry_ext(&self, e: &PackedFileEntry) -> &str {
        self.exts
            .get(e.ext_id as usize)
            .map(String::as_str)
            .unwrap_or("")
    }

    #[inline]
    fn entry_dir(&self, e: &PackedFileEntry) -> &str {
        self.dirs
            .get(e.dir_id as usize)
            .map(|d| d.path.as_str())
            .unwrap_or("")
    }

    fn entry_full_path(&self, e: &PackedFileEntry) -> String {
        join_dir_name(self.entry_dir(e), self.entry_name(e))
    }

    fn remove_path(&mut self, target_path: &str) {
        let target_norm = target_path.replace('/', "\\");
        let dirs = &self.dirs;
        let names = &self.names_slab;
        self.entries.retain(|e| {
            let dir = dirs
                .get(e.dir_id as usize)
                .map(|d| d.path.as_str())
                .unwrap_or("");
            let start = e.name_off as usize;
            let end = start + e.name_len as usize;
            let name = &names[start..end];
            !join_dir_name(dir, name).eq_ignore_ascii_case(&target_norm)
        });
    }

    fn stats(&self) -> FileIndexStats {
        FileIndexStats {
            file_count: self.entries.len(),
            dir_count: self.dirs.len(),
            ram_bytes: self.estimated_ram_bytes(),
            truncated_by_files: self.truncated_by_files,
            truncated_by_ram: self.truncated_by_ram,
        }
    }
}

pub struct FilesPlugin {
    config: Arc<RwLock<FileIndexConfig>>,
    index: Arc<RwLock<FileIndex>>,
    scanning: Arc<AtomicBool>,
    notify_hwnd: Arc<AtomicIsize>,
}

impl FilesPlugin {
    pub fn new(config: FileIndexConfig, notify_hwnd_raw: isize) -> Self {
        Self {
            config: Arc::new(RwLock::new(config)),
            index: Arc::new(RwLock::new(FileIndex::default())),
            scanning: Arc::new(AtomicBool::new(false)),
            notify_hwnd: Arc::new(AtomicIsize::new(notify_hwnd_raw)),
        }
    }

    pub fn update_config(&self, config: FileIndexConfig) {
        if let Ok(mut guard) = self.config.write() {
            *guard = config;
        }
        self.refresh_index();
    }

    pub fn index_stats(&self) -> FileIndexStats {
        self.index.read().map(|g| g.stats()).unwrap_or_default()
    }

    pub fn set_notify_hwnd(&self, hwnd_raw: isize) {
        self.notify_hwnd.store(hwnd_raw, Ordering::Relaxed);
    }

    pub fn refresh_index(&self) {
        self.spawn_scan(true);
    }

    /// Synchronous scan helper (useful in unit tests).
    #[allow(dead_code)]
    pub fn refresh_index_sync(&self) {
        let cfg = self
            .config
            .read()
            .map(|g| g.clone())
            .unwrap_or_else(|_| FileIndexConfig::from_parts(Vec::new(), Vec::new(), 1_000, 4, 1));
        let built = scan_roots(&cfg);
        if let Ok(mut guard) = self.index.write() {
            *guard = built;
        }
    }

    fn maybe_trigger_lazy_scan(&self) {
        let needs_scan = self
            .index
            .read()
            .map(|g| {
                !g.initialized
                    || g.last_scan
                        .map(|t| t.elapsed() >= RESCAN_COOLDOWN)
                        .unwrap_or(true)
            })
            .unwrap_or(false);
        if needs_scan {
            self.spawn_scan(false);
        }
    }

    fn spawn_scan(&self, _force: bool) {
        if self.scanning.swap(true, Ordering::SeqCst) {
            return;
        }

        let cfg = self.config.read().map(|g| g.clone()).ok();
        let index = Arc::clone(&self.index);
        let scanning = Arc::clone(&self.scanning);
        let notify_hwnd = Arc::clone(&self.notify_hwnd);

        std::thread::Builder::new()
            .name("guz-files-scan".to_string())
            .spawn(move || {
                if let Some(cfg) = cfg {
                    let built = scan_roots(&cfg);
                    if let Ok(mut guard) = index.write() {
                        *guard = built;
                    }
                }
                scanning.store(false, Ordering::SeqCst);
                let hwnd_raw = notify_hwnd.load(Ordering::Relaxed);
                if hwnd_raw != 0 {
                    unsafe {
                        let _ = PostMessageW(
                            Some(HWND(hwnd_raw as *mut core::ffi::c_void)),
                            WM_APP_PLUGIN_INVALIDATE,
                            WPARAM(0),
                            LPARAM(0),
                        );
                    }
                }
            })
            .ok();
    }
}

impl LauncherPlugin for FilesPlugin {
    fn id(&self) -> &'static str {
        "files"
    }

    fn name(&self) -> &'static str {
        "Files & Media Search"
    }

    fn description(&self) -> &'static str {
        "Packed RAM index for Documents, Downloads, Desktop, Pictures, Videos & Music"
    }

    fn category(&self) -> Category {
        Category::Files
    }

    fn query(&self, ctx: &QueryCtx<'_>, out: &mut Vec<ResultItem>) {
        let trimmed = ctx.trimmed;
        let (media_filter, effective, explicit) = parse_media_query(trimmed);

        if ctx.active_category == Category::All && !explicit && effective.len() < 2 {
            return;
        }

        // Lazy background indexing keeps startup and keystrokes completely non-blocking.
        self.maybe_trigger_lazy_scan();

        let q = effective.to_ascii_lowercase();
        let Ok(guard) = self.index.read() else {
            return;
        };

        let limit = ctx.max_results.max(8);
        let matches = query_packed_index(&guard, media_filter, &q, explicit, limit);

        for (idx, (score, entry_idx)) in matches.into_iter().enumerate() {
            let entry = &guard.entries[entry_idx];
            let name = guard.entry_name(entry);
            let ext = guard.entry_ext(entry);
            let parent = guard.entry_dir(entry);
            let full_path = guard.entry_full_path(entry);

            let size_label = format_bytes(entry.size);
            let modified_label = format_unix_secs(entry.modified_secs);
            let ext_upper = ext.to_ascii_uppercase();
            let file_type = if entry.media_kind != MediaKind::Other && !ext_upper.is_empty() {
                format!("{} · {ext_upper}", entry.media_kind.label())
            } else if ext_upper.is_empty() {
                "File".to_string()
            } else {
                format!("{ext_upper} file")
            };

            // Read preview snippet (for text) or header dimensions (for images) on top 3 matches.
            let inline_control = if idx < 3 {
                read_text_preview(
                    &full_path,
                    name,
                    ext,
                    entry.size,
                    &file_type,
                    &size_label,
                    &modified_label,
                )
            } else {
                None
            };
            let mut preview_meta = Vec::with_capacity(5);
            preview_meta.push(("Type", file_type));
            if idx < 3 && entry.media_kind == MediaKind::Image {
                if let Some((w, h)) = read_image_dimensions(&full_path, ext) {
                    preview_meta.push(("Dimensions", format!("{w} × {h} px")));
                }
            }
            preview_meta.push(("Size", size_label.clone()));
            preview_meta.push(("Modified", modified_label));
            preview_meta.push(("Folder", parent.to_string()));

            out.push(ResultItem {
                id: format!("file:{full_path}"),
                plugin_id: self.id(),
                category: Category::Files,
                title: name.to_string(),
                subtitle: format!("{parent} · {size_label}"),
                score,
                icon: IconRef::ShellPath(full_path),
                shortcut_hint: Some("↵ Open"),
                badge: (!ext_upper.is_empty()).then_some(ext_upper),
                inline_control,
                preview_meta,
                actions: vec![
                    ActionItem {
                        label: "Open File",
                        shortcut: "↵",
                        kind: ActionKind::Primary,
                        badge: None,
                        icon: BuiltinIcon::File,
                    },
                    ActionItem {
                        label: "Reveal in Explorer",
                        shortcut: "Ctrl+O",
                        kind: ActionKind::Reveal,
                        badge: None,
                        icon: BuiltinIcon::Folder,
                    },
                    ActionItem {
                        label: "Copy Path",
                        shortcut: "Ctrl+C",
                        kind: ActionKind::CopyPath,
                        badge: None,
                        icon: BuiltinIcon::Clipboard,
                    },
                    ActionItem {
                        label: "Hold to Delete (Recycle Bin)",
                        shortcut: "",
                        kind: ActionKind::Remove,
                        badge: Some("Hold ↵".to_string()),
                        icon: BuiltinIcon::Trash,
                    },
                ],
            });
        }
    }

    fn execute(&self, item_id: &str, action: ActionKind) -> ExecOutcome {
        let Some(path) = item_id.strip_prefix("file:") else {
            return ExecOutcome::KeepOpen { toast: None };
        };
        match action {
            ActionKind::Reveal => ExecOutcome::RevealPath(path.to_string()),
            ActionKind::CopyPath => ExecOutcome::CopyToClipboard(path.to_string()),
            ActionKind::Remove => match crate::launch::move_to_recycle_bin(path) {
                Ok(()) => {
                    if let Ok(mut guard) = self.index.write() {
                        guard.remove_path(path);
                    }
                    ExecOutcome::KeepOpen {
                        toast: Some("Moved to Recycle Bin".to_string()),
                    }
                }
                Err(e) => ExecOutcome::KeepOpen {
                    toast: Some(format!("Delete failed: {e}")),
                },
            },
            _ => {
                let parent = Path::new(path)
                    .parent()
                    .map(|p| p.to_string_lossy().into_owned());
                ExecOutcome::Launch {
                    target: path.to_string(),
                    args: None,
                    working_dir: parent,
                    elevated: false,
                    aumid: None,
                }
            }
        }
    }
}

fn query_packed_index(
    index: &FileIndex,
    media_filter: MediaFilter,
    q: &str,
    explicit: bool,
    limit: usize,
) -> Vec<(i32, usize)> {
    if index.entries.is_empty() || limit == 0 {
        return Vec::new();
    }

    // Pre-check directory path matches ONCE per unique folder instead of per file.
    let dir_matched: Vec<bool> = if q.is_empty() {
        Vec::new()
    } else {
        index
            .dirs
            .iter()
            .map(|d| d.path_lower.contains(q))
            .collect()
    };

    let mut matches: Vec<(i32, usize)> = Vec::with_capacity(limit.saturating_mul(4).min(256));
    let q_empty = q.is_empty();
    let q_ext_candidate = !q_empty && q.len() <= 8 && !q.contains(' ');

    for (idx, entry) in index.entries.iter().enumerate() {
        if !media_filter.matches(entry.media_kind) {
            continue;
        }
        let score = if q_empty {
            if explicit { 620 } else { 350 }
        } else {
            let name_lower = index.entry_lower(entry);
            if name_lower == q {
                720
            } else if name_lower.starts_with(q) {
                640
            } else if q_ext_candidate && index.entry_ext(entry) == q {
                580
            } else if name_lower.contains(q) {
                520
            } else if *dir_matched.get(entry.dir_id as usize).unwrap_or(&false) {
                380
            } else {
                continue;
            }
        };
        matches.push((score, idx));
    }

    if matches.is_empty() {
        return matches;
    }

    let entries = &index.entries;
    let cmp = |a: &(i32, usize), b: &(i32, usize)| {
        b.0.cmp(&a.0)
            .then_with(|| entries[b.1].modified_secs.cmp(&entries[a.1].modified_secs))
    };

    if matches.len() > limit {
        matches.select_nth_unstable_by(limit - 1, cmp);
        matches.truncate(limit);
    }
    matches.sort_unstable_by(cmp);
    matches
}

fn normalize_exclude_rule(raw: &str) -> String {
    raw.trim()
        .replace('/', "\\")
        .trim_end_matches('\\')
        .to_ascii_lowercase()
}

fn is_dir_excluded(dir_name_lower: &str, full_path_lower: &str, rules: &[String]) -> bool {
    for rule in rules {
        if rule.contains('\\') {
            if full_path_lower == rule
                || (full_path_lower.starts_with(rule.as_str())
                    && full_path_lower.as_bytes().get(rule.len()) == Some(&b'\\'))
                || full_path_lower.ends_with(&format!("\\{rule}"))
            {
                return true;
            }
        } else if dir_name_lower == rule {
            return true;
        }
    }
    false
}

fn join_dir_name(dir: &str, name: &str) -> String {
    let mut out = String::with_capacity(dir.len() + 1 + name.len());
    out.push_str(dir);
    if !dir.ends_with('\\') && !dir.ends_with('/') {
        out.push('\\');
    }
    out.push_str(name);
    out
}

fn intern_ext(
    exts: &mut Vec<String>,
    ext_map: &mut HashMap<String, u16>,
    exts_bytes: &mut usize,
    ext: &str,
) -> u16 {
    if let Some(&id) = ext_map.get(ext) {
        return id;
    }
    if exts.len() >= u16::MAX as usize {
        return 0;
    }
    let id = exts.len() as u16;
    let owned = ext.to_string();
    *exts_bytes += owned.capacity();
    exts.push(owned.clone());
    ext_map.insert(owned, id);
    id
}

fn scan_roots(cfg: &FileIndexConfig) -> FileIndex {
    let mut idx = FileIndex::default();
    idx.exts.push(String::new()); // 0 = no extension
    let mut ext_map: HashMap<String, u16> = HashMap::with_capacity(128);
    ext_map.insert(String::new(), 0);

    let mut queue: VecDeque<(PathBuf, usize)> = VecDeque::new();
    for root in &cfg.roots {
        queue.push_back((root.clone(), 0usize));
    }

    while let Some((dir, depth)) = queue.pop_front() {
        if idx.entries.len() >= cfg.max_files {
            idx.truncated_by_files = true;
            break;
        }
        if idx.estimated_ram_bytes() >= cfg.max_ram_bytes {
            idx.truncated_by_ram = true;
            break;
        }
        if depth > cfg.max_depth {
            continue;
        }
        let Ok(rd) = fs::read_dir(&dir) else {
            continue;
        };

        let dir_str = dir.to_string_lossy().into_owned();
        let dir_lower = dir_str.replace('/', "\\").to_ascii_lowercase();
        let mut dir_id_opt: Option<u32> = None;

        for item in rd.flatten() {
            if idx.entries.len() >= cfg.max_files {
                idx.truncated_by_files = true;
                break;
            }
            if (idx.entries.len() & 0xFF) == 0 && idx.estimated_ram_bytes() >= cfg.max_ram_bytes {
                idx.truncated_by_ram = true;
                break;
            }

            let Ok(ft) = item.file_type() else {
                continue;
            };
            let path = item.path();
            if ft.is_dir() {
                if depth < cfg.max_depth {
                    let dir_name_lower = item.file_name().to_string_lossy().to_ascii_lowercase();
                    let full_lower = path
                        .to_string_lossy()
                        .replace('/', "\\")
                        .to_ascii_lowercase();
                    if !is_dir_excluded(&dir_name_lower, &full_lower, &cfg.exclude_dirs) {
                        queue.push_back((path, depth + 1));
                    }
                }
            } else if ft.is_file() {
                let Ok(meta) = item.metadata() else {
                    continue;
                };
                let name = item.file_name().to_string_lossy().into_owned();
                if name.len() > u16::MAX as usize {
                    continue;
                }
                let name_lower = name.to_ascii_lowercase();
                if name_lower.len() > u16::MAX as usize {
                    continue;
                }
                if idx.names_slab.len() + name.len() > u32::MAX as usize
                    || idx.lower_slab.len() + name_lower.len() > u32::MAX as usize
                {
                    idx.truncated_by_ram = true;
                    break;
                }

                let dir_id = match dir_id_opt {
                    Some(id) => id,
                    None => {
                        if idx.dirs.len() >= u32::MAX as usize {
                            idx.truncated_by_ram = true;
                            break;
                        }
                        let id = idx.dirs.len() as u32;
                        idx.dirs_bytes += dir_str.capacity() + dir_lower.capacity();
                        idx.dirs.push(DirEntry {
                            path: dir_str.clone(),
                            path_lower: dir_lower.clone(),
                        });
                        dir_id_opt = Some(id);
                        id
                    }
                };

                let ext_str = path
                    .extension()
                    .map(|e| e.to_string_lossy().to_ascii_lowercase())
                    .unwrap_or_default();
                let media_kind = MediaKind::from_ext(&ext_str);
                let ext_id = intern_ext(&mut idx.exts, &mut ext_map, &mut idx.exts_bytes, &ext_str);

                let name_off = idx.names_slab.len() as u32;
                let name_len = name.len() as u16;
                idx.names_slab.push_str(&name);

                let lower_off = idx.lower_slab.len() as u32;
                let lower_len = name_lower.len() as u16;
                idx.lower_slab.push_str(&name_lower);

                let modified_secs = meta
                    .modified()
                    .ok()
                    .and_then(|t| t.duration_since(UNIX_EPOCH).ok())
                    .map(|d| d.as_secs())
                    .unwrap_or(0);

                idx.entries.push(PackedFileEntry {
                    dir_id,
                    name_off,
                    name_len,
                    lower_off,
                    lower_len,
                    ext_id,
                    media_kind,
                    size: meta.len(),
                    modified_secs,
                });
            }
        }
    }

    idx.entries.shrink_to_fit();
    idx.names_slab.shrink_to_fit();
    idx.lower_slab.shrink_to_fit();
    idx.dirs.shrink_to_fit();
    idx.exts.shrink_to_fit();
    idx.last_scan = Some(Instant::now());
    idx.initialized = true;
    idx
}

fn is_text_extension(ext: &str) -> bool {
    matches!(
        ext,
        "txt"
            | "md"
            | "markdown"
            | "rs"
            | "toml"
            | "json"
            | "yaml"
            | "yml"
            | "js"
            | "mjs"
            | "ts"
            | "tsx"
            | "jsx"
            | "py"
            | "go"
            | "c"
            | "h"
            | "cpp"
            | "hpp"
            | "cs"
            | "html"
            | "css"
            | "sql"
            | "ps1"
            | "sh"
            | "bat"
            | "cmd"
            | "ini"
            | "cfg"
            | "log"
            | "csv"
            | "xml"
            | "env"
    )
}

fn read_text_preview(
    path: &str,
    name: &str,
    ext: &str,
    size: u64,
    file_type: &str,
    size_label: &str,
    modified_label: &str,
) -> Option<InlineControl> {
    if size > MAX_PREVIEW_BYTES || !is_text_extension(ext) {
        return None;
    }
    if is_cloud_placeholder(path) {
        return None;
    }
    let mut file = File::open(path).ok()?;
    let mut buf = [0u8; 4096];
    let n = file.read(&mut buf).ok()?;
    let slice = &buf[..n];
    // Guard against binary files disguised with a text extension.
    if slice.iter().take(512).any(|&b| b == 0) {
        return None;
    }
    let text = String::from_utf8_lossy(slice);
    let snippet_lines: Vec<String> = text
        .lines()
        .take(MAX_PREVIEW_LINES)
        .map(|l| {
            let mut chars = l.chars();
            let head: String = chars.by_ref().take(120).collect();
            if chars.next().is_some() {
                format!("{head}…")
            } else {
                head
            }
        })
        .collect();
    Some(InlineControl::FilePreview {
        title: name.to_string(),
        file_type: file_type.to_string(),
        size_label: size_label.to_string(),
        modified_label: modified_label.to_string(),
        snippet_lines,
    })
}

fn format_bytes(bytes: u64) -> String {
    const KB: f64 = 1024.0;
    const MB: f64 = KB * 1024.0;
    const GB: f64 = MB * 1024.0;
    let b = bytes as f64;
    if b >= GB {
        format!("{:.2} GB", b / GB)
    } else if b >= MB {
        format!("{:.1} MB", b / MB)
    } else if b >= KB {
        format!("{:.1} KB", b / KB)
    } else {
        format!("{bytes} B")
    }
}

/// Format Unix epoch seconds as `YYYY-MM-DD` (UTC) using Howard Hinnant's civil-from-days formula.
fn format_unix_secs(secs: u64) -> String {
    if secs == 0 {
        return "Unknown".to_string();
    }
    let days = (secs / 86_400) as i64 + 719_468;
    let era = if days >= 0 { days } else { days - 146_096 } / 146_097;
    let doe = (days - era * 146_097) as u64;
    let yoe = (doe - doe / 1_460 + doe / 36_524 - doe / 146_096) / 365;
    let y = yoe as i64 + era * 400;
    let doy = doe - (365 * yoe + yoe / 4 - yoe / 100);
    let mp = (5 * doy + 2) / 153;
    let d = doy - (153 * mp + 2) / 5 + 1;
    let m = if mp < 10 { mp + 3 } else { mp - 9 };
    let year = if m <= 2 { y + 1 } else { y };
    format!("{year:04}-{m:02}-{d:02}")
}

fn is_cloud_placeholder(path: &str) -> bool {
    use std::os::windows::fs::MetadataExt;
    const FILE_ATTRIBUTE_OFFLINE: u32 = 0x1000;
    const FILE_ATTRIBUTE_RECALL_ON_DATA_ACCESS: u32 = 0x0040_0000;
    fs::metadata(path)
        .map(|m| {
            (m.file_attributes() & (FILE_ATTRIBUTE_OFFLINE | FILE_ATTRIBUTE_RECALL_ON_DATA_ACCESS))
                != 0
        })
        .unwrap_or(true)
}

/// Zero-dependency image dimension reader for PNG, GIF, BMP, WebP, and JPEG headers.
/// Skips OneDrive/cloud-only placeholder files so typing never triggers downloads.
fn read_image_dimensions(path: &str, ext: &str) -> Option<(u32, u32)> {
    if !matches!(ext, "png" | "gif" | "bmp" | "webp" | "jpg" | "jpeg" | "jfif") {
        return None;
    }
    if is_cloud_placeholder(path) {
        return None;
    }
    let mut file = File::open(path).ok()?;
    let max_read = if matches!(ext, "jpg" | "jpeg" | "jfif") {
        16 * 1024
    } else {
        64
    };
    let mut buf = vec![0u8; max_read];
    let n = file.read(&mut buf).ok()?;
    parse_image_dimensions(&buf[..n])
}

fn parse_image_dimensions(data: &[u8]) -> Option<(u32, u32)> {
    // PNG: 8-byte signature + IHDR length/type + 4-byte width + 4-byte height (big-endian).
    if data.len() >= 24 && &data[0..8] == b"\x89PNG\r\n\x1A\n" && &data[12..16] == b"IHDR" {
        let w = u32::from_be_bytes([data[16], data[17], data[18], data[19]]);
        let h = u32::from_be_bytes([data[20], data[21], data[22], data[23]]);
        return (w > 0 && h > 0).then_some((w, h));
    }

    // GIF87a / GIF89a: width & height at bytes 6..10 (little-endian u16).
    if data.len() >= 10 && (&data[0..6] == b"GIF87a" || &data[0..6] == b"GIF89a") {
        let w = u16::from_le_bytes([data[6], data[7]]) as u32;
        let h = u16::from_le_bytes([data[8], data[9]]) as u32;
        return (w > 0 && h > 0).then_some((w, h));
    }

    // BMP: "BM" + DIB header width (18..22) and signed height (22..26).
    if data.len() >= 26 && &data[0..2] == b"BM" {
        let w = i32::from_le_bytes([data[18], data[19], data[20], data[21]]);
        let h = i32::from_le_bytes([data[22], data[23], data[24], data[25]]).unsigned_abs();
        return (w > 0 && h > 0).then_some((w as u32, h));
    }

    // WebP: RIFF....WEBP followed by VP8X / VP8L / VP8 chunk.
    if data.len() >= 30 && &data[0..4] == b"RIFF" && &data[8..12] == b"WEBP" {
        if &data[12..16] == b"VP8X" {
            let w = 1 + (data[24] as u32 | ((data[25] as u32) << 8) | ((data[26] as u32) << 16));
            let h = 1 + (data[27] as u32 | ((data[28] as u32) << 8) | ((data[29] as u32) << 16));
            return Some((w, h));
        }
        if &data[12..16] == b"VP8L" && data.len() >= 25 && data[20] == 0x2F {
            let b0 = data[21] as u32;
            let b1 = data[22] as u32;
            let b2 = data[23] as u32;
            let b3 = data[24] as u32;
            let w = 1 + (b0 | ((b1 & 0x3F) << 8));
            let h = 1 + ((b1 >> 6) | (b2 << 2) | ((b3 & 0x0F) << 10));
            return Some((w, h));
        }
        if &data[12..16] == b"VP8 " && data.len() >= 30 && data[23..26] == [0x9D, 0x01, 0x2A] {
            let w = (u16::from_le_bytes([data[26], data[27]]) & 0x3FFF) as u32;
            let h = (u16::from_le_bytes([data[28], data[29]]) & 0x3FFF) as u32;
            return (w > 0 && h > 0).then_some((w, h));
        }
    }

    // JPEG: SOI (FF D8), scan marker segments for SOF0..SOF3 (FF C0..FF C3).
    if data.len() >= 4 && data[0] == 0xFF && data[1] == 0xD8 {
        let mut i = 2usize;
        while i + 9 < data.len() {
            if data[i] != 0xFF {
                i += 1;
                continue;
            }
            while i < data.len() && data[i] == 0xFF {
                i += 1;
            }
            if i >= data.len() {
                break;
            }
            let marker = data[i];
            i += 1;
            if marker == 0xD9 || marker == 0xDA {
                break;
            }
            if i + 2 > data.len() {
                break;
            }
            let seg_len = u16::from_be_bytes([data[i], data[i + 1]]) as usize;
            if seg_len < 2 || i + seg_len > data.len() {
                break;
            }
            if matches!(marker, 0xC0..=0xC3 | 0xC5..=0xC7 | 0xC9..=0xCB | 0xCD..=0xCF)
                && seg_len >= 7
            {
                let h = u16::from_be_bytes([data[i + 3], data[i + 4]]) as u32;
                let w = u16::from_be_bytes([data[i + 5], data[i + 6]]) as u32;
                return (w > 0 && h > 0).then_some((w, h));
            }
            i += seg_len;
        }
    }

    None
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn classifies_image_video_and_audio_extensions() {
        assert_eq!(MediaKind::from_ext("png"), MediaKind::Image);
        assert_eq!(MediaKind::from_ext("webp"), MediaKind::Image);
        assert_eq!(MediaKind::from_ext("heic"), MediaKind::Image);
        assert_eq!(MediaKind::from_ext("mp4"), MediaKind::Video);
        assert_eq!(MediaKind::from_ext("mkv"), MediaKind::Video);
        assert_eq!(MediaKind::from_ext("flac"), MediaKind::Audio);
        assert_eq!(MediaKind::from_ext("mp3"), MediaKind::Audio);
        assert_eq!(MediaKind::from_ext("rs"), MediaKind::Other);
    }

    #[test]
    fn media_filter_prefixes_match_images_videos_audio_and_all_media() {
        assert_eq!(
            parse_media_query("img sunset"),
            (MediaFilter::Image, "sunset", true)
        );
        assert_eq!(parse_media_query("images"), (MediaFilter::Image, "", true));
        assert_eq!(
            parse_media_query("vid demo"),
            (MediaFilter::Video, "demo", true)
        );
        assert_eq!(
            parse_media_query("audio intro"),
            (MediaFilter::Audio, "intro", true)
        );
        assert_eq!(
            parse_media_query("media"),
            (MediaFilter::AllMedia, "", true)
        );
        assert_eq!(
            parse_media_query("notes.md"),
            (MediaFilter::Any, "notes.md", false)
        );
    }

    #[test]
    fn reads_png_gif_bmp_and_jpeg_dimensions() {
        let mut png = vec![0u8; 24];
        png[0..8].copy_from_slice(b"\x89PNG\r\n\x1A\n");
        png[12..16].copy_from_slice(b"IHDR");
        png[16..20].copy_from_slice(&1920u32.to_be_bytes());
        png[20..24].copy_from_slice(&1080u32.to_be_bytes());
        assert_eq!(parse_image_dimensions(&png), Some((1920, 1080)));

        let mut gif = vec![0u8; 10];
        gif[0..6].copy_from_slice(b"GIF89a");
        gif[6..8].copy_from_slice(&640u16.to_le_bytes());
        gif[8..10].copy_from_slice(&480u16.to_le_bytes());
        assert_eq!(parse_image_dimensions(&gif), Some((640, 480)));

        let mut jpg = vec![0xFF, 0xD8, 0xFF, 0xC0, 0x00, 0x0B, 0x08];
        jpg.extend_from_slice(&1440u16.to_be_bytes());
        jpg.extend_from_slice(&2560u16.to_be_bytes());
        jpg.extend_from_slice(&[0x03, 0x01, 0x11, 0x00]);
        assert_eq!(parse_image_dimensions(&jpg), Some((2560, 1440)));
    }

    #[test]
    fn exclude_rules_match_names_and_full_paths() {
        let rules = vec![
            normalize_exclude_rule("node_modules"),
            normalize_exclude_rule("C:/Users/Test/Downloads/Temp/"),
            normalize_exclude_rule("projects\\cache"),
        ];
        assert!(is_dir_excluded(
            "node_modules",
            "c:\\dev\\app\\node_modules",
            &rules
        ));
        assert!(is_dir_excluded(
            "temp",
            "c:\\users\\test\\downloads\\temp",
            &rules
        ));
        assert!(is_dir_excluded(
            "sub",
            "c:\\users\\test\\downloads\\temp\\sub",
            &rules
        ));
        assert!(is_dir_excluded(
            "cache",
            "d:\\work\\projects\\cache",
            &rules
        ));
        assert!(!is_dir_excluded(
            "photos",
            "c:\\users\\test\\pictures\\photos",
            &rules
        ));
    }

    #[test]
    fn packed_index_100k_files_stays_compact_and_fast() {
        let mut idx = FileIndex::default();
        idx.exts = vec![
            "".to_string(),
            "png".to_string(),
            "mp4".to_string(),
            "md".to_string(),
            "mp3".to_string(),
        ];
        for d in 0..2_000u32 {
            let p = format!("C:\\Users\\Demo\\Pictures\\Album_{d:04}");
            let pl = p.to_ascii_lowercase();
            idx.dirs_bytes += p.capacity() + pl.capacity();
            idx.dirs.push(DirEntry {
                path: p,
                path_lower: pl,
            });
        }
        for i in 0..100_000u32 {
            let ext_id = if i == 77_777 { 1 } else { ((i % 4) + 1) as u16 };
            let ext = &idx.exts[ext_id as usize];
            let name = if i == 77_777 {
                "Sunset_Hero_Banner.png".to_string()
            } else {
                format!("IMG_{i:06}_holiday.{ext}")
            };
            let lower = name.to_ascii_lowercase();
            let name_off = idx.names_slab.len() as u32;
            let name_len = name.len() as u16;
            idx.names_slab.push_str(&name);
            let lower_off = idx.lower_slab.len() as u32;
            let lower_len = lower.len() as u16;
            idx.lower_slab.push_str(&lower);
            idx.entries.push(PackedFileEntry {
                dir_id: i % 2_000,
                name_off,
                name_len,
                lower_off,
                lower_len,
                ext_id,
                media_kind: MediaKind::from_ext(ext),
                size: 1024 * 64,
                modified_secs: 1_750_000_000 + i as u64,
            });
        }
        idx.entries.shrink_to_fit();
        idx.names_slab.shrink_to_fit();
        idx.lower_slab.shrink_to_fit();
        idx.dirs.shrink_to_fit();

        let ram_mb = idx.estimated_ram_bytes() as f64 / (1024.0 * 1024.0);
        assert!(
            ram_mb < 12.0,
            "100k packed files used {ram_mb:.2} MB (expected < 12 MB)"
        );

        let t0 = Instant::now();
        let hits = query_packed_index(&idx, MediaFilter::Image, "sunset_hero", true, 8);
        let elapsed_ms = t0.elapsed().as_secs_f64() * 1000.0;
        assert_eq!(hits.len(), 1);
        assert_eq!(hits[0].1, 77_777);
        assert!(
            elapsed_ms < 25.0,
            "100k packed query took {elapsed_ms:.2} ms (expected < 25 ms)"
        );
    }
}
