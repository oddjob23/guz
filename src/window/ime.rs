//! Lightweight UTF-8 / UTF-16 text input controller with selection, word navigation,
//! undo/redo, clipboard copy/cut/paste, and IME commit support.

use windows::Win32::Foundation::{GlobalFree, HGLOBAL, HWND, LPARAM, WPARAM};
use windows::Win32::System::DataExchange::{
    CloseClipboard, EmptyClipboard, GetClipboardData, OpenClipboard, SetClipboardData,
};
use windows::Win32::System::Memory::{
    GMEM_MOVEABLE, GlobalAlloc, GlobalLock, GlobalSize, GlobalUnlock,
};
use windows::Win32::UI::Input::Ime::{
    GCS_RESULTSTR, ImmGetCompositionStringW, ImmGetContext, ImmReleaseContext,
};

/// Standard Win32 `CF_UNICODETEXT` clipboard format ID (avoids extra `Win32_System_Ole` feature).
const CF_UNICODETEXT: u32 = 13;
const MAX_UNDO_STEPS: usize = 32;

struct ClipboardGuard;

impl Drop for ClipboardGuard {
    fn drop(&mut self) {
        unsafe {
            let _ = CloseClipboard();
        }
    }
}

/// Reads Unicode text from the Windows clipboard without panicking on locked or non-text content.
pub fn read_clipboard_text(hwnd: HWND) -> Option<String> {
    unsafe {
        OpenClipboard(Some(hwnd)).ok()?;
        let _guard = ClipboardGuard;
        let handle = GetClipboardData(CF_UNICODETEXT).ok()?;
        let hglobal = HGLOBAL(handle.0);
        let ptr = GlobalLock(hglobal);
        if ptr.is_null() {
            return None;
        }

        let byte_len = GlobalSize(hglobal);
        let max_units = byte_len / std::mem::size_of::<u16>();
        let slice = std::slice::from_raw_parts(ptr.cast::<u16>(), max_units);
        let end = slice.iter().position(|&u| u == 0).unwrap_or(max_units);
        let text = String::from_utf16_lossy(&slice[..end]);

        let _ = GlobalUnlock(hglobal);
        Some(text)
    }
}

/// Writes Unicode text (`CF_UNICODETEXT`) to the Windows clipboard safely.
pub fn write_clipboard_text(hwnd: HWND, text: &str) -> bool {
    let mut utf16: Vec<u16> = text.encode_utf16().collect();
    utf16.push(0);
    let byte_len = utf16.len() * std::mem::size_of::<u16>();

    unsafe {
        if OpenClipboard(Some(hwnd)).is_err() {
            return false;
        }
        let _guard = ClipboardGuard;
        if EmptyClipboard().is_err() {
            return false;
        }
        let Ok(hmem) = GlobalAlloc(GMEM_MOVEABLE, byte_len) else {
            return false;
        };
        let ptr = GlobalLock(hmem);
        if ptr.is_null() {
            let _ = GlobalFree(Some(hmem));
            return false;
        }
        std::ptr::copy_nonoverlapping(utf16.as_ptr(), ptr.cast::<u16>(), utf16.len());
        let _ = GlobalUnlock(hmem);

        if SetClipboardData(CF_UNICODETEXT, Some(windows::Win32::Foundation::HANDLE(hmem.0)))
            .is_err()
        {
            let _ = GlobalFree(Some(hmem));
            return false;
        }
        true
    }
}

#[derive(Debug, Clone)]
struct EditSnapshot {
    text: String,
    caret: usize,
    anchor: usize,
}

/// Single-line UTF-8 text input state supporting selection, word navigation/deletion,
/// undo/redo, copy/cut/paste, `WM_CHAR` (including surrogate pairs), and IME commits.
#[derive(Debug, Default)]
pub struct TextInputState {
    text: String,
    /// Current caret position as a UTF-8 byte index on a valid char boundary.
    caret_byte: usize,
    /// Selection anchor as a UTF-8 byte index; equals `caret_byte` when no selection.
    anchor_byte: usize,
    /// Cached pending UTF-16 high surrogate from a split `WM_CHAR` sequence.
    pending_high_surrogate: Option<u16>,
    undo_stack: Vec<EditSnapshot>,
    redo_stack: Vec<EditSnapshot>,
}

impl TextInputState {
    pub fn new() -> Self {
        Self {
            text: String::with_capacity(64),
            caret_byte: 0,
            anchor_byte: 0,
            pending_high_surrogate: None,
            undo_stack: Vec::new(),
            redo_stack: Vec::new(),
        }
    }

