//! Frozen shared contracts for Guz subsystems.
//!
//! Keep this module lean, allocation-conscious, and free of heavy dependencies so
//! window, renderer, indexer, and plugin crates/modules compile in parallel.

#![allow(dead_code)]

use std::sync::Arc;
use std::time::SystemTime;

/// Top-level result category / filter pill.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum Category {
    All,
    Apps,
    Files,
    Calc,
    Monitor,
    System,
    Clipboard,
}

impl Category {
    pub const PILLS: [Category; 7] = [
        Category::All,
        Category::Apps,
        Category::Files,
        Category::Calc,
        Category::Monitor,
        Category::Clipboard,
        Category::System,
    ];

    pub fn label(self) -> &'static str {
        match self {
            Category::All => "All",
            Category::Apps => "Apps",
            Category::Files => "Files",
            Category::Calc => "Calc",
            Category::Monitor => "Monitor",
            Category::System => "System",
            Category::Clipboard => "Clip",
        }
    }
}

/// Lightweight icon handle resolved by the renderer's atlas or vector fallback.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum IconRef {
    /// Icon extracted from Shell / disk cache keyed by canonical app or file path.
    ShellPath(String),
    /// Built-in crisp Direct2D geometric glyph.
    Builtin(BuiltinIcon),
    /// Solid color swatch (ARGB or RGBA 8-bit).
    Color([u8; 4]),
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum BuiltinIcon {
    App,
    File,
    Folder,
    Calc,
    Monitor,
    Audio,
    Settings,
    Clipboard,
    Power,
    Terminal,
    Window,
    Link,
    Pin,
    Shield,
    Warning,
    Trash,
    Keyboard,
    Globe,
}

/// Optional rich inline control rendered in the row or right-hand preview pane.
#[derive(Debug, Clone)]
pub enum InlineControl {
    CalcHero {
        expression: String,
        value: String,
        badge: Option<String>,
        secondary: Option<String>,
    },
    Slider {
        min: i32,
        max: i32,
        value: i32,
        step: i32,
        unit: &'static str,
    },
    Segmented {
        options: Vec<String>,
        active_index: usize,
    },
    ColorSwatch {
        rgba: [u8; 4],
        hex: String,
        rgb: String,
        hsl: String,
        source: String,
    },
    FilePreview {
        title: String,
        file_type: String,
        size_label: String,
        modified_label: String,
        snippet_lines: Vec<String>,
    },
    LayoutGrid {
        layouts: Vec<LayoutOption>,
        active_index: usize,
    },
    ShortcutHint {
        keys: String,
        alternate: Option<String>,
        description: String,
    },
    ClipboardPreview {
        kind_label: String,
        captured_label: String,
        snippet_lines: Vec<String>,
    },
}

#[derive(Debug, Clone)]
pub struct LayoutOption {
    pub id: &'static str,
    pub label: &'static str,
    /// Normalized `(x, y, w, h)` panes inside `0.0..=1.0`.
    pub panes: &'static [(f32, f32, f32, f32)],
}

/// Keyboard / mouse action routed to a plugin or launcher.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ActionKind {
    Primary,
    Secondary,
    Tertiary,
    Adjust(i32),
    SelectOption(usize),
    Reveal,
    CopyPath,
    RunElevated,
    KillProcess,
    RestartProcess,
    Pin,
    Remove,
}

/// Contextual action row displayed inside the `Tab` Action Drawer.
#[derive(Debug, Clone)]
pub struct ActionItem {
    pub label: &'static str,
    pub shortcut: &'static str,
    pub kind: ActionKind,
    pub badge: Option<String>,
    pub icon: BuiltinIcon,
}

/// Result returned when executing an item or action.
#[derive(Debug, Clone)]
pub enum ExecOutcome {
    Dismiss,
    KeepOpen {
        toast: Option<String>,
    },
    CopyToClipboard(String),
    ConfirmRequired {
        prompt: &'static str,
    },
    Launch {
        target: String,
        args: Option<String>,
        working_dir: Option<String>,
        elevated: bool,
        aumid: Option<String>,
    },
    RevealPath(String),
    SwitchMode(UiMode),
}

