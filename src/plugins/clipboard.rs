//! Privacy-first clipboard history ring buffer (max 64 items).
//!
//! Respects Windows Clipboard History privacy markers so password managers
//! (1Password, Bitwarden, KeePass) are automatically skipped.

use crate::core::{
    ActionItem, ActionKind, BuiltinIcon, Category, ExecOutcome, IconRef, InlineControl,
    LauncherPlugin, QueryCtx, ResultItem,
};
use std::collections::VecDeque;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Mutex, OnceLock};
use std::time::SystemTime;
use windows::Win32::Foundation::{HGLOBAL, HWND};
use windows::Win32::System::DataExchange::{
    CloseClipboard, GetClipboardData, IsClipboardFormatAvailable, OpenClipboard,
    RegisterClipboardFormatW,
};
use windows::Win32::System::Memory::{GlobalLock, GlobalSize, GlobalUnlock};
use windows::core::w;

const MAX_ITEMS: usize = 64;
const MAX_TEXT_BYTES: usize = 64 * 1024;
/// Standard Win32 `CF_UNICODETEXT` clipboard format ID (avoids pulling `Win32_System_Ole`).
const CF_UNICODETEXT_ID: u32 = 13;

#[derive(Debug, Clone)]
enum ClipKind {
    Color {
        rgba: [u8; 4],
        hex: String,
        rgb: String,
        hsl: String,
    },
    Url,
    Code,
    Text,
}

#[derive(Debug, Clone)]
struct ClipEntry {
    id: u64,
    text: String,
    preview: String,
    kind: ClipKind,
    pinned: bool,
    captured_at: SystemTime,
}

struct ClipboardGuard;

impl Drop for ClipboardGuard {
    fn drop(&mut self) {
        unsafe {
            let _ = CloseClipboard();
        }
    }
}

pub struct ClipboardPlugin {
    entries: Mutex<VecDeque<ClipEntry>>,
    next_id: AtomicU64,
}

impl ClipboardPlugin {
    pub fn new() -> Self {
        Self {
            entries: Mutex::new(VecDeque::with_capacity(MAX_ITEMS)),
            next_id: AtomicU64::new(1),
        }
    }

    pub fn item_count(&self) -> usize {
        self.entries.lock().map(|e| e.len()).unwrap_or(0)
    }

    /// Purges all captured clipboard history entries from memory (e.g. when toggled OFF).
    pub fn clear(&self) {
        if let Ok(mut entries) = self.entries.lock() {
            entries.clear();
        }
    }

    /// Capture clipboard updates when `WM_CLIPBOARDUPDATE` arrives.
    ///
    /// Automatically ignores entries tagged with
    /// `ExcludeClipboardContentFromMonitorProcessing` or
    /// `CanIncludeInClipboardHistory == 0`.
    pub fn on_clipboard_changed(&self, hwnd: HWND) {
        let Some(text) = read_clipboard_text_if_allowed(hwnd) else {
            return;
        };
        self.push_text(text);
    }

    /// Insert text directly into the ring buffer (also used by unit tests).
    pub fn push_text(&self, text: String) {
        if text.trim().is_empty() || text.len() > MAX_TEXT_BYTES {
            return;
        }
        let Ok(mut entries) = self.entries.lock() else {
            return;
        };

        // Deduplicate while preserving pinned state.
        if let Some(pos) = entries.iter().position(|e| e.text == text) {
            if let Some(mut existing) = entries.remove(pos) {
                existing.captured_at = SystemTime::now();
                entries.push_front(existing);
            }
            return;
        }

        let id = self.next_id.fetch_add(1, Ordering::Relaxed);
        let kind = classify_text(&text);
        let preview = make_preview(&text);
        entries.push_front(ClipEntry {
            id,
            text,
            preview,
            kind,
            pinned: false,
            captured_at: SystemTime::now(),
        });

        // Evict oldest unpinned entry first so pinned items survive.
        while entries.len() > MAX_ITEMS {
            if let Some(idx) = entries.iter().rposition(|e| !e.pinned) {
                entries.remove(idx);
            } else {
                entries.pop_back();
            }
        }
    }
}