    #[inline]
    pub fn text(&self) -> &str {
        &self.text
    }

    #[inline]
    pub fn is_empty(&self) -> bool {
        self.text.is_empty()
    }

    #[inline]
    pub fn caret_bytes(&self) -> usize {
        self.caret_byte
    }

    #[inline]
    pub fn anchor_bytes(&self) -> usize {
        self.anchor_byte
    }

    #[inline]
    pub fn has_selection(&self) -> bool {
        self.anchor_byte != self.caret_byte
    }

    #[inline]
    pub fn selection_range(&self) -> Option<(usize, usize)> {
        if self.anchor_byte == self.caret_byte {
            None
        } else if self.anchor_byte < self.caret_byte {
            Some((self.anchor_byte, self.caret_byte))
        } else {
            Some((self.caret_byte, self.anchor_byte))
        }
    }

    #[inline]
    pub fn selected_text(&self) -> Option<&str> {
        let (start, end) = self.selection_range()?;
        Some(&self.text[start..end])
    }

    #[inline]
    pub fn caret_chars(&self) -> usize {
        self.text[..self.caret_byte].chars().count()
    }

    /// Returns the caret offset in UTF-16 code units (matching DirectWrite text layout positions).
    #[inline]
    pub fn caret_utf16(&self) -> usize {
        self.text[..self.caret_byte].encode_utf16().count()
    }

    fn snapshot(&self) -> EditSnapshot {
        EditSnapshot {
            text: self.text.clone(),
            caret: self.caret_byte,
            anchor: self.anchor_byte,
        }
    }

    fn push_undo(&mut self) {
        let snap = self.snapshot();
        if self.undo_stack.len() >= MAX_UNDO_STEPS {
            self.undo_stack.remove(0);
        }
        self.undo_stack.push(snap);
        self.redo_stack.clear();
    }

    /// Replaces the buffer and places the caret at the end (no selection).
    pub fn set_text(&mut self, text: &str) -> bool {
        self.pending_high_surrogate = None;
        if self.text == text && self.caret_byte == self.text.len() && !self.has_selection() {
            return false;
        }
        self.undo_stack.clear();
        self.redo_stack.clear();
        self.text.clear();
        self.caret_byte = 0;
        self.anchor_byte = 0;
        self.insert_sanitized_raw(text);
        self.anchor_byte = self.caret_byte;
        true
    }

    pub fn clear(&mut self) -> bool {
        self.pending_high_surrogate = None;
        if self.text.is_empty() && self.caret_byte == 0 && self.anchor_byte == 0 {
            return false;
        }
        self.undo_stack.clear();
        self.redo_stack.clear();
        self.text.clear();
        self.caret_byte = 0;
        self.anchor_byte = 0;
        true
    }

    pub fn select_all(&mut self) -> bool {
        let len = self.text.len();
        if len == 0 || (self.anchor_byte == 0 && self.caret_byte == len) {
            return false;
        }
        self.anchor_byte = 0;
        self.caret_byte = len;
        true
    }

    fn delete_selection_raw(&mut self) -> bool {
        let Some((start, end)) = self.selection_range() else {
            return false;
        };
        self.text.drain(start..end);
        self.caret_byte = start;
        self.anchor_byte = start;
        true
    }

    /// Inserts a single printable character at the caret, replacing any active selection.
    pub fn insert_char(&mut self, ch: char) -> bool {
        if ch.is_control() {
            return false;
        }
        self.push_undo();
        self.delete_selection_raw();
        self.text.insert(self.caret_byte, ch);
        self.caret_byte += ch.len_utf8();
        self.anchor_byte = self.caret_byte;
        true
    }

    /// Inserts a string at the caret, collapsing line breaks/tabs to spaces and skipping controls.
    pub fn insert_str(&mut self, s: &str) -> bool {
        self.insert_sanitized(s)
    }

    fn insert_sanitized(&mut self, s: &str) -> bool {
        let has_printable = s
            .chars()
            .any(|ch| matches!(ch, '\r' | '\n' | '\t') || !ch.is_control());
        if !has_printable && !self.has_selection() {
            return false;
        }
        self.push_undo();
        let removed = self.delete_selection_raw();
        let inserted = self.insert_sanitized_raw(s);
        self.anchor_byte = self.caret_byte;
        if !removed && !inserted {
            self.undo_stack.pop();
            return false;
        }
        true
    }