/// Single searchable row rendered in Guz.
#[derive(Debug, Clone)]
pub struct ResultItem {
    pub id: String,
    pub plugin_id: &'static str,
    pub category: Category,
    pub title: String,
    pub subtitle: String,
    pub score: i32,
    pub icon: IconRef,
    pub shortcut_hint: Option<&'static str>,
    pub badge: Option<String>,
    pub inline_control: Option<InlineControl>,
    pub preview_meta: Vec<(&'static str, String)>,
    pub actions: Vec<ActionItem>,
}

/// Read-only context supplied to plugins during a query pass.
pub struct QueryCtx<'a> {
    pub raw_query: &'a str,
    pub trimmed: &'a str,
    pub active_category: Category,
    pub index: &'a IndexSnapshot,
    pub max_results: usize,
}

/// Static zero-overhead plugin trait compiled directly into Guz.
pub trait LauncherPlugin: Send + Sync {
    fn id(&self) -> &'static str;
    fn name(&self) -> &'static str;
    fn description(&self) -> &'static str;
    fn category(&self) -> Category;
    /// Optional explicit trigger prefix (e.g. "mon", "cb"). Empty = always active.
    fn prefix(&self) -> &'static str {
        ""
    }
    fn query(&self, ctx: &QueryCtx<'_>, out: &mut Vec<ResultItem>);
    fn execute(&self, item_id: &str, action: ActionKind) -> ExecOutcome;
    fn status_badge(&self) -> Option<String> {
        None
    }
    fn shutdown(&self) {}
}

/// How an application was discovered on Windows.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum AppKind {
    Win32,
    Uwp,
    AppPath,
    Executable,
    BrokenShortcut,
}

/// Indexed application entry published in an immutable snapshot.
#[derive(Debug, Clone)]
pub struct AppEntry {
    pub id: String,
    pub name: String,
    pub subtitle: String,
    pub target: String,
    pub args: Option<String>,
    pub working_dir: Option<String>,
    pub aumid: Option<String>,
    pub icon_path: Option<String>,
    pub kind: AppKind,
    pub modified: Option<SystemTime>,
    /// Lowercased precomputed search text to avoid allocations during matching.
    pub search_key: String,
    /// Optional acronym (e.g. "wt" for "Windows Terminal").
    pub acronym: String,
}

/// Immutable snapshot swapped atomically when the background indexer updates.
#[derive(Debug, Clone, Default)]
pub struct IndexSnapshot {
    pub entries: Vec<AppEntry>,
    pub broken_shortcuts: usize,
    pub generation: u64,
}

pub type SharedIndex = Arc<IndexSnapshot>;

/// Active UI screen state matching the design gallery.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum UiMode {
    Compact,
    Search,
    ActionDrawer,
    MonitorControl,
    Clipboard,
    Settings,
}

impl UiMode {
    pub fn target_height_dp(self) -> f32 {
        match self {
            UiMode::Compact => 58.0,
            UiMode::Search => 492.0,
            UiMode::ActionDrawer => 492.0,
            UiMode::MonitorControl => 540.0,
            UiMode::Clipboard => 492.0,
            UiMode::Settings => 512.0,
        }
    }
}

/// Live RGBA float color (`0.0..=1.0`).
#[derive(Debug, Clone, Copy)]
pub struct Color {
    pub r: f32,
    pub g: f32,
    pub b: f32,
    pub a: f32,
}

impl Color {
    pub const fn rgba(r: u8, g: u8, b: u8, a: f32) -> Self {
        Self {
            r: r as f32 / 255.0,
            g: g as f32 / 255.0,
            b: b as f32 / 255.0,
            a,
        }
    }
}

/// Semantic color tokens for Dark & Light Windows 11 Mica.
#[derive(Debug, Clone, Copy)]
pub struct ThemeTokens {
    pub is_dark: bool,
    pub glass_tint: Color,
    pub elevated_card: Color,
    pub border_top: Color,
    pub border_bottom: Color,
    pub divider: Color,
    pub selection_fill: Color,
    pub accent: Color,
    pub accent_soft: Color,
    pub text_primary: Color,
    pub text_secondary: Color,
    pub text_muted: Color,
    pub keycap_fill: Color,
    pub keycap_border: Color,
    pub success: Color,
    pub warning: Color,
    pub danger: Color,
}