impl Default for ClipboardPlugin {
    fn default() -> Self {
        Self::new()
    }
}

impl LauncherPlugin for ClipboardPlugin {
    fn id(&self) -> &'static str {
        "clipboard"
    }

    fn name(&self) -> &'static str {
        "Clipboard History"
    }

    fn description(&self) -> &'static str {
        "64-item history with password-manager exclusion, colors, links, and code"
    }

    fn category(&self) -> Category {
        Category::Clipboard
    }

    fn prefix(&self) -> &'static str {
        "cb"
    }

    fn status_badge(&self) -> Option<String> {
        let count = self.item_count();
        (count > 0).then(|| format!("{count} items"))
    }

    fn query(&self, ctx: &QueryCtx<'_>, out: &mut Vec<ResultItem>) {
        let stripped = strip_clipboard_prefix(ctx.trimmed);
        let q = stripped.to_ascii_lowercase();
        let is_explicit_clip = ctx.active_category == Category::Clipboard
            || is_clipboard_prefix(ctx.trimmed);
        if q.is_empty() && !is_explicit_clip {
            return;
        }
        let Ok(entries) = self.entries.lock() else {
            return;
        };

        if entries.is_empty() && is_explicit_clip {
            out.push(ResultItem {
                id: "cb:empty".to_string(),
                plugin_id: self.id(),
                category: Category::Clipboard,
                title: "Clipboard history is empty".to_string(),
                subtitle: "Copy text, links, code, or #hex colors · Password managers are skipped"
                    .to_string(),
                score: 100,
                icon: IconRef::Builtin(BuiltinIcon::Clipboard),
                shortcut_hint: None,
                badge: Some("Private".to_string()),
                inline_control: None,
                preview_meta: Vec::new(),
                actions: Vec::new(),
            });
            return;
        }

        // Pinned items first, then most recent.
        let mut sorted: Vec<&ClipEntry> = entries.iter().collect();
        sorted.sort_by(|a, b| {
            b.pinned
                .cmp(&a.pinned)
                .then_with(|| b.captured_at.cmp(&a.captured_at))
        });

        let limit = if ctx.active_category == Category::Clipboard {
            MAX_ITEMS
        } else {
            ctx.max_results.max(8)
        };

        let mut emitted = 0usize;
        for (idx, entry) in sorted.into_iter().enumerate() {
            if !q.is_empty() && !contains_ascii_icase(&entry.text, &q) {
                continue;
            }
            if emitted >= limit {
                break;
            }
            emitted += 1;

            let captured_label = format_relative_age(entry.captured_at);
            let (icon, badge_label, kind_short, inline_control) = match &entry.kind {
                ClipKind::Color {
                    rgba,
                    hex,
                    rgb,
                    hsl,
                } => (
                    IconRef::Color(*rgba),
                    if entry.pinned { "Pinned" } else { "Color" },
                    "Hex color",
                    Some(InlineControl::ColorSwatch {
                        rgba: *rgba,
                        hex: hex.clone(),
                        rgb: rgb.clone(),
                        hsl: hsl.clone(),
                        source: format!("Clipboard · {captured_label}"),
                    }),
                ),
                ClipKind::Url => (
                    IconRef::Builtin(BuiltinIcon::Link),
                    if entry.pinned { "Pinned" } else { "URL" },
                    "URL",
                    Some(InlineControl::ClipboardPreview {
                        kind_label: "URL".to_string(),
                        captured_label: captured_label.clone(),
                        snippet_lines: wrap_preview_lines(&entry.text, 44, 8),
                    }),
                ),
                ClipKind::Code => {
                    let snippet_lines: Vec<String> = entry
                        .text
                        .lines()
                        .take(10)
                        .map(|l| truncate_chars(l, 120))
                        .collect();
                    (
                        IconRef::Builtin(BuiltinIcon::Terminal),
                        if entry.pinned { "Pinned" } else { "Code" },
                        "Code snippet",
                        Some(InlineControl::ClipboardPreview {
                            kind_label: "Code".to_string(),
                            captured_label: captured_label.clone(),
                            snippet_lines,
                        }),
                    )
                }
                ClipKind::Text => {
                    let inline = Some(InlineControl::ClipboardPreview {
                        kind_label: if entry.pinned {
                            "Pinned".to_string()
                        } else {
                            "Text".to_string()
                        },
                        captured_label: captured_label.clone(),
                        snippet_lines: wrap_preview_lines(&entry.text, 44, 10),
                    });
                    (
                        IconRef::Builtin(if entry.pinned {
                            BuiltinIcon::Pin
                        } else {
                            BuiltinIcon::Clipboard
                        }),
                        if entry.pinned { "Pinned" } else { "Text" },
                        "Text",
                        inline,
                    )
                }
            };

            let mut actions = vec![
                ActionItem {
                    label: "Copy to Clipboard",
                    shortcut: "↵",
                    kind: ActionKind::Primary,
                    badge: None,
                    icon: BuiltinIcon::Clipboard,
                },
                ActionItem {
                    label: if entry.pinned { "Unpin" } else { "Pin" },
                    shortcut: "Ctrl+P",
                    kind: ActionKind::Pin,
                    badge: None,
                    icon: BuiltinIcon::Pin,
                },
                ActionItem {
                    label: "Remove",
                    shortcut: "Del",
                    kind: ActionKind::Remove,
                    badge: None,
                    icon: BuiltinIcon::Trash,
                },
            ];
            if matches!(entry.kind, ClipKind::Url) {
                actions.insert(
                    1,
                    ActionItem {
                        label: "Open URL",
                        shortcut: "Shift+↵",
                        kind: ActionKind::Secondary,
                        badge: None,
                        icon: BuiltinIcon::Link,
                    },
                );
            }

            let base_score = if entry.pinned { 880 } else { 760 };
            let score = base_score - (idx as i32).min(64);
            let lines = entry.text.lines().count();
            let subtitle = format!("{captured_label} · {kind_short}");

            out.push(ResultItem {
                id: format!("cb:{}", entry.id),
                plugin_id: self.id(),
                category: Category::Clipboard,
                title: entry.preview.clone(),
                subtitle,
                score,
                icon,
                shortcut_hint: Some("↵ Copy"),
                badge: Some(badge_label.to_string()),
                inline_control,
                preview_meta: vec![
                    ("Length", format!("{} chars", entry.text.chars().count())),
                    ("Lines", lines.to_string()),
                ],
                actions,
            });
        }
    }

    fn execute(&self, item_id: &str, action: ActionKind) -> ExecOutcome {
        let Some(id_str) = item_id.strip_prefix("cb:") else {
            return ExecOutcome::KeepOpen { toast: None };
        };
        let Ok(id) = id_str.parse::<u64>() else {
            return ExecOutcome::KeepOpen { toast: None };
        };

        let Ok(mut entries) = self.entries.lock() else {
            return ExecOutcome::KeepOpen { toast: None };
        };

        match action {
            ActionKind::Pin => {
                if let Some(entry) = entries.iter_mut().find(|e| e.id == id) {
                    entry.pinned = !entry.pinned;
                    let msg = if entry.pinned {
                        "Pinned clipboard item"
                    } else {
                        "Unpinned clipboard item"
                    };
                    return ExecOutcome::KeepOpen {
                        toast: Some(msg.to_string()),
                    };
                }
                ExecOutcome::KeepOpen { toast: None }
            }
            ActionKind::Remove => {
                entries.retain(|e| e.id != id);
                ExecOutcome::KeepOpen {
                    toast: Some("Removed from clipboard history".to_string()),
                }
            }
            ActionKind::Secondary => {
                if let Some(entry) = entries.iter().find(|e| e.id == id)
                    && matches!(entry.kind, ClipKind::Url)
                {
                    return ExecOutcome::Launch {
                        target: entry.text.clone(),
                        args: None,
                        working_dir: None,
                        elevated: false,
                        aumid: None,
                    };
                }
                if let Some(entry) = entries.iter().find(|e| e.id == id) {
                    ExecOutcome::CopyToClipboard(entry.text.clone())
                } else {
                    ExecOutcome::KeepOpen { toast: None }
                }
            }
            _ => {
                if let Some(entry) = entries.iter().find(|e| e.id == id) {
                    ExecOutcome::CopyToClipboard(entry.text.clone())
                } else {
                    ExecOutcome::KeepOpen { toast: None }
                }
            }
        }
    }
}