    fn insert_sanitized_raw(&mut self, s: &str) -> bool {
        let mut inserted = false;
        let mut prev_was_space = false;
        for ch in s.chars() {
            if matches!(ch, '\r' | '\n' | '\t') {
                if !prev_was_space && !self.text.is_empty() {
                    self.text.insert(self.caret_byte, ' ');
                    self.caret_byte += 1;
                    inserted = true;
                    prev_was_space = true;
                }
                continue;
            }
            if ch.is_control() {
                continue;
            }
            prev_was_space = ch == ' ';
            self.text.insert(self.caret_byte, ch);
            self.caret_byte += ch.len_utf8();
            inserted = true;
        }
        inserted
    }

    /// Handles a `WM_CHAR` message, pairing UTF-16 surrogates transparently.
    pub fn handle_wm_char(&mut self, wparam: WPARAM) -> bool {
        let unit = (wparam.0 & 0xFFFF) as u16;
        if (0xD800..=0xDBFF).contains(&unit) {
            self.pending_high_surrogate = Some(unit);
            return false;
        }
        if (0xDC00..=0xDFFF).contains(&unit) {
            if let Some(high) = self.pending_high_surrogate.take() {
                if let Some(ch) = char::decode_utf16([high, unit]).next().and_then(Result::ok) {
                    return self.insert_char(ch);
                }
            }
            return false;
        }
        self.pending_high_surrogate = None;
        if unit < 0x20 || unit == 0x7F {
            return false;
        }
        char::from_u32(unit as u32)
            .map(|ch| self.insert_char(ch))
            .unwrap_or(false)
    }

    pub fn backspace(&mut self) -> bool {
        if self.has_selection() {
            self.push_undo();
            return self.delete_selection_raw();
        }
        if self.caret_byte == 0 {
            return false;
        }
        self.push_undo();
        let prev = self.prev_char_boundary(self.caret_byte);
        self.text.drain(prev..self.caret_byte);
        self.caret_byte = prev;
        self.anchor_byte = prev;
        true
    }

    pub fn delete_forward(&mut self) -> bool {
        if self.has_selection() {
            self.push_undo();
            return self.delete_selection_raw();
        }
        if self.caret_byte >= self.text.len() {
            return false;
        }
        self.push_undo();
        let next = self.next_char_boundary(self.caret_byte);
        self.text.drain(self.caret_byte..next);
        self.anchor_byte = self.caret_byte;
        true
    }

    pub fn delete_word_back(&mut self) -> bool {
        if self.has_selection() {
            self.push_undo();
            return self.delete_selection_raw();
        }
        if self.caret_byte == 0 {
            return false;
        }
        self.push_undo();
        let idx = self.word_left_boundary(self.caret_byte);
        self.text.drain(idx..self.caret_byte);
        self.caret_byte = idx;
        self.anchor_byte = idx;
        true
    }

    pub fn delete_word_forward(&mut self) -> bool {
        if self.has_selection() {
            self.push_undo();
            return self.delete_selection_raw();
        }
        if self.caret_byte >= self.text.len() {
            return false;
        }
        self.push_undo();
        let idx = self.word_right_boundary(self.caret_byte);
        self.text.drain(self.caret_byte..idx);
        self.anchor_byte = self.caret_byte;
        true
    }

    pub fn move_left(&mut self, extend: bool) -> bool {
        if !extend && self.has_selection() {
            let (start, _) = self.selection_range().unwrap();
            self.caret_byte = start;
            self.anchor_byte = start;
            return true;
        }
        if self.caret_byte == 0 {
            return false;
        }
        self.caret_byte = self.prev_char_boundary(self.caret_byte);
        if !extend {
            self.anchor_byte = self.caret_byte;
        }
        true
    }

    pub fn move_right(&mut self, extend: bool) -> bool {
        if !extend && self.has_selection() {
            let (_, end) = self.selection_range().unwrap();
            self.caret_byte = end;
            self.anchor_byte = end;
            return true;
        }
        if self.caret_byte >= self.text.len() {
            return false;
        }
        self.caret_byte = self.next_char_boundary(self.caret_byte);
        if !extend {
            self.anchor_byte = self.caret_byte;
        }
        true
    }

    pub fn move_word_left(&mut self, extend: bool) -> bool {
        let target = self.word_left_boundary(self.caret_byte);
        let changed = target != self.caret_byte || (!extend && self.has_selection());
        if !changed {
            return false;
        }
        self.caret_byte = target;
        if !extend {
            self.anchor_byte = target;
        }
        true
    }

