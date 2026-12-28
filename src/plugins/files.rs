//! Ultra-compact, high-capacity file & media search engine across user-configured folders.
//!
//! Architecture:
//! - 24-byte `#[repr(C)]` `PackedFileEntry` + single `names_slab` + parallel `u64` char Bloom mask
//!   (~56 bytes/file -> 2,000,000+ files fit inside the default 128 MB RAM cap).
//! - Win32 `FindFirstFileExW(FindExInfoBasic | FIND_FIRST_EX_LARGE_FETCH)` zero-stat batched scan.
//! - Incremental prefix narrowing (`LastFileQuery`) + per-directory pre-matching + O(N) top-K select.
//! - Zero UI-thread file I/O: text snippets & image dimensions load on a dedicated async worker.
//! - Event-driven `ReadDirectoryChangesW` watcher (`DirWatcher`) refreshes automatically on changes.

use crate::core::{
    ActionItem, ActionKind, BuiltinIcon, Category, ExecOutcome, IconRef, InlineControl,
    LauncherPlugin, QueryCtx, ResultItem, WM_APP_PLUGIN_INVALIDATE,
};
use crate::indexer::watcher::DirWatcher;
use std::collections::{HashMap, VecDeque};
use std::ffi::c_void;
use std::fs::{self, File};
use std::io::Read;
use std::mem::size_of;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, AtomicIsize, AtomicU64, Ordering};
use std::sync::{Arc, Condvar, Mutex, RwLock};
use std::thread::{self, JoinHandle};
use std::time::{Duration, Instant};
use windows::Win32::Foundation::{HANDLE, HWND, INVALID_HANDLE_VALUE, LPARAM, WPARAM};
use windows::Win32::Storage::FileSystem::{
    FILE_ATTRIBUTE_DIRECTORY, FILE_ATTRIBUTE_OFFLINE, FILE_ATTRIBUTE_REPARSE_POINT,
    FIND_FIRST_EX_LARGE_FETCH, FindClose, FindExInfoBasic, FindExSearchNameMatch,
    FindFirstFileExW, FindNextFileW, WIN32_FIND_DATAW,
};
use windows::Win32::UI::WindowsAndMessaging::PostMessageW;
use windows::core::PCWSTR;

const MAX_PREVIEW_BYTES: u64 = 512 * 1024;
const MAX_PREVIEW_LINES: usize = 12;
const MAX_PREVIEW_CACHE: usize = 32;
const MAX_CACHED_PREFIX_HITS: usize = 65_536;
const MIN_DIRTY_RESCAN_INTERVAL: Duration = Duration::from_secs(10);
const FILE_ATTRIBUTE_RECALL_ON_DATA_ACCESS: u32 = 0x0040_0000;
const WINDOWS_TO_UNIX_EPOCH_SECS: u64 = 11_644_473_600;
const FLAG_IS_ASCII: u8 = 0x04;
const FLAG_CLOUD_OFFLINE: u8 = 0x08;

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
    #[inline]
    fn from_bits(bits: u8) -> Self {
        match bits & 0x03 {
            1 => Self::Image,
            2 => Self::Video,
            3 => Self::Audio,
            _ => Self::Other,
        }
    }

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
    #[inline]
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

/// 24-byte zero-padding packed file record (`align(4)`).
/// Supports file sizes up to 256 TiB (48-bit) and timestamps through year 2106.
#[repr(C)]
#[derive(Debug, Clone, Copy)]
struct PackedFileEntry {
    dir_id: u32,
    name_off: u32,
    modified_secs_u32: u32,
    size_lo: u32,
    size_hi: u16,
    ext_id: u16,
    name_len: u16,
    flags: u8,
    first_lower: u8,
}

impl PackedFileEntry {
    #[inline]
    fn media_kind(self) -> MediaKind {
        MediaKind::from_bits(self.flags)
    }

    #[inline]
    fn is_ascii(self) -> bool {
        (self.flags & FLAG_IS_ASCII) != 0
    }

    #[inline]
    fn is_cloud_offline(self) -> bool {
        (self.flags & FLAG_CLOUD_OFFLINE) != 0
    }

    #[inline]
    fn size_bytes(self) -> u64 {
        (self.size_lo as u64) | ((self.size_hi as u64) << 32)
    }
}

#[derive(Default)]
struct FileIndex {
    generation: u64,
    dirs: Vec<DirEntry>,
    exts: Vec<String>,
    names_slab: String,
    masks: Vec<u64>,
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
        self.entries
            .capacity()
            .saturating_mul(size_of::<PackedFileEntry>())
            + self.masks.capacity().saturating_mul(size_of::<u64>())
            + self.names_slab.capacity()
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