fn format_relative_age(ts: SystemTime) -> String {
    let secs = SystemTime::now()
        .duration_since(ts)
        .map(|d| d.as_secs())
        .unwrap_or(0);
    if secs < 45 {
        "Just now".to_string()
    } else if secs < 3600 {
        format!("{}m ago", (secs / 60).max(1))
    } else if secs < 86_400 {
        format!("{}h ago", secs / 3600)
    } else {
        format!("{}d ago", secs / 86_400)
    }
}

fn privacy_formats() -> (u32, u32, u32, u32) {
    static FORMATS: OnceLock<(u32, u32, u32, u32)> = OnceLock::new();
    *FORMATS.get_or_init(|| unsafe {
        let exclude = RegisterClipboardFormatW(w!("ExcludeClipboardContentFromMonitorProcessing"));
        let can_include = RegisterClipboardFormatW(w!("CanIncludeInClipboardHistory"));
        let viewer_ignore = RegisterClipboardFormatW(w!("Clipboard Viewer Ignore"));
        let can_upload = RegisterClipboardFormatW(w!("CanUploadToCloudClipboard"));
        (exclude, can_include, viewer_ignore, can_upload)
    })
}

fn contains_ascii_icase(haystack: &str, needle_lower: &str) -> bool {
    let n = needle_lower.as_bytes();
    if n.is_empty() {
        return true;
    }
    let h = haystack.as_bytes();
    h.windows(n.len())
        .any(|w| w.eq_ignore_ascii_case(n))
}