impl ThemeTokens {
    pub const DARK: Self = Self {
        is_dark: true,
        glass_tint: Color::rgba(20, 25, 34, 0.84),
        elevated_card: Color::rgba(30, 36, 48, 0.76),
        border_top: Color::rgba(255, 255, 255, 0.18),
        border_bottom: Color::rgba(255, 255, 255, 0.07),
        divider: Color::rgba(255, 255, 255, 0.09),
        selection_fill: Color::rgba(96, 165, 250, 0.16),
        accent: Color::rgba(59, 130, 246, 1.0),
        accent_soft: Color::rgba(59, 130, 246, 0.22),
        text_primary: Color::rgba(248, 250, 252, 1.0),
        text_secondary: Color::rgba(176, 187, 204, 1.0),
        text_muted: Color::rgba(134, 148, 169, 1.0),
        keycap_fill: Color::rgba(255, 255, 255, 0.08),
        keycap_border: Color::rgba(255, 255, 255, 0.14),
        success: Color::rgba(52, 211, 153, 1.0),
        warning: Color::rgba(251, 191, 36, 1.0),
        danger: Color::rgba(248, 113, 113, 1.0),
    };

    pub const LIGHT: Self = Self {
        is_dark: false,
        glass_tint: Color::rgba(244, 248, 249, 0.84),
        elevated_card: Color::rgba(255, 255, 255, 0.88),
        border_top: Color::rgba(255, 255, 255, 0.94),
        border_bottom: Color::rgba(15, 23, 42, 0.10),
        divider: Color::rgba(15, 23, 42, 0.09),
        selection_fill: Color::rgba(13, 148, 136, 0.11),
        accent: Color::rgba(13, 148, 136, 1.0),
        accent_soft: Color::rgba(13, 148, 136, 0.15),
        text_primary: Color::rgba(15, 23, 42, 1.0),
        text_secondary: Color::rgba(71, 85, 105, 1.0),
        text_muted: Color::rgba(100, 116, 139, 1.0),
        keycap_fill: Color::rgba(15, 23, 42, 0.05),
        keycap_border: Color::rgba(15, 23, 42, 0.12),
        success: Color::rgba(5, 150, 105, 1.0),
        warning: Color::rgba(217, 119, 6, 1.0),
        danger: Color::rgba(220, 38, 38, 1.0),
    };

    /// High-contrast foreground color (white or slate) for text placed on a solid `accent` pill.
    #[inline]
    pub fn on_accent(&self) -> Color {
        let lum = 0.2126 * self.accent.r + 0.7152 * self.accent.g + 0.0722 * self.accent.b;
        if lum > 0.68 {
            Color::rgba(15, 23, 42, 1.0)
        } else {
            Color::rgba(255, 255, 255, 1.0)
        }
    }

    pub const fn for_dark(is_dark: bool) -> Self {
        if is_dark {
            Self::DARK
        } else {
            Self::LIGHT
        }
    }

    /// Applies a Windows accent RGB color with luminance clamping so text, icons,
    /// sliders, and focus rings stay legible in both Dark and Light modes.
    pub fn with_accent(mut self, r: u8, g: u8, b: u8) -> Self {
        let mut rf = r as f32 / 255.0;
        let mut gf = g as f32 / 255.0;
        let mut bf = b as f32 / 255.0;
        let lum = 0.2126 * rf + 0.7152 * gf + 0.0722 * bf;

        if self.is_dark && lum < 0.42 {
            let t = ((0.42 - lum) / (1.0 - lum).max(0.01)).clamp(0.0, 0.78);
            rf += (1.0 - rf) * t;
            gf += (1.0 - gf) * t;
            bf += (1.0 - bf) * t;
        } else if !self.is_dark && lum > 0.56 {
            let target_r = 15.0 / 255.0;
            let target_g = 23.0 / 255.0;
            let target_b = 42.0 / 255.0;
            let t = ((lum - 0.56) / lum.max(0.01)).clamp(0.0, 0.78);
            rf += (target_r - rf) * t;
            gf += (target_g - gf) * t;
            bf += (target_b - bf) * t;
        }

        self.accent = Color {
            r: rf.clamp(0.0, 1.0),
            g: gf.clamp(0.0, 1.0),
            b: bf.clamp(0.0, 1.0),
            a: 1.0,
        };
        self.accent_soft = Color {
            r: self.accent.r,
            g: self.accent.g,
            b: self.accent.b,
            a: if self.is_dark { 0.20 } else { 0.16 },
        };
        self.selection_fill = Color {
            r: self.accent.r,
            g: self.accent.g,
            b: self.accent.b,
            a: if self.is_dark { 0.14 } else { 0.11 },
        };
        self
    }
}