    pub fn move_word_right(&mut self, extend: bool) -> bool {
        let target = self.word_right_boundary(self.caret_byte);
        let changed = target != self.caret_byte || (!extend && self.has_selection());
        if !changed {
            return false;
        }
        self.caret_byte = target;
        if !extend {
            self.anchor_byte = target;
        }
        true
    }

    pub fn move_home(&mut self, extend: bool) -> bool {
        let changed = self.caret_byte != 0 || (!extend && self.has_selection());
        if !changed {
            return false;
        }
        self.caret_byte = 0;
        if !extend {
            self.anchor_byte = 0;
        }
        true
    }

    pub fn move_end(&mut self, extend: bool) -> bool {
        let len = self.text.len();
        let changed = self.caret_byte != len || (!extend && self.has_selection());
        if !changed {
            return false;
        }
        self.caret_byte = len;
        if !extend {
            self.anchor_byte = len;
        }
        true
    }

    pub fn copy_selection_to_clipboard(&self, hwnd: HWND) -> bool {
        let Some(sel) = self.selected_text() else {
            return false;
        };
        write_clipboard_text(hwnd, sel)
    }

    pub fn cut_selection_to_clipboard(&mut self, hwnd: HWND) -> bool {
        let Some(sel) = self.selected_text() else {
            return false;
        };
        if !write_clipboard_text(hwnd, sel) {
            return false;
        }
        self.push_undo();
        self.delete_selection_raw()
    }

    pub fn paste_from_clipboard(&mut self, hwnd: HWND) -> bool {
        let Some(clip) = read_clipboard_text(hwnd) else {
            return false;
        };
        self.insert_sanitized(&clip)
    }

    pub fn undo(&mut self) -> bool {
        let Some(prev) = self.undo_stack.pop() else {
            return false;
        };
        let cur = self.snapshot();
        if self.redo_stack.len() >= MAX_UNDO_STEPS {
            self.redo_stack.remove(0);
        }
        self.redo_stack.push(cur);
        self.text = prev.text;
        self.caret_byte = prev.caret;
        self.anchor_byte = prev.anchor;
        true
    }

    pub fn redo(&mut self) -> bool {
        let Some(next) = self.redo_stack.pop() else {
            return false;
        };
        let cur = self.snapshot();
        if self.undo_stack.len() >= MAX_UNDO_STEPS {
            self.undo_stack.remove(0);
        }
        self.undo_stack.push(cur);
        self.text = next.text;
        self.caret_byte = next.caret;
        self.anchor_byte = next.anchor;
        true
    }

    /// Commits finalized IME text (`GCS_RESULTSTR`) on `WM_IME_COMPOSITION`.
    /// Uses a stack buffer for typical commits to avoid heap allocations.
    pub fn handle_ime_composition(&mut self, hwnd: HWND, lparam: LPARAM) -> bool {
        if (lparam.0 as u32 & GCS_RESULTSTR.0) == 0 {
            return false;
        }
        unsafe {
            let himc = ImmGetContext(hwnd);
            if himc.0.is_null() {
                return false;
            }
            let byte_len = ImmGetCompositionStringW(himc, GCS_RESULTSTR, None, 0);
            let changed = if byte_len > 0 {
                let unit_len = (byte_len as usize) / std::mem::size_of::<u16>();
                if unit_len <= 128 {
                    let mut stack_buf = [0u16; 128];
                    let written = ImmGetCompositionStringW(
                        himc,
                        GCS_RESULTSTR,
                        Some(stack_buf.as_mut_ptr().cast()),
                        (unit_len * std::mem::size_of::<u16>()) as u32,
                    );
                    if written > 0 {
                        let count = (written as usize) / 2;
                        let committed = String::from_utf16_lossy(&stack_buf[..count.min(128)]);
                        self.insert_sanitized(&committed)
                    } else {
                        false
                    }
                } else {
                    let mut heap_buf = vec![0u16; unit_len];
                    let written = ImmGetCompositionStringW(
                        himc,
                        GCS_RESULTSTR,
                        Some(heap_buf.as_mut_ptr().cast()),
                        (unit_len * std::mem::size_of::<u16>()) as u32,
                    );
                    if written > 0 {
                        let count = (written as usize) / 2;
                        let committed = String::from_utf16_lossy(&heap_buf[..count.min(unit_len)]);
                        self.insert_sanitized(&committed)
                    } else {
                        false
                    }
                }
            } else {
                false
            };
            let _ = ImmReleaseContext(hwnd, himc);
            changed
        }
    }