fn clipboard_u32_flag_is_zero(fmt: u32) -> bool {
    if fmt == 0 || unsafe { IsClipboardFormatAvailable(fmt) }.is_err() {
        return false;
    }
    let Ok(handle) = (unsafe { GetClipboardData(fmt) }) else {
        return false;
    };
    let hglobal = HGLOBAL(handle.0);
    let ptr = unsafe { GlobalLock(hglobal) };
    if ptr.is_null() {
        return false;
    }
    let size = unsafe { GlobalSize(hglobal) };
    let flag = if size >= 4 {
        let bytes = unsafe { std::slice::from_raw_parts(ptr.cast::<u8>(), 4) };
        u32::from_le_bytes([bytes[0], bytes[1], bytes[2], bytes[3]])
    } else if size >= 1 {
        unsafe { *ptr.cast::<u8>() as u32 }
    } else {
        1
    };
    unsafe {
        let _ = GlobalUnlock(hglobal);
    }
    flag == 0
}

fn read_clipboard_text_if_allowed(hwnd: HWND) -> Option<String> {
    let (fmt_exclude, fmt_can_include, fmt_viewer_ignore, fmt_can_upload) = privacy_formats();

    unsafe {
        if OpenClipboard(Some(hwnd)).is_err() {
            // Fall back to NULL owner if the target HWND is busy or null.
            if OpenClipboard(None).is_err() {
                return None;
            }
        }
        let _guard = ClipboardGuard;

        // Password managers set `ExcludeClipboardContentFromMonitorProcessing` or `Clipboard Viewer Ignore` (KeePass).
        if (fmt_exclude != 0 && IsClipboardFormatAvailable(fmt_exclude).is_ok())
            || (fmt_viewer_ignore != 0 && IsClipboardFormatAvailable(fmt_viewer_ignore).is_ok())
        {
            return None;
        }

        // Windows 10/11 apps set `CanIncludeInClipboardHistory = 0` or `CanUploadToCloudClipboard = 0`.
        if clipboard_u32_flag_is_zero(fmt_can_include) || clipboard_u32_flag_is_zero(fmt_can_upload) {
            return None;
        }

        if IsClipboardFormatAvailable(CF_UNICODETEXT_ID).is_err() {
            return None;
        }

        let handle = GetClipboardData(CF_UNICODETEXT_ID).ok()?;
        let hglobal = HGLOBAL(handle.0);
        let ptr = GlobalLock(hglobal);
        if ptr.is_null() {
            return None;
        }

        let byte_size = GlobalSize(hglobal);
        let total_u16 = byte_size / 2;
        if total_u16 == 0 {
            let _ = GlobalUnlock(hglobal);
            return None;
        }
        let slice = std::slice::from_raw_parts(ptr.cast::<u16>(), total_u16);
        let len = slice.iter().position(|&c| c == 0).unwrap_or(slice.len());
        if len > MAX_TEXT_BYTES {
            let _ = GlobalUnlock(hglobal);
            return None;
        }
        let text = String::from_utf16_lossy(&slice[..len]);
        let _ = GlobalUnlock(hglobal);
        Some(text)
    }
}