/// Complete render-ready UI state snapshot handed to Direct2D each frame.
#[derive(Debug, Clone)]
pub struct UiState {
    pub mode: UiMode,
    pub query: String,
    pub ghost_suggestion: String,
    pub caret: usize,
    pub selection_anchor: usize,
    pub caret_visible: bool,
    pub active_category: Category,
    pub results: Vec<ResultItem>,
    pub selected_index: usize,
    pub scroll_offset: usize,
    pub selected_action: usize,
    pub hold_action_progress: Option<(usize, f32)>,
    pub total_matches: usize,
    pub query_time_us: f32,
    pub status_badge: Option<String>,
    pub toast: Option<String>,
    pub is_dark: bool,
    pub theme_tokens: ThemeTokens,
    pub use_acrylic: bool,
    pub plugin_toggles: Vec<PluginToggle>,
    pub hotkey_label: String,
    pub monitor_status: MonitorSnapshot,
    /// Active keyboard focus slot in `MonitorControl`: `0..=2` sliders, `3` input, `4` preset, `5` KVM, `6` layout.
    pub monitor_focus: Option<usize>,
    pub monitor_cursor_input: usize,
    pub monitor_cursor_preset: usize,
    pub monitor_cursor_kvm: usize,
    pub monitor_cursor_layout: usize,
}

#[derive(Debug, Clone)]
pub struct PluginToggle {
    pub id: &'static str,
    pub name: &'static str,
    pub description: &'static str,
    pub enabled: bool,
}

#[derive(Debug, Clone)]
pub struct MonitorSnapshot {
    pub connected: bool,
    pub model_name: String,
    pub status_text: String,
    pub brightness: i32,
    pub contrast: i32,
    pub volume: i32,
    pub active_input: usize,
    pub pending_input: Option<usize>,
    pub inputs: Vec<String>,
    pub active_preset: usize,
    pub pending_preset: Option<usize>,
    pub presets: Vec<String>,
    pub active_kvm: usize,
    pub active_layout: usize,
}

impl Default for MonitorSnapshot {
    fn default() -> Self {
        Self {
            connected: false,
            model_name: "External Display".to_string(),
            status_text: "No DDC/CI monitor".to_string(),
            brightness: 50,
            contrast: 75,
            volume: 50,
            active_input: 0,
            pending_input: None,
            inputs: vec![
                "DP 1".to_string(),
                "TB4 / USB-C".to_string(),
                "HDMI 1".to_string(),
            ],
            active_preset: 0,
            pending_preset: None,
            presets: vec![
                "Standard".to_string(),
                "sRGB".to_string(),
                "Display P3".to_string(),
                "Movie".to_string(),
            ],
            active_kvm: 0,
            active_layout: 2,
        }
    }
}

impl Default for UiState {
    fn default() -> Self {
        Self {
            mode: UiMode::Compact,
            query: String::new(),
            ghost_suggestion: String::new(),
            caret: 0,
            selection_anchor: 0,
            caret_visible: true,
            active_category: Category::All,
            results: Vec::new(),
            selected_index: 0,
            scroll_offset: 0,
            selected_action: 0,
            hold_action_progress: None,
            total_matches: 0,
            query_time_us: 0.0,
            status_badge: None,
            toast: None,
            is_dark: true,
            theme_tokens: ThemeTokens::DARK,
            use_acrylic: false,
            plugin_toggles: Vec::new(),
            hotkey_label: "Alt + Space".to_string(),
            monitor_status: MonitorSnapshot::default(),
            monitor_focus: None,
            monitor_cursor_input: 0,
            monitor_cursor_preset: 0,
            monitor_cursor_kvm: 0,
            monitor_cursor_layout: 2,
        }
    }
}

/// High-level commands emitted by the Win32 window layer into the app controller.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum WindowCommand {
    ToggleOverlay,
    ShowOverlay,
    HideOverlay,
    FocusLost,
    QueryChanged(String, usize, usize),
    AcceptGhost,
    MoveSelection(i32),
    AdjustHorizontal(i32),
    CycleCategory(i32),
    ToggleActionDrawer,
    ExecutePrimary,
    ExecuteElevated,
    ExecuteReveal,
    ExecuteCopyPath,
    ReloadConfig,
    WindowMoved(i32, i32),
    ResetPosition,
    ThemeChanged(bool),
    DisplayChanged,
    ClipboardUpdated,
    Escape,
    Quit,
}

/// Custom window messages shared across background workers and `WndProc`.
pub const WM_APP_INDEX_READY: u32 = 0x8001;
pub const WM_APP_ICON_READY: u32 = 0x8002;
pub const WM_APP_PLUGIN_INVALIDATE: u32 = 0x8003;
pub const WM_APP_TOGGLE_OVERLAY: u32 = 0x8004;
pub const WM_APP_MONITOR_STATE: u32 = 0x8005;
