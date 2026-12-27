//! Lightweight bounded file search across Documents, Downloads, and Desktop.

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

const MAX_INDEXED_FILES: usize = 5_000;
const MAX_DEPTH: usize = 6;
const MAX_PREVIEW_BYTES: u64 = 512 * 1024;
const MAX_PREVIEW_LINES: usize = 12;
const RESCAN_COOLDOWN: Duration = Duration::from_secs(60);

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
    roots: Vec<PathBuf>,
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
            roots: root_paths,
            index: Arc::new(RwLock::new(FileIndex::default())),
            scanning: Arc::new(AtomicBool::new(false)),
            notify_hwnd: Arc::new(AtomicIsize::new(notify_hwnd_raw)),
        }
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
        let entries = scan_roots(&self.roots);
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

        let roots = self.roots.clone();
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
        "File Search"
    }

    fn description(&self) -> &'static str {
        "Bounded search across Documents, Downloads, and Desktop with text preview"
    }

    fn category(&self) -> Category {
        Category::Files
    }

    fn query(&self, ctx: &QueryCtx<'_>, out: &mut Vec<ResultItem>) {
        let trimmed = ctx.trimmed;
        let explicit_prefix = trimmed.strip_prefix("f ").map(str::trim);
        let effective = explicit_prefix.unwrap_or(trimmed);

        if ctx.active_category == Category::All && explicit_prefix.is_none() && effective.len() < 2
        {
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
            let score = if q.is_empty() {
                350
            } else if entry.name_lower == q {
                720
            } else if entry.name_lower.starts_with(&q) {
                640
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
            let file_type = if entry.ext.is_empty() {
                "File".to_string()
            } else {
                format!("{} file", entry.ext.to_ascii_uppercase())
            };

            // Read preview snippet only for the top 3 matching text files to keep query latency tiny.
            let inline_control = if idx < 3 {
                read_text_preview(entry, &file_type, &size_label, &modified_label)
            } else {
                None
            };

            out.push(ResultItem {
                id: format!("file:{}", entry.path),
                plugin_id: self.id(),
                category: Category::Files,
                title: entry.name.clone(),
                subtitle: format!("{} · {size_label}", entry.parent),
                score,
                icon: IconRef::ShellPath(entry.path.clone()),
                shortcut_hint: Some("↵ Open"),
                badge: (!entry.ext.is_empty()).then(|| entry.ext.to_ascii_uppercase()),
                inline_control,
                preview_meta: vec![
                    ("Size", size_label),
                    ("Modified", modified_label),
                    ("Folder", entry.parent.clone()),
                ],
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
                out.push(FileEntry {
                    name,
                    name_lower,
                    path: path.to_string_lossy().into_owned(),
                    parent: parent.clone(),
                    ext,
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