fn classify_text(text: &str) -> ClipKind {
    let trimmed = text.trim();
    if let Some((rgba, hex, rgb, hsl)) = parse_hex_color_local(trimmed) {
        return ClipKind::Color {
            rgba,
            hex,
            rgb,
            hsl,
        };
    }
    if !trimmed.contains(char::is_whitespace)
        && (trimmed.starts_with("https://")
            || trimmed.starts_with("http://")
            || trimmed.starts_with("ftp://"))
    {
        return ClipKind::Url;
    }
    let looks_code = [
        "fn ", "pub ", "const ", "let ", "import ", "class ", "def ", "return ", "=>", "::",
        "SELECT ", "FROM ", "</div>", "function ",
    ]
    .iter()
    .any(|kw| trimmed.contains(kw))
        || (trimmed.contains('{') && trimmed.contains('}'));
    if looks_code {
        return ClipKind::Code;
    }
    ClipKind::Text
}

/// Self-contained hex parser so `plugin-clipboard` compiles cleanly without `plugin-calc`.
fn parse_hex_color_local(input: &str) -> Option<([u8; 4], String, String, String)> {
    let hex = input.strip_prefix('#')?;
    if !hex.bytes().all(|b| b.is_ascii_hexdigit()) {
        return None;
    }
    let (r, g, b, a) = match hex.len() {
        3 => (
            u8::from_str_radix(&hex[0..1], 16).ok()? * 17,
            u8::from_str_radix(&hex[1..2], 16).ok()? * 17,
            u8::from_str_radix(&hex[2..3], 16).ok()? * 17,
            255,
        ),
        6 => (
            u8::from_str_radix(&hex[0..2], 16).ok()?,
            u8::from_str_radix(&hex[2..4], 16).ok()?,
            u8::from_str_radix(&hex[4..6], 16).ok()?,
            255,
        ),
        8 => (
            u8::from_str_radix(&hex[0..2], 16).ok()?,
            u8::from_str_radix(&hex[2..4], 16).ok()?,
            u8::from_str_radix(&hex[4..6], 16).ok()?,
            u8::from_str_radix(&hex[6..8], 16).ok()?,
        ),
        _ => return None,
    };

    let rf = r as f64 / 255.0;
    let gf = g as f64 / 255.0;
    let bf = b as f64 / 255.0;
    let max = rf.max(gf).max(bf);
    let min = rf.min(gf).min(bf);
    let delta = max - min;
    let l = (max + min) * 0.5;
    let (h, s) = if delta < 1e-9 {
        (0.0, 0.0)
    } else {
        let s = delta / (1.0 - (2.0 * l - 1.0).abs());
        let mut h = if (max - rf).abs() < 1e-9 {
            60.0 * (((gf - bf) / delta).rem_euclid(6.0))
        } else if (max - gf).abs() < 1e-9 {
            60.0 * (((bf - rf) / delta) + 2.0)
        } else {
            60.0 * (((rf - gf) / delta) + 4.0)
        };
        if h >= 359.5 {
            h = 0.0;
        }
        (h, s)
    };
    let hex_out = if a == 255 {
        format!("#{r:02X}{g:02X}{b:02X}")
    } else {
        format!("#{r:02X}{g:02X}{b:02X}{a:02X}")
    };
    let rgb = format!("RGB {r}, {g}, {b}");
    let hsl = format!(
        "HSL {}°, {}%, {}%",
        h.round() as u16,
        (s * 100.0).round() as u8,
        (l * 100.0).round() as u8
    );
    Some(([r, g, b, a], hex_out, rgb, hsl))
}