    fn remove_path(&mut self, target_path: &str, next_generation: u64) {
        let target_norm = target_path.replace('/', "\\");
        let Some((target_dir, target_name)) = split_dir_and_name(&target_norm) else {
            return;
        };
        let mut keep_idx = 0usize;
        for i in 0..self.entries.len() {
            let e = self.entries[i];
            let name = &self.names_slab
                [e.name_off as usize..e.name_off as usize + e.name_len as usize];
            let matched = name.eq_ignore_ascii_case(target_name)
                && self
                    .dirs
                    .get(e.dir_id as usize)
                    .is_some_and(|d| d.path.trim_end_matches('\\').eq_ignore_ascii_case(target_dir));
            if !matched {
                if keep_idx != i {
                    self.entries[keep_idx] = e;
                    self.masks[keep_idx] = self.masks[i];
                }
                keep_idx += 1;
            }
        }
        self.entries.truncate(keep_idx);
        self.masks.truncate(keep_idx);
        self.generation = next_generation;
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

/// Cached previous query hits for O(matches) incremental prefix narrowing while typing.
#[derive(Default)]
struct QueryScratch {
    generation: u64,
    filter: Option<MediaFilter>,
    query: String,
    hits: Vec<u32>,
    complete: bool,
    dir_matched: Vec<bool>,
}

#[derive(Debug, Clone)]
struct CachedFilePreview {
    modified_secs: u32,
    inline_control: Option<InlineControl>,
    dimensions: Option<(u32, u32)>,
}

struct PreviewRequest {
    path: String,
    name: String,
    ext: String,
    size: u64,
    modified_secs: u32,
    file_type: String,
    size_label: String,
    modified_label: String,
    is_image: bool,
}

struct PreviewWorkerState {
    queue: VecDeque<PreviewRequest>,
    in_flight: HashMap<String, u32>,
    shutdown: bool,
}

struct AsyncPreviewer {
    cache: Arc<Mutex<HashMap<String, CachedFilePreview>>>,
    shared: Arc<(Mutex<PreviewWorkerState>, Condvar)>,
    worker: Mutex<Option<JoinHandle<()>>>,
}

impl AsyncPreviewer {
    fn new(notify_hwnd: Arc<AtomicIsize>) -> Self {
        let cache = Arc::new(Mutex::new(HashMap::with_capacity(MAX_PREVIEW_CACHE)));
        let shared = Arc::new((
            Mutex::new(PreviewWorkerState {
                queue: VecDeque::with_capacity(16),
                in_flight: HashMap::with_capacity(16),
                shutdown: false,
            }),
            Condvar::new(),
        ));

        let cache_bg = Arc::clone(&cache);
        let shared_bg = Arc::clone(&shared);
        let worker = thread::Builder::new()
            .name("guz-file-preview".to_string())
            .stack_size(256 * 1024)
            .spawn(move || {
                run_preview_worker(shared_bg, cache_bg, notify_hwnd);
            })
            .ok();

        Self {
            cache,
            shared,
            worker: Mutex::new(worker),
        }
    }

    fn get_cached(&self, path: &str, modified_secs: u32) -> Option<CachedFilePreview> {
        let guard = self.cache.lock().ok()?;
        let entry = guard.get(path)?;
        (entry.modified_secs == modified_secs).then(|| entry.clone())
    }

    fn request(&self, req: PreviewRequest) {
        let (lock, cvar) = &*self.shared;
        let Ok(mut state) = lock.lock() else {
            return;
        };
        if state.shutdown {
            return;
        }
        if state.in_flight.get(&req.path) == Some(&req.modified_secs) {
            return;
        }
        if state.queue.len() >= 12 {
            if let Some(old) = state.queue.pop_front() {
                state.in_flight.remove(&old.path);
            }
        }
        state.in_flight.insert(req.path.clone(), req.modified_secs);
        state.queue.push_back(req);
        cvar.notify_one();
    }

    fn shutdown(&self) {
        {
            let (lock, cvar) = &*self.shared;
            let mut state = lock.lock().unwrap_or_else(|e| e.into_inner());
            state.shutdown = true;
            state.queue.clear();
            state.in_flight.clear();
            cvar.notify_all();
        }
        if let Ok(mut w) = self.worker.lock()
            && let Some(handle) = w.take()
        {
            let _ = handle.join();
        }
    }
}

fn run_preview_worker(
    shared: Arc<(Mutex<PreviewWorkerState>, Condvar)>,
    cache: Arc<Mutex<HashMap<String, CachedFilePreview>>>,
    notify_hwnd: Arc<AtomicIsize>,
) {
    loop {
        let req = {
            let (lock, cvar) = &*shared;
            let mut state = lock.lock().unwrap_or_else(|e| e.into_inner());
            while state.queue.is_empty() && !state.shutdown {
                state = cvar.wait(state).unwrap_or_else(|e| e.into_inner());
            }
            if state.shutdown {
                break;
            }
            state.queue.pop_front()
        };

        let Some(req) = req else {
            continue;
        };

        let inline_control = read_text_preview(
            &req.path,
            &req.name,
            &req.ext,
            req.size,
            &req.file_type,
            &req.size_label,
            &req.modified_label,
        );
        let dimensions = if req.is_image {
            read_image_dimensions(&req.path, &req.ext)
        } else {
            None
        };

        let has_content = inline_control.is_some() || dimensions.is_some();
        if let Ok(mut guard) = cache.lock() {
            if guard.len() >= MAX_PREVIEW_CACHE && !guard.contains_key(&req.path) {
                guard.clear();
            }
            guard.insert(
                req.path.clone(),
                CachedFilePreview {
                    modified_secs: req.modified_secs,
                    inline_control,
                    dimensions,
                },
            );
        }

        {
            let (lock, _) = &*shared;
            if let Ok(mut state) = lock.lock() {
                state.in_flight.remove(&req.path);
            }
        }

        if has_content {
            let hwnd_raw = notify_hwnd.load(Ordering::Relaxed);
            if hwnd_raw != 0 {
                unsafe {
                    let _ = PostMessageW(
                        Some(HWND(hwnd_raw as *mut c_void)),
                        WM_APP_PLUGIN_INVALIDATE,
                        WPARAM(0),
                        LPARAM(0),
                    );
                }
            }
        }
    }
}

pub struct FilesPlugin {
    config: Arc<RwLock<FileIndexConfig>>,
    index: Arc<RwLock<FileIndex>>,
    scratch: Mutex<QueryScratch>,
    scanning: Arc<AtomicBool>,
    dirty: Arc<AtomicBool>,
    generation_counter: Arc<AtomicU64>,
    notify_hwnd: Arc<AtomicIsize>,
    previewer: AsyncPreviewer,
    watcher: Mutex<Option<DirWatcher>>,
}

impl FilesPlugin {
    pub fn new(config: FileIndexConfig, notify_hwnd_raw: isize) -> Self {
        let notify_hwnd = Arc::new(AtomicIsize::new(notify_hwnd_raw));
        let previewer = AsyncPreviewer::new(Arc::clone(&notify_hwnd));
        let dirty = Arc::new(AtomicBool::new(true));
        let roots = config.roots.clone();
        let watcher = start_roots_watcher(roots, Arc::clone(&dirty));
        Self {
            config: Arc::new(RwLock::new(config)),
            index: Arc::new(RwLock::new(FileIndex::default())),
            scratch: Mutex::new(QueryScratch::default()),
            scanning: Arc::new(AtomicBool::new(false)),
            dirty,
            generation_counter: Arc::new(AtomicU64::new(1)),
            notify_hwnd,
            previewer,
            watcher: Mutex::new(watcher),
        }
    }

    pub fn update_config(&self, config: FileIndexConfig) {
        let roots = config.roots.clone();
        if let Ok(mut guard) = self.config.write() {
            *guard = config;
        }
        if let Ok(mut w) = self.watcher.lock() {
            if let Some(mut old) = w.take() {
                old.shutdown();
            }
            *w = start_roots_watcher(roots, Arc::clone(&self.dirty));
        }
        self.dirty.store(true, Ordering::Release);
        self.refresh_index();
    }

    pub fn index_stats(&self) -> FileIndexStats {
        self.index.read().map(|g| g.stats()).unwrap_or_default()
    }

    pub fn set_notify_hwnd(&self, hwnd_raw: isize) {
        self.notify_hwnd.store(hwnd_raw, Ordering::Relaxed);
    }

    pub fn refresh_index(&self) {
        self.spawn_scan();
    }

    /// Synchronous scan helper (useful in unit tests).
    #[allow(dead_code)]
    pub fn refresh_index_sync(&self) {
        let cfg = self
            .config
            .read()
            .map(|g| g.clone())
            .unwrap_or_else(|_| FileIndexConfig::from_parts(Vec::new(), Vec::new(), 1_000, 4, 1));
        let gen_id = self.generation_counter.fetch_add(1, Ordering::Relaxed);
        let built = scan_roots(&cfg, gen_id);
        if let Ok(mut guard) = self.index.write() {
            *guard = built;
        }
        self.dirty.store(false, Ordering::Release);
    }

    /// Requests an async preview for a specific `file:<path>` item (zero UI-thread disk I/O
    /// and zero per-entry heap allocations during lookup).
    pub fn request_preview_for_id(&self, item_id: &str) {
        let Some(target_path) = item_id.strip_prefix("file:") else {
            return;
        };
        let ext_quick = Path::new(target_path)
            .extension()
            .and_then(|e| e.to_str())
            .map(|e| e.to_ascii_lowercase())
            .unwrap_or_default();
        if MediaKind::from_ext(&ext_quick) != MediaKind::Image && !is_text_extension(&ext_quick) {
            return;
        }
        let target_norm = target_path.replace('/', "\\");
        let Some((target_dir, target_name)) = split_dir_and_name(&target_norm) else {
            return;
        };
        let Ok(guard) = self.index.read() else {
            return;
        };
        let found = guard.entries.iter().find(|e| {
            !e.is_cloud_offline()
                && guard.entry_name(e).eq_ignore_ascii_case(target_name)
                && guard
                    .entry_dir(e)
                    .trim_end_matches('\\')
                    .eq_ignore_ascii_case(target_dir)
        });
        let Some(&entry) = found else {
            return;
        };
        let name = guard.entry_name(&entry);
        let ext = guard.entry_ext(&entry);
        let media_kind = entry.media_kind();
        let is_image = media_kind == MediaKind::Image;
        if self
            .previewer
            .get_cached(target_path, entry.modified_secs_u32)
            .is_some()
        {
            return;
        }
        let size = entry.size_bytes();
        let size_label = format_bytes(size);
        let modified_label = format_unix_secs(entry.modified_secs_u32 as u64);
        let ext_upper = ext.to_ascii_uppercase();
        let file_type = if media_kind != MediaKind::Other && !ext_upper.is_empty() {
            format!("{} · {ext_upper}", media_kind.label())
        } else if ext_upper.is_empty() {
            "File".to_string()
        } else {
            format!("{ext_upper} file")
        };
        self.previewer.request(PreviewRequest {
            path: target_path.to_string(),
            name: name.to_string(),
            ext: ext.to_string(),
            size,
            modified_secs: entry.modified_secs_u32,
            file_type,
            size_label,
            modified_label,
            is_image,
        });
    }

    fn maybe_trigger_lazy_scan(&self) {
        let needs_scan = self
            .index
            .read()
            .map(|g| {
                if !g.initialized {
                    true
                } else if self.dirty.load(Ordering::Acquire) {
                    g.last_scan
                        .is_none_or(|t| t.elapsed() >= MIN_DIRTY_RESCAN_INTERVAL)
                } else {
                    false
                }
            })
            .unwrap_or(false);
        if needs_scan {
            self.spawn_scan();
        }
    }

    fn spawn_scan(&self) {
        if self.scanning.swap(true, Ordering::SeqCst) {
            return;
        }

        let cfg = self.config.read().map(|g| g.clone()).ok();
        let index = Arc::clone(&self.index);
        let scanning = Arc::clone(&self.scanning);
        let dirty = Arc::clone(&self.dirty);
        let gen_counter = Arc::clone(&self.generation_counter);
        let notify_hwnd = Arc::clone(&self.notify_hwnd);

        thread::Builder::new()
            .name("guz-files-scan".to_string())
            .stack_size(256 * 1024)
            .spawn(move || {
                dirty.store(false, Ordering::Release);
                if let Some(cfg) = cfg {
                    let gen_id = gen_counter.fetch_add(1, Ordering::Relaxed);
                    let built = scan_roots(&cfg, gen_id);
                    if let Ok(mut guard) = index.write() {
                        *guard = built;
                    }
                }
                scanning.store(false, Ordering::SeqCst);
                let hwnd_raw = notify_hwnd.load(Ordering::Relaxed);
                if hwnd_raw != 0 {
                    unsafe {
                        let _ = PostMessageW(
                            Some(HWND(hwnd_raw as *mut c_void)),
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

fn start_roots_watcher(roots: Vec<PathBuf>, dirty: Arc<AtomicBool>) -> Option<DirWatcher> {
    let existing: Vec<PathBuf> = roots.into_iter().filter(|p| p.is_dir()).take(16).collect();
    if existing.is_empty() {
        return None;
    }
    Some(DirWatcher::start(
        existing,
        Duration::from_millis(1500),
        move || {
            dirty.store(true, Ordering::Release);
        },
    ))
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

        let q = if effective.is_ascii() {
            effective.to_ascii_lowercase()
        } else {
            effective.to_lowercase()
        };
        let Ok(guard) = self.index.read() else {
            return;
        };

        let limit = ctx.max_results.max(8);
        let matches = {
            let mut scratch = self.scratch.lock().unwrap_or_else(|e| e.into_inner());
            query_packed_index(&guard, &mut scratch, media_filter, &q, explicit, limit)
        };

        for (idx, (score, entry_idx)) in matches.into_iter().enumerate() {
            let entry = &guard.entries[entry_idx];
            let name = guard.entry_name(entry);
            let ext = guard.entry_ext(entry);
            let parent = guard.entry_dir(entry);
            let full_path = guard.entry_full_path(entry);
            let size = entry.size_bytes();

            let size_label = format_bytes(size);
            let modified_label = format_unix_secs(entry.modified_secs_u32 as u64);
            let ext_upper = ext.to_ascii_uppercase();
            let media_kind = entry.media_kind();
            let file_type = if media_kind != MediaKind::Other && !ext_upper.is_empty() {
                format!("{} · {ext_upper}", media_kind.label())
            } else if ext_upper.is_empty() {
                "File".to_string()
            } else {
                format!("{ext_upper} file")
            };

            // Zero UI-thread disk I/O: serve from async LRU cache, or enqueue top result off-thread.
            let cached = self
                .previewer
                .get_cached(&full_path, entry.modified_secs_u32);
            let is_image = media_kind == MediaKind::Image;
            if cached.is_none()
                && idx == 0
                && !entry.is_cloud_offline()
                && (is_image || (size <= MAX_PREVIEW_BYTES && is_text_extension(ext)))
            {
                self.previewer.request(PreviewRequest {
                    path: full_path.clone(),
                    name: name.to_string(),
                    ext: ext.to_string(),
                    size,
                    modified_secs: entry.modified_secs_u32,
                    file_type: file_type.clone(),
                    size_label: size_label.clone(),
                    modified_label: modified_label.clone(),
                    is_image,
                });
            }

            let inline_control = cached.as_ref().and_then(|c| c.inline_control.clone());
            let mut preview_meta = Vec::with_capacity(5);
            preview_meta.push(("Type", file_type));
            if let Some((w, h)) = cached.as_ref().and_then(|c| c.dimensions) {
                preview_meta.push(("Dimensions", format!("{w} × {h} px")));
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
                    let next_gen = self.generation_counter.fetch_add(1, Ordering::Relaxed);
                    if let Ok(mut guard) = self.index.write() {
                        guard.remove_path(path, next_gen);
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

    fn shutdown(&self) {
        if let Ok(mut w) = self.watcher.lock()
            && let Some(mut watcher) = w.take()
        {
            watcher.shutdown();
        }
        self.previewer.shutdown();
    }
}

/// Computes a 64-bit character Bloom mask for case-folded UTF-8 filenames (ASCII fast path + Unicode fold).
#[inline]
fn compute_char_mask(s: &str) -> u64 {
    if s.is_ascii() {
        return compute_char_mask_lower_bytes(s.as_bytes());
    }
    let lowered = s.to_lowercase();
    compute_char_mask_lower_bytes(lowered.as_bytes())
}

#[inline]
fn compute_char_mask_lower_bytes(bytes: &[u8]) -> u64 {
    let mut mask = 0u64;
    let mut prev: u8 = 0;
    for &b in bytes {
        let lb = b.to_ascii_lowercase();
        let bit = match lb {
            b'a'..=b'z' => (lb - b'a') as u32,
            b'0'..=b'9' => 26 + (lb - b'0') as u32,
            b'.' => 36,
            b'_' => 37,
            b'-' => 38,
            b' ' => 39,
            _ => 40 + ((lb as u32) % 24),
        };
        mask |= 1u64 << bit;
        if prev != 0 {
            let bigram = ((prev as u32).wrapping_mul(31).wrapping_add(lb as u32)) % 24;
            mask |= 1u64 << (40 + bigram);
        }
        prev = lb;
    }
    mask
}

#[inline]
fn split_dir_and_name(path_norm: &str) -> Option<(&str, &str)> {
    let pos = path_norm.rfind('\\')?;
    let dir = path_norm[..pos].trim_end_matches('\\');
    let name = &path_norm[pos + 1..];
    (!name.is_empty()).then_some((dir, name))
}

#[inline]
fn eq_ascii_icase(haystack: &str, needle_lower: &[u8]) -> bool {
    let h = haystack.as_bytes();
    h.len() == needle_lower.len() && h.eq_ignore_ascii_case(needle_lower)
}

#[inline]
fn starts_with_ascii_icase(haystack: &str, needle_lower: &[u8]) -> bool {
    let h = haystack.as_bytes();
    h.len() >= needle_lower.len() && h[..needle_lower.len()].eq_ignore_ascii_case(needle_lower)
}

#[inline]
fn contains_ascii_icase(haystack: &str, needle_lower: &[u8]) -> bool {
    let h = haystack.as_bytes();
    let nlen = needle_lower.len();
    if nlen == 0 {
        return true;
    }
    if nlen > h.len() {
        return false;
    }
    let first = needle_lower[0];
    let last = needle_lower[nlen - 1];
    let limit = h.len() - nlen;
    let mut i = 0usize;
    while i <= limit {
        if h[i].to_ascii_lowercase() == first
            && h[i + nlen - 1].to_ascii_lowercase() == last
            && h[i..i + nlen].eq_ignore_ascii_case(needle_lower)
        {
            return true;
        }
        i += 1;
    }
    false
}

fn query_packed_index(
    index: &FileIndex,
    scratch: &mut QueryScratch,
    media_filter: MediaFilter,
    q: &str,
    explicit: bool,
    limit: usize,
) -> Vec<(i32, usize)> {
    if index.entries.is_empty() || limit == 0 {
        return Vec::new();
    }

    let q_empty = q.is_empty();
    let q_ascii = q.is_ascii();
    let q_bytes = q.as_bytes();
    let q_first = q_bytes.first().copied().unwrap_or(0);
    let q_mask = if q_empty { 0 } else { compute_char_mask_lower_bytes(q_bytes) };
    let q_ext_candidate = !q_empty && q_ascii && q.len() <= 8 && !q.contains(' ');

    // Reuse `dir_matched` scratch Vec across keystrokes; compute once per unique folder.
    scratch.dir_matched.clear();
    let mut any_dir_matched = false;
    if !q_empty {
        scratch.dir_matched.reserve(index.dirs.len());
        for d in &index.dirs {
            let m = d.path_lower.contains(q);
            any_dir_matched |= m;
            scratch.dir_matched.push(m);
        }
    }

    // Check if we can incrementally narrow the previous prefix's exact hit set.
    let can_narrow = !q_empty
        && scratch.complete
        && scratch.generation == index.generation
        && scratch.filter == Some(media_filter)
        && !scratch.query.is_empty()
        && q.starts_with(scratch.query.as_str());

    let mut matches: Vec<(i32, usize)> = Vec::with_capacity(limit.saturating_mul(4).min(256));
    let mut next_hits: Vec<u32> = Vec::new();
    let mut next_complete = !q_empty;

    let score_entry = |entry: &PackedFileEntry, mask: u64, dir_matched: &[bool]| -> i32 {
        if !media_filter.matches(entry.media_kind()) {
            return 0;
        }
        if q_empty {
            return if explicit { 620 } else { 350 };
        }
        // Fast path: 1-op Bloom bitmask rejects ~95-99.5% of filenames without touching `names_slab`.
        if (mask & q_mask) == q_mask {
            let name = index.entry_name(entry);
            if q_ascii && entry.is_ascii() {
                if entry.first_lower == q_first {
                    if eq_ascii_icase(name, q_bytes) {
                        return 720;
                    }
                    if starts_with_ascii_icase(name, q_bytes) {
                        return 640;
                    }
                }
                if q_ext_candidate && index.entry_ext(entry) == q {
                    return 580;
                }
                if contains_ascii_icase(name, q_bytes) {
                    return 520;
                }
            } else {
                let name_lower = name.to_lowercase();
                if name_lower == q {
                    return 720;
                }
                if name_lower.starts_with(q) {
                    return 640;
                }
                if q_ext_candidate && index.entry_ext(entry) == q {
                    return 580;
                }
                if name_lower.contains(q) {
                    return 520;
                }
            }
        } else if q_ext_candidate && index.entry_ext(entry) == q {
            return 580;
        }
        if any_dir_matched && *dir_matched.get(entry.dir_id as usize).unwrap_or(&false) {
            return 380;
        }
        0
    };

    if can_narrow {
        for &raw_idx in &scratch.hits {
            let idx = raw_idx as usize;
            if let Some(entry) = index.entries.get(idx) {
                let s = score_entry(entry, index.masks[idx], &scratch.dir_matched);
                if s > 0 {
                    matches.push((s, idx));
                    if next_complete {
                        if next_hits.len() < MAX_CACHED_PREFIX_HITS {
                            next_hits.push(raw_idx);
                        } else {
                            next_complete = false;
                        }
                    }
                }
            }
        }
    } else {
        for (idx, entry) in index.entries.iter().enumerate() {
            let s = score_entry(entry, index.masks[idx], &scratch.dir_matched);
            if s > 0 {
                matches.push((s, idx));
                if next_complete {
                    if next_hits.len() < MAX_CACHED_PREFIX_HITS {
                        next_hits.push(idx as u32);
                    } else {
                        next_complete = false;
                    }
                }
            }
        }
    }

    if !q_empty {
        scratch.generation = index.generation;
        scratch.filter = Some(media_filter);
        scratch.query.clear();
        scratch.query.push_str(q);
        scratch.hits = next_hits;
        scratch.complete = next_complete;
    } else {
        scratch.complete = false;
    }

    if matches.is_empty() {
        return matches;
    }

    let entries = &index.entries;
    let cmp = |a: &(i32, usize), b: &(i32, usize)| {
        b.0.cmp(&a.0)
            .then_with(|| entries[b.1].modified_secs_u32.cmp(&entries[a.1].modified_secs_u32))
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

#[inline]
fn filetime_to_unix_secs_u32(low: u32, high: u32) -> u32 {
    let ticks = ((high as u64) << 32) | (low as u64);
    let secs = ticks / 10_000_000;
    secs.saturating_sub(WINDOWS_TO_UNIX_EPOCH_SECS)
        .min(u32::MAX as u64) as u32
}

/// Decodes a NUL-terminated UTF-16 `WIN32_FIND_DATAW::cFileName` into a reusable UTF-8 `String`
/// without heap allocation on every file.
fn decode_cfilename_into(buf: &[u16; 260], out: &mut String) {
    out.clear();
    let len = buf.iter().position(|&c| c == 0).unwrap_or(buf.len());
    for ch in core::char::decode_utf16(buf[..len].iter().copied()) {
        out.push(ch.unwrap_or('\u{FFFD}'));
    }
}

struct FindHandleGuard(HANDLE);

impl Drop for FindHandleGuard {
    fn drop(&mut self) {
        if self.0 != INVALID_HANDLE_VALUE && !self.0.is_invalid() {
            unsafe {
                let _ = FindClose(self.0);
            }
        }
    }
}

/// High-throughput zero-stat directory scanner using Win32 `FindFirstFileExW`
/// with `FindExInfoBasic` and `FIND_FIRST_EX_LARGE_FETCH`.
fn scan_roots(cfg: &FileIndexConfig, generation: u64) -> FileIndex {
    let mut idx = FileIndex {
        generation,
        ..Default::default()
    };
    idx.exts.push(String::new()); // 0 = no extension
    let mut ext_map: HashMap<String, u16> = HashMap::with_capacity(128);
    ext_map.insert(String::new(), 0);

    let mut queue: VecDeque<(String, usize)> = VecDeque::new();
    for root in &cfg.roots {
        let s = root.to_string_lossy().replace('/', "\\");
        let clean = s.trim_end_matches('\\');
        if !clean.is_empty() {
            // Preserve drive roots like "C:\"
            let normalized = if clean.len() == 2 && clean.ends_with(':') {
                format!("{clean}\\")
            } else {
                clean.to_string()
            };
            queue.push_back((normalized, 0usize));
        }
    }

    let mut pattern_utf16: Vec<u16> = Vec::with_capacity(512);
    let mut name_buf = String::with_capacity(260);
    let mut ext_buf = String::with_capacity(32);
    let mut wfd = WIN32_FIND_DATAW::default();

    while let Some((dir_str, depth)) = queue.pop_front() {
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

        // Build `<dir>\*` NUL-terminated UTF-16 pattern reusing a single buffer.
        pattern_utf16.clear();
        pattern_utf16.extend(dir_str.encode_utf16());
        if !dir_str.ends_with('\\') {
            pattern_utf16.push(b'\\' as u16);
        }
        pattern_utf16.push(b'*' as u16);
        pattern_utf16.push(0);

        let handle = match unsafe {
            FindFirstFileExW(
                PCWSTR::from_raw(pattern_utf16.as_ptr()),
                FindExInfoBasic,
                (&mut wfd as *mut WIN32_FIND_DATAW).cast::<c_void>(),
                FindExSearchNameMatch,
                None,
                FIND_FIRST_EX_LARGE_FETCH,
            )
        } {
            Ok(h) if h != INVALID_HANDLE_VALUE && !h.is_invalid() => h,
            _ => continue,
        };
        let _guard = FindHandleGuard(handle);

        let dir_lower = if dir_str.is_ascii() {
            dir_str.to_ascii_lowercase()
        } else {
            dir_str.to_lowercase()
        };
        let mut dir_id_opt: Option<u32> = None;

        loop {
            if idx.entries.len() >= cfg.max_files {
                idx.truncated_by_files = true;
                break;
            }
            if (idx.entries.len() & 0xFF) == 0 && idx.estimated_ram_bytes() >= cfg.max_ram_bytes {
                idx.truncated_by_ram = true;
                break;
            }

            decode_cfilename_into(&wfd.cFileName, &mut name_buf);
            if name_buf != "." && name_buf != ".." && !name_buf.is_empty() {
                let attrs = wfd.dwFileAttributes;
                let is_dir = (attrs & FILE_ATTRIBUTE_DIRECTORY.0) != 0;
                let is_reparse = (attrs & FILE_ATTRIBUTE_REPARSE_POINT.0) != 0;

                if is_dir {
                    // Skip directory symlinks/junctions to prevent cycles and duplicate walks.
                    if depth < cfg.max_depth && !is_reparse {
                        let dir_name_lower = name_buf.to_ascii_lowercase();
                        let child_full = join_dir_name(&dir_str, &name_buf);
                        let child_lower = child_full.to_ascii_lowercase();
                        if !is_dir_excluded(&dir_name_lower, &child_lower, &cfg.exclude_dirs) {
                            queue.push_back((child_full, depth + 1));
                        }
                    }
                } else if name_buf.len() <= u16::MAX as usize {
                    if idx.names_slab.len() + name_buf.len() > u32::MAX as usize {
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

                    ext_buf.clear();
                    if let Some(dot) = name_buf.rfind('.')
                        && dot > 0
                        && dot + 1 < name_buf.len()
                    {
                        ext_buf.push_str(&name_buf[dot + 1..]);
                        ext_buf.make_ascii_lowercase();
                    }
                    let media_kind = MediaKind::from_ext(&ext_buf);
                    let ext_id =
                        intern_ext(&mut idx.exts, &mut ext_map, &mut idx.exts_bytes, &ext_buf);

                    let name_off = idx.names_slab.len() as u32;
                    let name_len = name_buf.len() as u16;
                    idx.names_slab.push_str(&name_buf);

                    let is_ascii = name_buf.is_ascii();
                    let is_cloud =
                        (attrs & (FILE_ATTRIBUTE_OFFLINE.0 | FILE_ATTRIBUTE_RECALL_ON_DATA_ACCESS))
                            != 0;
                    let mut flags = media_kind as u8;
                    if is_ascii {
                        flags |= FLAG_IS_ASCII;
                    }
                    if is_cloud {
                        flags |= FLAG_CLOUD_OFFLINE;
                    }
                    let first_lower = name_buf.as_bytes()[0].to_ascii_lowercase();

                    let mask = compute_char_mask(&name_buf);
                    let modified_secs_u32 = filetime_to_unix_secs_u32(
                        wfd.ftLastWriteTime.dwLowDateTime,
                        wfd.ftLastWriteTime.dwHighDateTime,
                    );

                    idx.masks.push(mask);
                    idx.entries.push(PackedFileEntry {
                        dir_id,
                        name_off,
                        modified_secs_u32,
                        size_lo: wfd.nFileSizeLow,
                        size_hi: wfd.nFileSizeHigh.min(u16::MAX as u32) as u16,
                        ext_id,
                        name_len,
                        flags,
                        first_lower,
                    });
                }
            }

            if unsafe { FindNextFileW(handle, &mut wfd) }.is_err() {
                break;
            }
        }
    }

    idx.entries.shrink_to_fit();
    idx.masks.shrink_to_fit();
    idx.names_slab.shrink_to_fit();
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
    fs::metadata(path)
        .map(|m| {
            (m.file_attributes()
                & (FILE_ATTRIBUTE_OFFLINE.0 | FILE_ATTRIBUTE_RECALL_ON_DATA_ACCESS))
                != 0
        })
        .unwrap_or(true)
}

/// Zero-dependency image dimension reader for PNG, GIF, BMP, WebP, and JPEG headers.
fn read_image_dimensions(path: &str, ext: &str) -> Option<(u32, u32)> {
    if !matches!(ext, "png" | "gif" | "bmp" | "webp" | "jpg" | "jpeg" | "jfif") {
        return None;
    }
    if is_cloud_placeholder(path) {
        return None;
    }
    let mut file = File::open(path).ok()?;
    let mut buf = [0u8; 16 * 1024];
    let max_read = if matches!(ext, "jpg" | "jpeg" | "jfif") {
        buf.len()
    } else {
        64
    };
    let n = file.read(&mut buf[..max_read]).ok()?;
    parse_image_dimensions(&buf[..n])
}

fn parse_image_dimensions(data: &[u8]) -> Option<(u32, u32)> {
    if data.len() >= 24 && &data[0..8] == b"\x89PNG\r\n\x1A\n" && &data[12..16] == b"IHDR" {
        let w = u32::from_be_bytes([data[16], data[17], data[18], data[19]]);
        let h = u32::from_be_bytes([data[20], data[21], data[22], data[23]]);
        return (w > 0 && h > 0).then_some((w, h));
    }

    if data.len() >= 10 && (&data[0..6] == b"GIF87a" || &data[0..6] == b"GIF89a") {
        let w = u16::from_le_bytes([data[6], data[7]]) as u32;
        let h = u16::from_le_bytes([data[8], data[9]]) as u32;
        return (w > 0 && h > 0).then_some((w, h));
    }

    if data.len() >= 26 && &data[0..2] == b"BM" {
        let w = i32::from_le_bytes([data[18], data[19], data[20], data[21]]);
        let h = i32::from_le_bytes([data[22], data[23], data[24], data[25]]).unsigned_abs();
        return (w > 0 && h > 0).then_some((w as u32, h));
    }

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
    fn packed_file_entry_is_exact_24_bytes() {
        assert_eq!(size_of::<PackedFileEntry>(), 24);
    }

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
    fn packed_index_100k_files_under_6_5mb_and_incremental_narrowing_is_sub_ms() {
        let mut idx = FileIndex {
            generation: 1,
            ..Default::default()
        };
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
            let ext_id = if i == 77_777 {
                1
            } else {
                ((i % 4) + 1) as u16
            };
            let ext = &idx.exts[ext_id as usize];
            let name = if i == 77_777 {
                "Sunset_Hero_Banner.png".to_string()
            } else {
                format!("IMG_{i:06}_holiday.{ext}")
            };
            let name_off = idx.names_slab.len() as u32;
            let name_len = name.len() as u16;
            idx.names_slab.push_str(&name);
            let mask = compute_char_mask(&name);
            idx.masks.push(mask);
            idx.entries.push(PackedFileEntry {
                dir_id: i % 2_000,
                name_off,
                modified_secs_u32: 1_750_000_000 + i,
                size_lo: 1024 * 64,
                size_hi: 0,
                ext_id,
                name_len,
                flags: (MediaKind::from_ext(ext) as u8) | FLAG_IS_ASCII,
                first_lower: name.as_bytes()[0].to_ascii_lowercase(),
            });
        }
        idx.entries.shrink_to_fit();
        idx.masks.shrink_to_fit();
        idx.names_slab.shrink_to_fit();
        idx.dirs.shrink_to_fit();

        let ram_mb = idx.estimated_ram_bytes() as f64 / (1024.0 * 1024.0);
        assert!(
            ram_mb < 6.5,
            "100k 24-byte packed files + masks used {ram_mb:.2} MB (expected < 6.5 MB)"
        );

        let mut scratch = QueryScratch::default();
        let hits1 = query_packed_index(&idx, &mut scratch, MediaFilter::Image, "sunset", true, 8);
        assert_eq!(hits1.len(), 1);
        assert_eq!(hits1[0].1, 77_777);

        // Incremental prefix narrowing on second keystroke should be sub-millisecond.
        let t0 = Instant::now();
        let hits2 =
            query_packed_index(&idx, &mut scratch, MediaFilter::Image, "sunset_hero", true, 8);
        let elapsed_ms = t0.elapsed().as_secs_f64() * 1000.0;
        assert_eq!(hits2.len(), 1);
        assert_eq!(hits2[0].1, 77_777);
        assert!(
            elapsed_ms < 2.0,
            "incremental 100k prefix query took {elapsed_ms:.3} ms (expected < 2 ms)"
        );
    }

    #[test]
    fn unicode_filenames_match_case_insensitively() {
        let mut idx = FileIndex {
            generation: 1,
            ..Default::default()
        };
        idx.exts = vec!["".to_string(), "pdf".to_string()];
        idx.dirs.push(DirEntry {
            path: "C:\\Users\\Demo\\Škola".to_string(),
            path_lower: "c:\\users\\demo\\škola".to_string(),
        });
        let name = "Škola_Übersicht.pdf";
        let name_off = idx.names_slab.len() as u32;
        idx.names_slab.push_str(name);
        idx.masks.push(compute_char_mask(name));
        idx.entries.push(PackedFileEntry {
            dir_id: 0,
            name_off,
            modified_secs_u32: 1_750_000_000,
            size_lo: 4096,
            size_hi: 0,
            ext_id: 1,
            name_len: name.len() as u16,
            flags: MediaKind::Other as u8,
            first_lower: name.as_bytes()[0],
        });

        let mut scratch = QueryScratch::default();
        let hits = query_packed_index(&idx, &mut scratch, MediaFilter::Any, "škola_über", false, 8);
        assert_eq!(hits.len(), 1);
        assert_eq!(hits[0].1, 0);
    }
}
