//! Lightweight bounded file & media search across Documents, Downloads, Desktop, Pictures, Videos, and Music.

use crate::core::{
    ActionItem, ActionKind, BuiltinIcon, Category, ExecOutcome, IconRef, InlineControl,
    LauncherPlugin, QueryCtx, ResultItem, WM_APP_PLUGIN_INVALIDATE,
};
use std::fs::{self, File};
use std::io::Read;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, AtomicIsize, Ordering};
use std::sync::{Arc, RwLock};
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};
use windows::Win32::Foundation::{HWND, LPARAM, WPARAM};
use windows::Win32::UI::WindowsAndMessaging::PostMessageW;

const MAX_INDEXED_FILES: usize = 8_000;
const MAX_DEPTH: usize = 6;
const MAX_PREVIEW_BYTES: u64 = 512 * 1024;
const MAX_PREVIEW_LINES: usize = 12;
const RESCAN_COOLDOWN: Duration = Duration::from_secs(60);

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum MediaKind {
    Image,
    Video,
    Audio,
    Other,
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

const IGNORED_DIRS: &[&str] = &[
    "node_modules",
    ".git",
    "target",
    ".hg",
    ".svn",
    "$recycle.bin",
    "system volume information",
    "__pycache__",
    ".venv",
    "venv",
    "dist",
    "build",
    ".next",
];

#[derive(Debug, Clone)]
struct FileEntry {
    name: String,
    name_lower: String,
    path: String,
    parent: String,
    ext: String,
    media_kind: MediaKind,
    size: u64,
    modified: Option<SystemTime>,
}

#[derive(Default)]
struct FileIndex {
    entries: Vec<FileEntry>,
    last_scan: Option<Instant>,
    initialized: bool,
}

pub struct FilesPlugin {
    roots: Arc<RwLock<Vec<PathBuf>>>,
    index: Arc<RwLock<FileIndex>>,
    scanning: Arc<AtomicBool>,
    notify_hwnd: Arc<AtomicIsize>,
}

impl FilesPlugin {
    pub fn new(roots: Vec<String>, notify_hwnd_raw: isize) -> Self {
        let root_paths = roots
            .into_iter()
            .filter(|s| !s.trim().is_empty())
            .map(PathBuf::from)
            .collect();
        Self {
            roots: Arc::new(RwLock::new(root_paths)),
            index: Arc::new(RwLock::new(FileIndex::default())),
            scanning: Arc::new(AtomicBool::new(false)),
            notify_hwnd: Arc::new(AtomicIsize::new(notify_hwnd_raw)),
        }
    }

    pub fn update_roots(&self, roots: Vec<String>) {
        let next: Vec<PathBuf> = roots
            .into_iter()
            .filter(|s| !s.trim().is_empty())
            .map(PathBuf::from)
            .collect();
        if let Ok(mut guard) = self.roots.write() {
            *guard = next;
        }
        self.refresh_index();
    }

    pub fn set_notify_hwnd(&self, hwnd_raw: isize) {
        self.notify_hwnd.store(hwnd_raw, Ordering::Relaxed);
    }

    /// Update configured search roots and trigger a fresh background scan on next query/refresh.
    pub fn refresh_index(&self) {
        self.spawn_scan(true);
    }

    /// Synchronous scan helper (useful in unit tests).
    #[allow(dead_code)]
    pub fn refresh_index_sync(&self) {
        let roots = self.roots.read().map(|g| g.clone()).unwrap_or_default();
        let entries = scan_roots(&roots);
        if let Ok(mut guard) = self.index.write() {
            guard.entries = entries;
            guard.last_scan = Some(Instant::now());
            guard.initialized = true;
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

        let roots = self.roots.read().map(|g| g.clone()).unwrap_or_default();
        let index = Arc::clone(&self.index);
        let scanning = Arc::clone(&self.scanning);
        let notify_hwnd = Arc::clone(&self.notify_hwnd);

        std::thread::Builder::new()
            .name("guz-files-scan".to_string())
            .spawn(move || {
                let entries = scan_roots(&roots);
                if let Ok(mut guard) = index.write() {
                    guard.entries = entries;
                    guard.last_scan = Some(Instant::now());
                    guard.initialized = true;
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
        "Search Documents, Downloads, Desktop, Pictures, Videos, and Music (img/vid/audio/media)"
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

        let mut matches: Vec<(i32, &FileEntry)> = Vec::new();
        for entry in &guard.entries {
            if !media_filter.matches(entry.media_kind) {
                continue;
            }
            let score = if q.is_empty() {
                if explicit { 620 } else { 350 }
            } else if entry.name_lower == q {
                720
            } else if entry.name_lower.starts_with(&q) {
                640
            } else if entry.ext == q {
                580
            } else if entry.name_lower.contains(&q) {
                520
            } else if contains_ascii_icase(&entry.path, &q) {
                380
            } else {
                continue;
            };
            matches.push((score, entry));
        }

        matches.sort_by(|a, b| {
            b.0.cmp(&a.0)
                .then_with(|| b.1.modified.cmp(&a.1.modified))
        });

        let limit = ctx.max_results.max(8);
        for (idx, (score, entry)) in matches.into_iter().take(limit).enumerate() {
            let size_label = format_bytes(entry.size);
            let modified_label = format_system_time(entry.modified);
            let ext_upper = entry.ext.to_ascii_uppercase();
            let file_type = if entry.media_kind != MediaKind::Other && !ext_upper.is_empty() {
                format!("{} · {ext_upper}", entry.media_kind.label())
            } else if ext_upper.is_empty() {
                "File".to_string()
            } else {
                format!("{ext_upper} file")
            };

            // Read preview snippet (for text) or header dimensions (for images) on top 3 matches.
            let inline_control = if idx < 3 {
                read_text_preview(entry, &file_type, &size_label, &modified_label)
            } else {
                None
            };
            let mut preview_meta = Vec::with_capacity(5);
            preview_meta.push(("Type", file_type));
            if idx < 3 && entry.media_kind == MediaKind::Image {
                if let Some((w, h)) = read_image_dimensions(&entry.path, &entry.ext) {
                    preview_meta.push(("Dimensions", format!("{w} × {h} px")));
                }
            }
            preview_meta.push(("Size", size_label.clone()));
            preview_meta.push(("Modified", modified_label));
            preview_meta.push(("Folder", entry.parent.clone()));

            out.push(ResultItem {
                id: format!("file:{}", entry.path),
                plugin_id: self.id(),
                category: Category::Files,
                title: entry.name.clone(),
                subtitle: format!("{} · {size_label}", entry.parent),
                score,
                icon: IconRef::ShellPath(entry.path.clone()),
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
                        shortcut: "Ctrl+Shift+C",
                        kind: ActionKind::CopyPath,
                        badge: None,
                        icon: BuiltinIcon::Clipboard,
                    },
                    ActionItem {
                        label: "Move to Recycle Bin",
                        shortcut: "Hold ↵",
                        kind: ActionKind::Remove,
                        badge: Some("Hold".to_string()),
                        icon: BuiltinIcon::Warning,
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
                        guard.entries.retain(|e| e.path != path);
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

fn contains_ascii_icase(haystack: &str, needle_lower: &str) -> bool {
    let n = needle_lower.as_bytes();
    if n.is_empty() {
        return true;
    }
    haystack
        .as_bytes()
        .windows(n.len())
        .any(|w| w.eq_ignore_ascii_case(n))
}

fn scan_roots(roots: &[PathBuf]) -> Vec<FileEntry> {
    let mut out = Vec::with_capacity(512);
    let mut queue = std::collections::VecDeque::new();
    for root in roots {
        queue.push_back((root.clone(), 0usize));
    }
    while let Some((dir, depth)) = queue.pop_front() {
        if out.len() >= MAX_INDEXED_FILES || depth > MAX_DEPTH {
            continue;
        }
        let Ok(rd) = fs::read_dir(&dir) else {
            continue;
        };
        let parent = dir.to_string_lossy().into_owned();
        for item in rd.flatten() {
            if out.len() >= MAX_INDEXED_FILES {
                break;
            }
            let Ok(ft) = item.file_type() else {
                continue;
            };
            let path = item.path();
            if ft.is_dir() {
                if depth < MAX_DEPTH {
                    let dir_name = item.file_name().to_string_lossy().to_ascii_lowercase();
                    if !IGNORED_DIRS.contains(&dir_name.as_str()) {
                        queue.push_back((path, depth + 1));
                    }
                }
            } else if ft.is_file() {
                let Ok(meta) = item.metadata() else {
                    continue;
                };
                let name = item.file_name().to_string_lossy().into_owned();
                let name_lower = name.to_ascii_lowercase();
                let ext = path
                    .extension()
                    .map(|e| e.to_string_lossy().to_ascii_lowercase())
                    .unwrap_or_default();
                let media_kind = MediaKind::from_ext(&ext);
                out.push(FileEntry {
                    name,
                    name_lower,
                    path: path.to_string_lossy().into_owned(),
                    parent: parent.clone(),
                    ext,
                    media_kind,
                    size: meta.len(),
                    modified: meta.modified().ok(),
                });
            }
        }
    }
    out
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
    entry: &FileEntry,
    file_type: &str,
    size_label: &str,
    modified_label: &str,
) -> Option<InlineControl> {
    if entry.size > MAX_PREVIEW_BYTES || !is_text_extension(&entry.ext) {
        return None;
    }
    // Avoid blocking on OneDrive Files On-Demand / cloud placeholders (OFFLINE | RECALL_ON_DATA_ACCESS).
    use std::os::windows::fs::MetadataExt;
    const FILE_ATTRIBUTE_OFFLINE: u32 = 0x1000;
    const FILE_ATTRIBUTE_RECALL_ON_DATA_ACCESS: u32 = 0x0040_0000;
    let attrs = fs::metadata(&entry.path).ok()?.file_attributes();
    if (attrs & (FILE_ATTRIBUTE_OFFLINE | FILE_ATTRIBUTE_RECALL_ON_DATA_ACCESS)) != 0 {
        return None;
    }
    let mut file = File::open(&entry.path).ok()?;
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
        title: entry.name.clone(),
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

/// Format `SystemTime` as `YYYY-MM-DD` (UTC) using Howard Hinnant's civil-from-days formula.
fn format_system_time(time: Option<SystemTime>) -> String {
    let Some(t) = time else {
        return "Unknown".to_string();
    };
    let secs = t
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_secs())
        .unwrap_or(0);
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
        .map(|m| (m.file_attributes() & (FILE_ATTRIBUTE_OFFLINE | FILE_ATTRIBUTE_RECALL_ON_DATA_ACCESS)) != 0)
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
        assert_eq!(parse_media_query("img sunset"), (MediaFilter::Image, "sunset", true));
        assert_eq!(parse_media_query("images"), (MediaFilter::Image, "", true));
        assert_eq!(parse_media_query("vid demo"), (MediaFilter::Video, "demo", true));
        assert_eq!(parse_media_query("audio intro"), (MediaFilter::Audio, "intro", true));
        assert_eq!(parse_media_query("media"), (MediaFilter::AllMedia, "", true));
        assert_eq!(parse_media_query("notes.md"), (MediaFilter::Any, "notes.md", false));
    }

    #[test]
    fn reads_png_gif_bmp_and_jpeg_dimensions() {
        // Minimal PNG header (1920x1080)
        let mut png = vec![0u8; 24];
        png[0..8].copy_from_slice(b"\x89PNG\r\n\x1A\n");
        png[12..16].copy_from_slice(b"IHDR");
        png[16..20].copy_from_slice(&1920u32.to_be_bytes());
        png[20..24].copy_from_slice(&1080u32.to_be_bytes());
        assert_eq!(parse_image_dimensions(&png), Some((1920, 1080)));

        // Minimal GIF89a header (640x480)
        let mut gif = vec![0u8; 10];
        gif[0..6].copy_from_slice(b"GIF89a");
        gif[6..8].copy_from_slice(&640u16.to_le_bytes());
        gif[8..10].copy_from_slice(&480u16.to_le_bytes());
        assert_eq!(parse_image_dimensions(&gif), Some((640, 480)));

        // Minimal JPEG SOI + SOF0 (2560x1440)
        let mut jpg = vec![0xFF, 0xD8, 0xFF, 0xC0, 0x00, 0x0B, 0x08];
        jpg.extend_from_slice(&1440u16.to_be_bytes());
        jpg.extend_from_slice(&2560u16.to_be_bytes());
        jpg.extend_from_slice(&[0x03, 0x01, 0x11, 0x00]);
        assert_eq!(parse_image_dimensions(&jpg), Some((2560, 1440)));
    }
}