fn make_preview(text: &str) -> String {
    let first_line = text
        .lines()
        .map(str::trim)
        .find(|l| !l.is_empty())
        .unwrap_or("");
    truncate_chars(first_line, 72)
}

fn is_clipboard_prefix(trimmed: &str) -> bool {
    let lower = trimmed.to_ascii_lowercase();
    matches!(lower.as_str(), "clipboard" | "clip" | "cb")
        || lower.starts_with("clipboard ")
        || lower.starts_with("clip ")
        || lower.starts_with("cb ")
}

fn strip_clipboard_prefix(trimmed: &str) -> &str {
    let lower = trimmed.to_ascii_lowercase();
    for prefix in ["clipboard ", "clip ", "cb "] {
        if lower.starts_with(prefix) {
            return trimmed[prefix.len()..].trim();
        }
    }
    if matches!(lower.as_str(), "clipboard" | "clip" | "cb") {
        return "";
    }
    trimmed
}

fn wrap_preview_lines(text: &str, max_width: usize, max_lines: usize) -> Vec<String> {
    let mut lines = Vec::new();
    for raw in text.lines() {
        if lines.len() >= max_lines {
            break;
        }
        let mut cur = raw;
        if cur.is_empty() {
            lines.push(String::new());
            continue;
        }
        while !cur.is_empty() && lines.len() < max_lines {
            let mut count = 0usize;
            let mut split_idx = cur.len();
            for (bi, _) in cur.char_indices() {
                if count == max_width {
                    split_idx = bi;
                    break;
                }
                count += 1;
            }
            lines.push(cur[..split_idx].to_string());
            cur = &cur[split_idx..];
        }
    }
    lines
}

fn truncate_chars(s: &str, max_chars: usize) -> String {
    let mut chars = s.chars();
    let head: String = chars.by_ref().take(max_chars).collect();
    if chars.next().is_some() {
        format!("{head}…")
    } else {
        head
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn ring_buffer_evicts_oldest_unpinned_first() {
        let cb = ClipboardPlugin::new();
        cb.push_text("pinned-item".to_string());
        let _ = cb.execute("cb:1", ActionKind::Pin);
        for i in 2..=70 {
            cb.push_text(format!("item-{i}"));
        }
        let entries = cb.entries.lock().unwrap();
        assert_eq!(entries.len(), MAX_ITEMS);
        assert!(entries.iter().any(|e| e.text == "pinned-item" && e.pinned));
    }

    #[test]
    fn classifies_color_url_code_and_text() {
        assert!(matches!(classify_text("#3B82F6"), ClipKind::Color { .. }));
        assert!(matches!(
            classify_text("https://example.com/a"),
            ClipKind::Url
        ));
        assert!(matches!(
            classify_text("fn main() { println!(\"hi\"); }"),
            ClipKind::Code
        ));
        assert!(matches!(classify_text("hello world"), ClipKind::Text));
    }

    #[test]
    fn clipboard_prefix_lists_all_and_filters() {
        let cb = ClipboardPlugin::new();
        cb.push_text("hello world".to_string());
        cb.push_text("cargo build --release".to_string());
        let empty_idx = crate::core::IndexSnapshot::default();
        let mut out = Vec::new();
        cb.query(
            &QueryCtx {
                raw_query: "clipboard",
                trimmed: "clipboard",
                active_category: Category::Clipboard,
                index: &empty_idx,
                max_results: 10,
            },
            &mut out,
        );
        assert_eq!(out.len(), 2);
        assert!(out.iter().all(|r| r.inline_control.is_some()));

        out.clear();
        cb.query(
            &QueryCtx {
                raw_query: "clipboard cargo",
                trimmed: "clipboard cargo",
                active_category: Category::Clipboard,
                index: &empty_idx,
                max_results: 10,
            },
            &mut out,
        );
        assert_eq!(out.len(), 1);
        assert!(out[0].title.contains("cargo"));
    }
}
