//! Lightweight UTF-8 / UTF-16 text input controller with clipboard paste and IME commit support.

use windows::Win32::Foundation::{HGLOBAL, HWND, LPARAM, WPARAM};
use windows::Win32::System::DataExchange::{CloseClipboard, GetClipboardData, OpenClipboard};
use windows::Win32::System::Memory::{GlobalLock, GlobalSize, GlobalUnlock};
use windows::Win32::UI::Input::Ime::{
    GCS_RESULTSTR, ImmGetCompositionStringW, ImmGetContext, ImmReleaseContext,
};

/// Standard Win32 `CF_UNICODETEXT` clipboard format ID (avoids extra `Win32_System_Ole` feature).
const CF_UNICODETEXT: u32 = 13;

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

/// Single-line UTF-8 text input state supporting `WM_CHAR` (including surrogate pairs),
/// `WM_IME_COMPOSITION` (`GCS_RESULTSTR`), word deletion, navigation, and clipboard paste.
#[derive(Debug, Default)]
pub struct TextInputState {
    text: String,
    /// Current caret position as a UTF-8 byte index on a valid char boundary.
    caret_byte: usize,
    /// Cached pending UTF-16 high surrogate from a split `WM_CHAR` sequence.
    pending_high_surrogate: Option<u16>,
}

impl TextInputState {
    pub fn new() -> Self {
        Self {
            text: String::with_capacity(64),
            caret_byte: 0,
            pending_high_surrogate: None,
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
    pub fn caret_chars(&self) -> usize {
        self.text[..self.caret_byte].chars().count()
    }

    /// Returns the caret offset in UTF-16 code units (matching DirectWrite text layout positions).
    #[inline]
    pub fn caret_utf16(&self) -> usize {
        self.text[..self.caret_byte].encode_utf16().count()
    }

    /// Replaces the buffer and places the caret at the end.
    pub fn set_text(&mut self, text: &str) -> bool {
        self.pending_high_surrogate = None;
        if self.text == text && self.caret_byte == self.text.len() {
            return false;
        }
        self.text.clear();
        self.insert_sanitized(text);
        true
    }

    pub fn clear(&mut self) -> bool {
        self.pending_high_surrogate = None;
        if self.text.is_empty() && self.caret_byte == 0 {
            return false;
        }
        self.text.clear();
        self.caret_byte = 0;
        true
    }

    /// Inserts a single printable character at the caret.
    pub fn insert_char(&mut self, ch: char) -> bool {
        if ch.is_control() {
            return false;
        }
        self.text.insert(self.caret_byte, ch);
        self.caret_byte += ch.len_utf8();
        true
    }

    /// Inserts a string at the caret, collapsing line breaks/tabs to spaces and skipping controls.
    pub fn insert_str(&mut self, s: &str) -> bool {
        self.insert_sanitized(s)
    }

    fn insert_sanitized(&mut self, s: &str) -> bool {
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
        if self.caret_byte == 0 {
            return false;
        }
        let prev = self.prev_char_boundary(self.caret_byte);
        self.text.drain(prev..self.caret_byte);
        self.caret_byte = prev;
        true
    }

    pub fn delete_forward(&mut self) -> bool {
        if self.caret_byte >= self.text.len() {
            return false;
        }
        let next = self.next_char_boundary(self.caret_byte);
        self.text.drain(self.caret_byte..next);
        true
    }

    pub fn delete_word_back(&mut self) -> bool {
        if self.caret_byte == 0 {
            return false;
        }
        let mut idx = self.caret_byte;
        while idx > 0 {
            let prev = self.prev_char_boundary(idx);
            let ch = self.text[prev..idx].chars().next().unwrap_or(' ');
            if !ch.is_whitespace() {
                break;
            }
            idx = prev;
        }
        while idx > 0 {
            let prev = self.prev_char_boundary(idx);
            let ch = self.text[prev..idx].chars().next().unwrap_or(' ');
            if ch.is_whitespace() {
                break;
            }
            idx = prev;
        }
        self.text.drain(idx..self.caret_byte);
        self.caret_byte = idx;
        true
    }

    pub fn move_left(&mut self) -> bool {
        if self.caret_byte == 0 {
            return false;
        }
        self.caret_byte = self.prev_char_boundary(self.caret_byte);
        true
    }

    pub fn move_right(&mut self) -> bool {
        if self.caret_byte >= self.text.len() {
            return false;
        }
        self.caret_byte = self.next_char_boundary(self.caret_byte);
        true
    }

    pub fn move_home(&mut self) -> bool {
        if self.caret_byte == 0 {
            return false;
        }
        self.caret_byte = 0;
        true
    }

    pub fn move_end(&mut self) -> bool {
        let len = self.text.len();
        if self.caret_byte == len {
            return false;
        }
        self.caret_byte = len;
        true
    }

    pub fn paste_from_clipboard(&mut self, hwnd: HWND) -> bool {
        let Some(clip) = read_clipboard_text(hwnd) else {
            return false;
        };
        self.insert_sanitized(&clip)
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

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn editing_and_navigation() {
        let mut s = TextInputState::new();
        assert!(s.insert_str("hello world"));
        assert_eq!(s.text(), "hello world");
        assert!(s.move_left());
        assert!(s.backspace());
        assert_eq!(s.text(), "hello word");
        assert!(s.move_end());
        assert!(s.delete_word_back());
        assert_eq!(s.text(), "hello ");
        assert!(s.move_home());
        assert!(s.delete_forward());
        assert_eq!(s.text(), "ello ");
        assert!(!s.handle_wm_char(WPARAM(0xD83D)));
        assert!(s.handle_wm_char(WPARAM(0xDE80)));
        assert_eq!(s.text(), "🚀ello ");
        assert_eq!(s.caret_chars(), 1);
        assert_eq!(s.caret_utf16(), 2);
    }
}