    fn word_left_boundary(&self, from: usize) -> usize {
        let mut idx = from;
        while idx > 0 {
            let prev = self.prev_char_boundary(idx);
            let ch = self.text[prev..idx].chars().next().unwrap_or(' ');
            if !is_word_sep(ch) {
                break;
            }
            idx = prev;
        }
        while idx > 0 {
            let prev = self.prev_char_boundary(idx);
            let ch = self.text[prev..idx].chars().next().unwrap_or(' ');
            if is_word_sep(ch) {
                break;
            }
            idx = prev;
        }
        idx
    }

    fn word_right_boundary(&self, from: usize) -> usize {
        let len = self.text.len();
        let mut idx = from;
        while idx < len {
            let next = self.next_char_boundary(idx);
            let ch = self.text[idx..next].chars().next().unwrap_or(' ');
            if is_word_sep(ch) {
                break;
            }
            idx = next;
        }
        while idx < len {
            let next = self.next_char_boundary(idx);
            let ch = self.text[idx..next].chars().next().unwrap_or(' ');
            if !is_word_sep(ch) {
                break;
            }
            idx = next;
        }
        idx
    }

    #[inline]
    fn prev_char_boundary(&self, idx: usize) -> usize {
        let mut p = idx.saturating_sub(1);
        while p > 0 && !self.text.is_char_boundary(p) {
            p -= 1;
        }
        p
    }

    #[inline]
    fn next_char_boundary(&self, idx: usize) -> usize {
        let mut n = (idx + 1).min(self.text.len());
        while n < self.text.len() && !self.text.is_char_boundary(n) {
            n += 1;
        }
        n
    }
}

#[inline]
fn is_word_sep(ch: char) -> bool {
    ch.is_whitespace() || matches!(ch, '/' | '\\' | '-' | '_' | '.' | ':' | ',' | ';')
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn editing_and_navigation() {
        let mut s = TextInputState::new();
        assert!(s.insert_str("hello world"));
        assert_eq!(s.text(), "hello world");
        assert!(s.move_left(false));
        assert!(s.backspace());
        assert_eq!(s.text(), "hello word");
        assert!(s.move_end(false));
        assert!(s.delete_word_back());
        assert_eq!(s.text(), "hello ");
        assert!(s.move_home(false));
        assert!(s.delete_forward());
        assert_eq!(s.text(), "ello ");
        assert!(!s.handle_wm_char(WPARAM(0xD83D)));
        assert!(s.handle_wm_char(WPARAM(0xDE80)));
        assert_eq!(s.text(), "🚀ello ");
        assert_eq!(s.caret_chars(), 1);
        assert_eq!(s.caret_utf16(), 2);
    }

    #[test]
    fn select_all_and_replace() {
        let mut s = TextInputState::new();
        s.insert_str("brave browser");
        assert!(s.select_all());
        assert_eq!(s.selected_text(), Some("brave browser"));
        assert!(!s.select_all()); // already fully selected
        assert!(s.insert_char('x'));
        assert_eq!(s.text(), "x");
        assert!(!s.has_selection());
    }

    #[test]
    fn shift_and_word_selection_and_collapse() {
        let mut s = TextInputState::new();
        s.insert_str("hello rust world");
        assert!(s.move_word_left(true));
        assert_eq!(s.selected_text(), Some("world"));
        assert!(s.move_word_left(true));
        assert_eq!(s.selected_text(), Some("rust world"));
        // Collapse left lands at selection start
        assert!(s.move_left(false));
        assert!(!s.has_selection());
        assert_eq!(s.caret_bytes(), 6);
        assert!(s.move_word_right(true));
        assert_eq!(s.selected_text(), Some("rust "));
        // Collapse right lands at selection end
        assert!(s.move_right(false));
        assert_eq!(s.caret_bytes(), 11);
        assert!(s.move_home(true));
        assert_eq!(s.selected_text(), Some("hello rust "));
        assert!(s.move_end(false));
        assert_eq!(s.caret_bytes(), s.text().len());
    }

    #[test]
    fn delete_word_forward_and_undo_redo() {
        let mut s = TextInputState::new();
        s.insert_str("one two three");
        s.move_home(false);
        assert!(s.delete_word_forward());
        assert_eq!(s.text(), "two three");
        assert!(s.undo());
        assert_eq!(s.text(), "one two three");
        assert!(s.redo());
        assert_eq!(s.text(), "two three");
        assert!(s.select_all());
        assert!(s.backspace());
        assert_eq!(s.text(), "");
        assert!(s.undo());
        assert_eq!(s.text(), "two three");
        assert_eq!(s.selected_text(), Some("two three"));
    }
}
