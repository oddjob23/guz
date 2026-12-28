//! Win32 captionless overlay window, DWM backdrop, hotkey, tray, IME, and zero-CPU event loop.

pub mod backdrop;
pub mod focus_guard;
pub mod hotkey;
pub mod ime;
pub mod theme;
pub mod tray;

pub use backdrop::{
    MonitorInfo, active_monitor_geometry, apply_backdrop, clamp_window_origin, dpi_scale_for_hwnd,
    enable_per_monitor_dpi_v2, monitor_geometry_at_xy, monitor_geometry_for_hwnd,
};
pub use focus_guard::should_suppress_hotkey;
pub use hotkey::{DEFAULT_HOTKEY_SPEC, HOTKEY_ID, HotkeyManager, HotkeyRegistration, parse_hotkey};
pub use ime::{TextInputState, read_clipboard_text};
pub use theme::{
    current_theme_tokens, is_immersive_color_set_change, system_accent_rgb, system_high_contrast,
    system_is_dark, tokens_for_dark, tokens_for_mode,
};
pub use tray::{TrayAction, TrayIcon, WM_APP_TRAY_ICON};

use crate::core::{UiMode, WindowCommand, WM_APP_TOGGLE_OVERLAY};
use std::cell::{Cell, RefCell};
use std::sync::atomic::{AtomicIsize, Ordering};
use windows::Win32::Foundation::{
    CloseHandle, ERROR_ALREADY_EXISTS, GetLastError, HANDLE, HINSTANCE, HWND, LPARAM, LRESULT,
    POINT, RECT, WPARAM,
};
use windows::Win32::Graphics::Gdi::{HBRUSH, ValidateRect};
use windows::Win32::System::DataExchange::{
    AddClipboardFormatListener, RemoveClipboardFormatListener,
};
use windows::Win32::System::LibraryLoader::GetModuleHandleW;
use windows::Win32::System::Threading::CreateMutexW;
use windows::Win32::UI::Accessibility::{HWINEVENTHOOK, SetWinEventHook, UnhookWinEvent};
use windows::Win32::UI::Input::KeyboardAndMouse::{
    GetKeyState, ReleaseCapture, SetCapture, SetFocus, VK_BACK, VK_CONTROL, VK_DELETE, VK_DOWN,
    VK_END, VK_ESCAPE, VK_HOME, VK_LBUTTON, VK_LEFT, VK_MENU, VK_NEXT, VK_OEM_COMMA, VK_PRIOR,
    VK_RETURN, VK_RIGHT, VK_SHIFT, VK_TAB, VK_UP,
};
use windows::Win32::UI::WindowsAndMessaging::{
    CS_DBLCLKS, CreateWindowExW, DefWindowProcW, DestroyWindow, DispatchMessageW,
    EVENT_SYSTEM_FOREGROUND, FindWindowW, GWLP_USERDATA, GetCaretBlinkTime, GetCursorPos,
    GetMessageW, GetWindowLongPtrW, GetWindowRect, HWND_TOPMOST, IDC_ARROW, IDC_SIZEALL, IsWindow,
    IsWindowVisible, KillTimer, LoadCursorW, MSG, PM_REMOVE, PeekMessageW, PostMessageW,
    PostQuitMessage, RegisterClassExW, SW_HIDE, SWP_FRAMECHANGED, SWP_NOACTIVATE, SWP_NOMOVE,
    SWP_NOSIZE, SWP_NOZORDER, SWP_SHOWWINDOW, SetCursor, SetForegroundWindow, SetTimer,
    SetWindowLongPtrW, SetWindowPos, ShowWindow, TranslateMessage, WA_INACTIVE,
    WINEVENT_OUTOFCONTEXT, WINEVENT_SKIPOWNPROCESS, WM_ACTIVATE, WM_APP, WM_CAPTURECHANGED,
    WM_CHAR, WM_CLIPBOARDUPDATE, WM_CLOSE, WM_DESTROY, WM_DISPLAYCHANGE, WM_DPICHANGED,
    WM_DWMCOLORIZATIONCOLORCHANGED, WM_ENDSESSION, WM_ERASEBKGND, WM_HOTKEY, WM_IME_COMPOSITION,
    WM_KEYDOWN, WM_KEYUP, WM_LBUTTONDBLCLK, WM_LBUTTONDOWN, WM_LBUTTONUP, WM_MOUSEWHEEL,
    WM_MOUSEMOVE, WM_NCCALCSIZE, WM_NCHITTEST, WM_PAINT, WM_QUERYENDSESSION, WM_QUIT,
    WM_RBUTTONUP, WM_SETTINGCHANGE, WM_SIZE, WM_SYSCOLORCHANGE, WM_SYSCHAR, WM_SYSKEYDOWN,
    WM_TIMER, WNDCLASSEXW, WS_CAPTION, WS_EX_TOOLWINDOW, WS_EX_TOPMOST, WS_POPUP,
};
use windows::core::{PCWSTR, w};

pub const WINDOW_CLASS_NAME: PCWSTR = w!("GuzLauncherWindow");
pub const WINDOW_TITLE: PCWSTR = w!("Guz");
pub const DEFAULT_WIDTH_DP: f32 = 680.0;

/// Emitted through `on_app_message` for `Ctrl+1..6` pill jumps (`wparam.0` = 0..5).
pub const WM_APP_SELECT_CATEGORY: u32 = 0x8011;
/// Posted internally to wake the blocking `GetMessageW` idle loop.
pub const WM_APP_WAKE: u32 = 0x8012;
/// Win32 timer ID driving calm 4 Hz refreshes while the Perf HUD is visible and idle.
pub const TIMER_PERF_HUD: usize = 1;
const PERF_HUD_INTERVAL_MS: u32 = 250;
/// Win32 timer ID driving input caret blink matching system `GetCaretBlinkTime()`.
pub const TIMER_CARET_BLINK: usize = 2;
/// Win32 one-shot timer ID deferring `trim_working_set()` until 45 s of tray idle.
pub const TIMER_IDLE_TRIM: usize = 3;
const IDLE_TRIM_DELAY_MS: u32 = 45_000;
/// Posted internally when the caret blink timer toggles visibility.
pub const WM_APP_CARET_BLINK: u32 = 0x8013;
/// Emitted through `on_app_message` when `Ctrl+,` requests Guz Settings.
pub const WM_APP_OPEN_SETTINGS: u32 = 0x8014;
/// Emitted through `on_app_message` when `Enter` is released (cancels press-and-hold delete).
pub const WM_APP_ENTER_UP: u32 = 0x8015;
/// Emitted through `on_app_message` on `Shift+Tab` (backward focus cycle in MonitorControl).
pub const WM_APP_SHIFT_TAB: u32 = 0x8016;
/// Posted by `EVENT_SYSTEM_FOREGROUND` hook when another app becomes foreground.
pub const WM_APP_FOREGROUND_CHANGED: u32 = 0x8017;
/// Emitted through `on_app_message` when hotkey guard / Game Mode pause state changes.
pub const WM_APP_HOTKEY_GUARD_CHANGED: u32 = 0x8018;
/// Emitted through `on_app_message` when `Space` is pressed inside `UiMode::Settings`.
pub const WM_APP_SETTINGS_SPACE: u32 = 0x8019;
/// Emitted through `on_app_message` on `Shift+Enter` (secondary action).
pub const WM_APP_EXEC_SECONDARY: u32 = 0x801A;
/// Emitted through `on_app_message` when the 45 s idle working-set trim timer fires.
pub const WM_APP_IDLE_TRIM: u32 = 0x801B;
/// Emitted through `on_app_message` on the 4 Hz Perf HUD refresh timer.
pub const WM_APP_PERF_HUD_TICK: u32 = 0x801C;

static FOREGROUND_NOTIFY_HWND: AtomicIsize = AtomicIsize::new(0);

unsafe extern "system" fn win_event_proc(
    _hook: HWINEVENTHOOK,
    _event: u32,
    _hwnd: HWND,
    _id_object: i32,
    _id_child: i32,
    _id_event_thread: u32,
    _time: u32,
) {
    let raw = FOREGROUND_NOTIFY_HWND.load(Ordering::Acquire);
    if raw != 0 {
        unsafe {
            let _ = PostMessageW(
                Some(HWND(raw as *mut std::ffi::c_void)),
                WM_APP_FOREGROUND_CHANGED,
                WPARAM(0),
                LPARAM(0),
            );
        }
    }
}

/// Acquires the single-instance mutex (`Local\GuzLauncherSingleInstance`).
/// If another instance is already running, grants foreground rights, posts `WM_APP_TOGGLE_OVERLAY`, and returns `None`.
pub fn acquire_single_instance() -> Option<HANDLE> {
    let handle = unsafe { CreateMutexW(None, false, w!("Local\\GuzLauncherSingleInstance")).ok()? };
    if unsafe { GetLastError() } == ERROR_ALREADY_EXISTS {
        if let Ok(existing) = unsafe { FindWindowW(WINDOW_CLASS_NAME, WINDOW_TITLE) } {
            unsafe {
                let mut existing_pid: u32 = 0;
                windows::Win32::UI::WindowsAndMessaging::GetWindowThreadProcessId(
                    existing,
                    Some(&mut existing_pid),
                );
                if existing_pid != 0 {
                    let _ = windows::Win32::UI::WindowsAndMessaging::AllowSetForegroundWindow(
                        existing_pid,
                    );
                }
                let _ = PostMessageW(Some(existing), WM_APP_TOGGLE_OVERLAY, WPARAM(0), LPARAM(0));
            }
        }
        unsafe {
            let _ = CloseHandle(handle);
        }
        return None;
    }
    Some(handle)
}

/// Registers `hwnd` to receive `WM_CLIPBOARDUPDATE` messages.
pub fn register_clipboard_listener(hwnd: HWND) -> bool {
    unsafe { AddClipboardFormatListener(hwnd).is_ok() }
}

/// Unregisters `hwnd` from `WM_CLIPBOARDUPDATE` notifications.
pub fn unregister_clipboard_listener(hwnd: HWND) {
    unsafe {
        let _ = RemoveClipboardFormatListener(hwnd);
    }
}

/// Shows, sizes, and centers `hwnd` in the upper third of the active cursor monitor.
pub fn show_hwnd_at_cursor(hwnd: HWND, width_dp: f32, height_dp: f32) {
    let mon = active_monitor_geometry();
    show_hwnd_with_monitor(hwnd, &mon, width_dp, height_dp);
}

/// Shows, sizes, and centers `hwnd` using an already-queried `MonitorInfo` (avoids duplicate display queries).
pub fn show_hwnd_with_monitor(hwnd: HWND, mon: &MonitorInfo, width_dp: f32, height_dp: f32) {
    let width_px = mon.dp_to_px(width_dp);
    let height_px = mon.dp_to_px(height_dp);
    let (x, y) = mon.center_upper_third_origin(width_px, height_px);
    show_hwnd_at_origin(hwnd, mon, x, y, width_dp, height_dp);
}

/// Shows and sizes `hwnd` at an explicit physical screen origin `(x, y)` on `mon`.
pub fn show_hwnd_at_origin(
    hwnd: HWND,
    mon: &MonitorInfo,
    x: i32,
    y: i32,
    width_dp: f32,
    height_dp: f32,
) {
    let width_px = mon.dp_to_px(width_dp);
    let height_px = mon.dp_to_px(height_dp);
    if let Some(state) = unsafe { host_state(hwnd) } {
        state.dpi_scale.set(mon.dpi_scale);
        state.wake_anim.set(true);
    }
    unsafe {
        let _ = SetWindowPos(
            hwnd,
            Some(HWND_TOPMOST),
            x,
            y,
            width_px,
            height_px,
            SWP_SHOWWINDOW,
        );
        let _ = SetForegroundWindow(hwnd);
        let _ = SetFocus(Some(hwnd));
    }
}

/// Moves `hwnd` to `(x, y)` in physical pixels without resizing or altering Z-order.
pub fn move_hwnd_xy(hwnd: HWND, x: i32, y: i32) {
    unsafe {
        let _ = SetWindowPos(
            hwnd,
            None,
            x,
            y,
            0,
            0,
            SWP_NOSIZE | SWP_NOZORDER | SWP_NOACTIVATE,
        );
    }
}

/// Arms smooth manual container dragging when the left mouse button is still pressed.
/// Uses a 4 px deadzone so clicks and double-clicks on the search bar stay crisp.
pub fn begin_window_drag_hwnd(hwnd: HWND) {
    if !key_down(VK_LBUTTON.0) {
        return;
    }
    let Some(state) = (unsafe { host_state(hwnd) }) else {
        return;
    };
    let mut cur = POINT::default();
    let mut rc = RECT::default();
    if unsafe { GetCursorPos(&mut cur).is_err() || GetWindowRect(hwnd, &mut rc).is_err() } {
        return;
    }
    state.drag.set(Some(DragSession {
        start_cursor_x: cur.x,
        start_cursor_y: cur.y,
        start_win_x: rc.left,
        start_win_y: rc.top,
        active: false,
    }));
    unsafe {
        let _ = SetCapture(hwnd);
    }
}

/// Resizes `hwnd` in physical pixels, keeping the expanded window inside the current monitor's work area.
pub fn resize_hwnd_px(hwnd: HWND, width_px: u32, height_px: u32) {
    let w = width_px.max(1) as i32;
    let h = height_px.max(1) as i32;
    let mut rc = RECT::default();
    if unsafe { GetWindowRect(hwnd, &mut rc).is_ok() } {
        let mon = monitor_geometry_for_hwnd(hwnd);
        let max_y = (mon.work_rect.bottom - h).max(mon.work_rect.top);
        if rc.top > max_y {
            unsafe {
                let _ = SetWindowPos(
                    hwnd,
                    None,
                    rc.left,
                    max_y,
                    w,
                    h,
                    SWP_NOZORDER | SWP_NOACTIVATE,
                );
            }
            return;
        }
    }
    unsafe {
        let _ = SetWindowPos(
            hwnd,
            None,
            0,
            0,
            w,
            h,
            SWP_NOMOVE | SWP_NOZORDER | SWP_NOACTIVATE,
        );
    }
}

/// Arms or cancels the 45-second one-shot tray idle timer for deferred `trim_working_set()`.
pub fn set_idle_trim_timer(hwnd: HWND, enabled: bool) {
    if hwnd.is_invalid() {
        return;
    }
    unsafe {
        if enabled {
            let _ = SetTimer(Some(hwnd), TIMER_IDLE_TRIM, IDLE_TRIM_DELAY_MS, None);
        } else {
            let _ = KillTimer(Some(hwnd), TIMER_IDLE_TRIM);
        }
    }
}

/// Hides `hwnd`.
pub fn hide_hwnd(hwnd: HWND) {
    unsafe {
        let _ = ShowWindow(hwnd, SW_HIDE);
    }
}

/// Returns whether `hwnd` is currently visible.
#[inline]
pub fn is_hwnd_visible(hwnd: HWND) -> bool {
    unsafe { IsWindowVisible(hwnd).as_bool() }
}

/// Posts a lightweight wakeup message so a blocking `GetMessageW` loop renders a frame.
pub fn wake_message_loop_hwnd(hwnd: HWND) {
    if let Some(state) = unsafe { host_state(hwnd) } {
        state.wake_anim.set(true);
    }
    unsafe {
        let _ = PostMessageW(Some(hwnd), WM_APP_WAKE, WPARAM(0), LPARAM(0));
    }
}

/// Starts or stops the calm 4 Hz timer used to refresh the Perf HUD without busy-spinning.
pub fn set_perf_hud_timer(hwnd: HWND, enabled: bool) {
    if hwnd.is_invalid() {
        return;
    }
    unsafe {
        if enabled {
            let _ = SetTimer(Some(hwnd), TIMER_PERF_HUD, PERF_HUD_INTERVAL_MS, None);
        } else {
            let _ = KillTimer(Some(hwnd), TIMER_PERF_HUD);
        }
    }
}

/// Starts or stops the input caret blink timer using Windows `GetCaretBlinkTime()`.
pub fn set_caret_blink_timer(hwnd: HWND, enabled: bool) {
    if hwnd.is_invalid() {
        return;
    }
    unsafe {
        if !enabled {
            let _ = KillTimer(Some(hwnd), TIMER_CARET_BLINK);
            return;
        }
        let sys_ms = GetCaretBlinkTime();
        if sys_ms == 0 || sys_ms == u32::MAX {
            let _ = KillTimer(Some(hwnd), TIMER_CARET_BLINK);
            return;
        }
        let ms = sys_ms.clamp(300, 1000);
        let _ = SetTimer(Some(hwnd), TIMER_CARET_BLINK, ms, None);
    }
}

/// Sets whether `WM_ACTIVATE(WA_INACTIVE)` hides/dismisses the overlay (used for menus/smoke tests).
pub fn set_suppress_focus_hide_hwnd(hwnd: HWND, suppress: bool) {
    if let Some(state) = unsafe { host_state(hwnd) } {
        state.suppress_focus_hide.set(suppress);
    }
}

/// Controls whether plain `Left`/`Right` emit `AdjustHorizontal` even when the query is non-empty.
pub fn set_prefer_horizontal_adjust_hwnd(hwnd: HWND, prefer: bool) {
    if let Some(state) = unsafe { host_state(hwnd) } {
        state.prefer_horizontal_adjust.set(prefer);
    }
}

/// Programmatically replaces the text input buffer (e.g. clearing on overlay hide).
pub fn set_hwnd_input(hwnd: HWND, text: &str) {
    if let Some(state) = unsafe { host_state(hwnd) } {
        state.input.borrow_mut().set_text(text);
    }
}

/// Clears the text input buffer.
pub fn clear_hwnd_input(hwnd: HWND) {
    if let Some(state) = unsafe { host_state(hwnd) } {
        state.input.borrow_mut().clear();
    }
}

/// Selects all text in the input buffer and notifies the app controller.
pub fn select_all_hwnd_input(hwnd: HWND) {
    if let Some(state) = unsafe { host_state(hwnd) } {
        if state.input.borrow_mut().select_all() {
            state.push_query_changed();
        }
    }
}

/// Updates hotkey fullscreen/per-app exclusion rules and re-evaluates immediately.
pub fn set_hotkey_guard_config_hwnd(hwnd: HWND, pause_in_fullscreen: bool, disabled_apps: &[String]) {
    if let Some(state) = unsafe { host_state(hwnd) } {
        state.pause_in_fullscreen.set(pause_in_fullscreen);
        let mut list = state.disabled_apps.borrow_mut();
        list.clear();
        list.extend(disabled_apps.iter().cloned());
        drop(list);
        unsafe {
            let _ = PostMessageW(Some(hwnd), WM_APP_FOREGROUND_CHANGED, WPARAM(0), LPARAM(0));
        }
    }
}

/// Flips manual Game Mode pause state and returns the new paused value.
pub fn toggle_hotkey_manual_pause_hwnd(hwnd: HWND) -> bool {
    if let Some(state) = unsafe { host_state(hwnd) } {
        let next = !state.manual_paused.get();
        state.manual_paused.set(next);
        unsafe {
            let _ = PostMessageW(Some(hwnd), WM_APP_FOREGROUND_CHANGED, WPARAM(0), LPARAM(0));
        }
        return next;
    }
    false
}

/// Reads whether manual Game Mode pause is currently active.
#[inline]
pub fn is_hotkey_manual_paused_hwnd(hwnd: HWND) -> bool {
    unsafe { host_state(hwnd) }
        .map(|s| s.manual_paused.get())
        .unwrap_or(false)
}

/// Re-registers the configured global hotkey (e.g. after `Reload Config`).
pub fn register_hotkey_spec_hwnd(hwnd: HWND, spec: &str) -> HotkeyRegistration {
    if let Some(state) = unsafe { host_state(hwnd) } {
        let reg = state.hotkey.borrow_mut().register_spec(spec);
        unsafe {
            let _ = PostMessageW(Some(hwnd), WM_APP_FOREGROUND_CHANGED, WPARAM(0), LPARAM(0));
        }
        return reg;
    }
    HotkeyRegistration::Failed(0)
}

/// Updates backdrop theme mode and whether `WM_SETTINGCHANGE` follows Windows system theme.
pub fn set_backdrop_hwnd(hwnd: HWND, is_dark: bool, use_acrylic: bool, follow_system_theme: bool) {
    if let Some(state) = unsafe { host_state(hwnd) } {
        state.is_dark.set(is_dark);
        state.use_acrylic.set(use_acrylic);
        state.follow_system_theme.set(follow_system_theme);
        if state.applied_backdrop.get() != Some((is_dark, use_acrylic)) {
            state.applied_backdrop.set(Some((is_dark, use_acrylic)));
            apply_backdrop(hwnd, is_dark, use_acrylic);
        }
    }
}

/// Tells `wndproc` whether `UiMode::Settings` is active (routes `Space` to toggle, not search text).
pub fn set_settings_mode_hwnd(hwnd: HWND, active: bool) {
    if let Some(state) = unsafe { host_state(hwnd) } {
        state.settings_mode.set(active);
    }
}

/// Application callback interface driven by `WindowHost::run_event_loop`.
pub trait WindowCallbacks {
    fn hwnd(&self) -> HWND;
    fn on_command(&mut self, cmd: WindowCommand);
    fn on_mouse_move(&mut self, x_dp: f32, y_dp: f32);
    fn on_mouse_down(&mut self, x_dp: f32, y_dp: f32, double: bool);
    fn on_mouse_up(&mut self) {}
    fn on_mouse_wheel(&mut self, delta: i32);
    fn on_app_message(&mut self, msg: u32, wparam: WPARAM, lparam: LPARAM);
    /// Optional pre-drain DXGI frame latency wait so fresh input lands on the upcoming VBlank.
    fn wait_for_frame_latency(&self, _timeout_ms: u32) {}
    /// Renders if needed and returns `true` while animating, `false` when settled (0% idle CPU).
    fn on_tick_and_present(&mut self) -> bool;
    fn on_resize(&mut self, width_px: u32, height_px: u32, dpi_scale: f32);
}

/// Queued events drained outside `wndproc` to guarantee zero `&mut` re-entrancy aliasing.
enum PendingEvent {
    Command(WindowCommand),
    MouseMove(f32, f32),
    MouseDown(f32, f32, bool),
    MouseUp,
    MouseWheel(i32),
    AppMessage(u32, WPARAM, LPARAM),
    Resize(u32, u32, f32),
    OpenTrayMenu,
    HotkeyTriggered,
    ForegroundChanged,
    TaskbarCreated,
}

#[derive(Clone, Copy)]
struct DragSession {
    start_cursor_x: i32,
    start_cursor_y: i32,
    start_win_x: i32,
    start_win_y: i32,
    active: bool,
}

struct HostState {
    dpi_scale: Cell<f32>,
    is_dark: Cell<bool>,
    use_acrylic: Cell<bool>,
    applied_backdrop: Cell<Option<(bool, bool)>>,
    follow_system_theme: Cell<bool>,
    settings_mode: Cell<bool>,
    suppress_focus_hide: Cell<bool>,
    prefer_horizontal_adjust: Cell<bool>,
    pause_in_fullscreen: Cell<bool>,
    manual_paused: Cell<bool>,
    auto_paused: Cell<bool>,
    wake_anim: Cell<bool>,
    quit_requested: Cell<bool>,
    drag: Cell<Option<DragSession>>,
    taskbar_created_msg: u32,
    hotkey: RefCell<HotkeyManager>,
    disabled_apps: RefCell<Vec<String>>,
    input: RefCell<TextInputState>,
    pending: RefCell<Vec<PendingEvent>>,
}

impl HostState {
    fn new(hwnd: HWND, dpi_scale: f32, is_dark: bool, use_acrylic: bool) -> Self {
        let taskbar_created_msg = unsafe {
            windows::Win32::UI::WindowsAndMessaging::RegisterWindowMessageW(w!("TaskbarCreated"))
        };
        Self {
            dpi_scale: Cell::new(dpi_scale),
            is_dark: Cell::new(is_dark),
            use_acrylic: Cell::new(use_acrylic),
            applied_backdrop: Cell::new(None),
            follow_system_theme: Cell::new(true),
            settings_mode: Cell::new(false),
            suppress_focus_hide: Cell::new(false),
            prefer_horizontal_adjust: Cell::new(false),
            pause_in_fullscreen: Cell::new(true),
            manual_paused: Cell::new(false),
            auto_paused: Cell::new(false),
            wake_anim: Cell::new(false),
            quit_requested: Cell::new(false),
            drag: Cell::new(None),
            taskbar_created_msg,
            hotkey: RefCell::new(HotkeyManager::new(hwnd)),
            disabled_apps: RefCell::new(Vec::new()),
            input: RefCell::new(TextInputState::new()),
            pending: RefCell::new(Vec::with_capacity(32)),
        }
    }

    #[inline]
    fn push(&self, ev: PendingEvent) {
        self.wake_anim.set(true);
        let mut q = self.pending.borrow_mut();
        match ev {
            PendingEvent::MouseMove(..) => {
                if let Some(last @ PendingEvent::MouseMove(..)) = q.last_mut() {
                    *last = ev;
                    return;
                }
            }
            PendingEvent::ForegroundChanged => {
                if matches!(q.last(), Some(PendingEvent::ForegroundChanged)) {
                    return;
                }
            }
            _ => {}
        }
        q.push(ev);
    }

    #[inline]
    fn push_query_changed(&self) {
        let (text, caret_byte, anchor_byte) = {
            let input = self.input.borrow();
            (input.text().to_owned(), input.caret_bytes(), input.anchor_bytes())
        };
        self.push(PendingEvent::Command(WindowCommand::QueryChanged(
            text,
            caret_byte,
            anchor_byte,
        )));
    }
}

/// Owns the Win32 overlay `HWND`, global hotkey, foreground hook, tray icon, and clipboard registration.
pub struct WindowHost {
    hwnd: HWND,
    state_ptr: *mut HostState,
    fg_hook: Option<HWINEVENTHOOK>,
    tray: Option<TrayIcon>,
    clipboard_listener: bool,
}

impl WindowHost {
    /// Creates the hidden captionless `WS_POPUP` overlay window and initializes backdrop/tray.
    pub fn create(is_dark: bool, use_acrylic: bool) -> windows::core::Result<Self> {
        let hinstance: HINSTANCE = unsafe { GetModuleHandleW(PCWSTR::null())?.into() };
        register_window_class(hinstance);

        let mon = active_monitor_geometry();
        let width_px = mon.dp_to_px(DEFAULT_WIDTH_DP);
        let height_px = mon.dp_to_px(UiMode::Compact.target_height_dp());
        let (x, y) = mon.center_upper_third_origin(width_px, height_px);

        let hwnd = unsafe {
            CreateWindowExW(
                WS_EX_TOOLWINDOW | WS_EX_TOPMOST,
                WINDOW_CLASS_NAME,
                WINDOW_TITLE,
                // WS_CAPTION enables native Windows 11 DWM rounded corners (DWMWCP_ROUND) + drop shadow
                // while WM_NCCALCSIZE -> 0 and WM_NCHITTEST -> HTCLIENT keep the window 100% captionless.
                WS_POPUP | WS_CAPTION,
                x,
                y,
                width_px,
                height_px,
                None,
                None,
                Some(hinstance),
                None,
            )?
        };

        let dpi_scale = dpi_scale_for_hwnd(hwnd);
        let state_ptr = Box::into_raw(Box::new(HostState::new(hwnd, dpi_scale, is_dark, use_acrylic)));
        unsafe {
            SetWindowLongPtrW(hwnd, GWLP_USERDATA, state_ptr as isize);
        }

        FOREGROUND_NOTIFY_HWND.store(hwnd.0 as isize, Ordering::Release);
        let raw_hook = unsafe {
            SetWinEventHook(
                EVENT_SYSTEM_FOREGROUND,
                EVENT_SYSTEM_FOREGROUND,
                None,
                Some(win_event_proc),
                0,
                0,
                WINEVENT_OUTOFCONTEXT | WINEVENT_SKIPOWNPROCESS,
            )
        };
        let fg_hook = (!raw_hook.is_invalid()).then_some(raw_hook);

        apply_backdrop(hwnd, is_dark, use_acrylic);
        unsafe {
            (*state_ptr).applied_backdrop.set(Some((is_dark, use_acrylic)));
            let _ = SetWindowPos(
                hwnd,
                None,
                0,
                0,
                0,
                0,
                SWP_NOMOVE | SWP_NOSIZE | SWP_NOZORDER | SWP_NOACTIVATE | SWP_FRAMECHANGED,
            );
        }
        let clipboard_listener = register_clipboard_listener(hwnd);
        let tray = Some(TrayIcon::new(hwnd, "Guz"));

        Ok(Self {
            hwnd,
            state_ptr,
            fg_hook,
            tray,
            clipboard_listener,
        })
    }

    #[inline]
    pub fn hwnd(&self) -> HWND {
        self.hwnd
    }

    #[inline]
    pub fn dpi_scale(&self) -> f32 {
        unsafe { (*self.state_ptr).dpi_scale.get() }
    }

    pub fn register_hotkey_spec(&self, spec: &str) -> HotkeyRegistration {
        unsafe { (*self.state_ptr).hotkey.borrow_mut().register_spec(spec) }
    }

    fn sync_hotkey_guard(&self) {
        let state = unsafe { &*self.state_ptr };
        let auto_reason = {
            let disabled = state.disabled_apps.borrow();
            should_suppress_hotkey(self.hwnd, state.pause_in_fullscreen.get(), &disabled)
        };
        state.auto_paused.set(auto_reason.is_some());
        let manual = state.manual_paused.get();
        let want_paused = manual || auto_reason.is_some();

        {
            let mut hk = state.hotkey.borrow_mut();
            if want_paused {
                hk.unregister();
            } else {
                let _ = hk.reregister();
            }
        }

        if let Some(tray) = &self.tray {
            let tip = if manual {
                "Guz (Paused: Game Mode)"
            } else if auto_reason == Some("excluded_app") {
                "Guz (Auto-paused: Excluded app)"
            } else if auto_reason == Some("fullscreen") {
                "Guz (Auto-paused: Fullscreen)"
            } else {
                "Guz"
            };
            tray.set_tooltip(tip);
        }
    }

    #[inline]
    pub fn tray(&self) -> Option<&TrayIcon> {
        self.tray.as_ref()
    }

    pub fn set_backdrop(&self, is_dark: bool, use_acrylic: bool) {
        let state = unsafe { &*self.state_ptr };
        state.is_dark.set(is_dark);
        state.use_acrylic.set(use_acrylic);
        if state.applied_backdrop.get() != Some((is_dark, use_acrylic)) {
            state.applied_backdrop.set(Some((is_dark, use_acrylic)));
            apply_backdrop(self.hwnd, is_dark, use_acrylic);
        }
    }

    pub fn set_suppress_focus_hide(&self, suppress: bool) {
        unsafe {
            (*self.state_ptr).suppress_focus_hide.set(suppress);
        }
    }

    pub fn suppress_focus_hide(&self) -> bool {
        unsafe { (*self.state_ptr).suppress_focus_hide.get() }
    }

    pub fn clear_input(&self) {
        unsafe {
            (*self.state_ptr).input.borrow_mut().clear();
        }
    }

    pub fn show_at_cursor(&self, width_dp: f32, height_dp: f32) {
        show_hwnd_at_cursor(self.hwnd, width_dp, height_dp);
    }

    pub fn resize_height_px(&self, width_px: u32, height_px: u32) {
        resize_hwnd_px(self.hwnd, width_px, height_px);
    }

    pub fn hide(&self) {
        hide_hwnd(self.hwnd);
    }

    #[inline]
    pub fn is_visible(&self) -> bool {
        is_hwnd_visible(self.hwnd)
    }

    pub fn wake_message_loop(&self) {
        wake_message_loop_hwnd(self.hwnd);
    }

    /// Runs the zero-CPU idle message loop: blocks in `GetMessageW` when settled,
    /// drains with `PeekMessageW` and ticks every frame while animating.
    pub fn run_event_loop(&self, callbacks: &mut impl WindowCallbacks) {
        let state = unsafe { &*self.state_ptr };
        let mut animating = callbacks.on_tick_and_present();

        while !state.quit_requested.get() {
            let mut msg = MSG::default();
            if animating {
                // Wait for the upcoming swapchain slot BEFORE draining input so mouse/key
                // events arriving during VBlank wait land on this exact frame.
                callbacks.wait_for_frame_latency(16);
                while unsafe { PeekMessageW(&mut msg, None, 0, 0, PM_REMOVE).as_bool() } {
                    if msg.message == WM_QUIT {
                        state.quit_requested.set(true);
                        break;
                    }
                    unsafe {
                        let _ = TranslateMessage(&msg);
                        DispatchMessageW(&msg);
                    }
                }
                self.drain_pending(state, callbacks);
                if state.quit_requested.get() {
                    break;
                }
                let _ = state.wake_anim.replace(false);
                animating = callbacks.on_tick_and_present();
            } else {
                let ret = unsafe { GetMessageW(&mut msg, None, 0, 0) };
                if ret.0 <= 0 {
                    break;
                }
                unsafe {
                    let _ = TranslateMessage(&msg);
                    DispatchMessageW(&msg);
                }
                while unsafe { PeekMessageW(&mut msg, None, 0, 0, PM_REMOVE).as_bool() } {
                    if msg.message == WM_QUIT {
                        state.quit_requested.set(true);
                        break;
                    }
                    unsafe {
                        let _ = TranslateMessage(&msg);
                        DispatchMessageW(&msg);
                    }
                }
                self.drain_pending(state, callbacks);
                if state.quit_requested.get() {
                    break;
                }
                if state.wake_anim.replace(false) {
                    animating = callbacks.on_tick_and_present();
                }
            }
        }
    }

    fn drain_pending(&self, state: &HostState, callbacks: &mut impl WindowCallbacks) {
        let mut batch = Vec::new();
        loop {
            {
                let mut q = state.pending.borrow_mut();
                if q.is_empty() {
                    break;
                }
                std::mem::swap(&mut batch, &mut *q);
            }
            for ev in batch.drain(..) {
                match ev {
                    PendingEvent::Command(cmd) => {
                        let is_quit = cmd == WindowCommand::Quit;
                        callbacks.on_command(cmd);
                        if is_quit {
                            state.quit_requested.set(true);
                        }
                    }
                    PendingEvent::MouseMove(x, y) => callbacks.on_mouse_move(x, y),
                    PendingEvent::MouseDown(x, y, dbl) => callbacks.on_mouse_down(x, y, dbl),
                    PendingEvent::MouseUp => callbacks.on_mouse_up(),
                    PendingEvent::MouseWheel(delta) => callbacks.on_mouse_wheel(delta),
                    PendingEvent::AppMessage(msg, wp, lp) => {
                        callbacks.on_app_message(msg, wp, lp);
                    }
                    PendingEvent::Resize(w, h, scale) => callbacks.on_resize(w, h, scale),
                    PendingEvent::OpenTrayMenu => {
                        if let Some(tray) = &self.tray {
                            let prev = state.suppress_focus_hide.replace(true);
                            let action = tray.show_context_menu(state.manual_paused.get());
                            state.suppress_focus_hide.set(prev);
                            if let Some(act) = action {
                                match act {
                                    TrayAction::TogglePause => {
                                        let next = !state.manual_paused.get();
                                        state.manual_paused.set(next);
                                        self.sync_hotkey_guard();
                                        callbacks.on_app_message(
                                            WM_APP_HOTKEY_GUARD_CHANGED,
                                            WPARAM(0),
                                            LPARAM(0),
                                        );
                                    }
                                    other => {
                                        let cmd = match other {
                                            TrayAction::Open => WindowCommand::ShowOverlay,
                                            TrayAction::ResetPosition => {
                                                WindowCommand::ResetPosition
                                            }
                                            TrayAction::TogglePerfHud => {
                                                WindowCommand::TogglePerfHud
                                            }
                                            TrayAction::ReloadConfig => WindowCommand::ReloadConfig,
                                            TrayAction::Quit => WindowCommand::Quit,
                                            TrayAction::TogglePause => unreachable!(),
                                        };
                                        let is_quit = cmd == WindowCommand::Quit;
                                        callbacks.on_command(cmd);
                                        if is_quit {
                                            state.quit_requested.set(true);
                                        }
                                    }
                                }
                            }
                        }
                    }
                    PendingEvent::ForegroundChanged => {
                        self.sync_hotkey_guard();
                    }
                    PendingEvent::TaskbarCreated => {
                        if let Some(tray) = &self.tray {
                            tray.recreate("Guz");
                        }
                        self.sync_hotkey_guard();
                    }
                    PendingEvent::HotkeyTriggered => {
                        if is_hwnd_visible(self.hwnd) {
                            callbacks.on_command(WindowCommand::ToggleOverlay);
                        } else if state.manual_paused.get() {
                            // Manually paused via Game Mode.
                        } else {
                            let suppressed = {
                                let disabled = state.disabled_apps.borrow();
                                should_suppress_hotkey(
                                    self.hwnd,
                                    state.pause_in_fullscreen.get(),
                                    &disabled,
                                )
                                .is_some()
                            };
                            if suppressed {
                                self.sync_hotkey_guard();
                            } else {
                                callbacks.on_command(WindowCommand::ToggleOverlay);
                            }
                        }
                    }
                }
            }
        }
    }
}

impl Drop for WindowHost {
    fn drop(&mut self) {
        if let Some(hook) = self.fg_hook.take() {
            unsafe {
                let _ = UnhookWinEvent(hook);
            }
        }
        FOREGROUND_NOTIFY_HWND.store(0, Ordering::Release);
        if !self.state_ptr.is_null() {
            unsafe {
                (*self.state_ptr).hotkey.borrow_mut().unregister();
            }
        }
        self.tray.take();
        if self.clipboard_listener {
            unregister_clipboard_listener(self.hwnd);
            self.clipboard_listener = false;
        }
        if unsafe { IsWindow(Some(self.hwnd)).as_bool() } {
            unsafe {
                SetWindowLongPtrW(self.hwnd, GWLP_USERDATA, 0);
                let _ = DestroyWindow(self.hwnd);
            }
        }
        if !self.state_ptr.is_null() {
            unsafe {
                drop(Box::from_raw(self.state_ptr));
            }
            self.state_ptr = std::ptr::null_mut();
        }
    }
}

fn register_window_class(hinstance: HINSTANCE) {
    let cursor = unsafe { LoadCursorW(None, IDC_ARROW).unwrap_or_default() };
    let wc = WNDCLASSEXW {
        cbSize: std::mem::size_of::<WNDCLASSEXW>() as u32,
        style: CS_DBLCLKS,
        lpfnWndProc: Some(wndproc),
        cbClsExtra: 0,
        cbWndExtra: 0,
        hInstance: hinstance,
        hIcon: Default::default(),
        hCursor: cursor,
        hbrBackground: HBRUSH::default(),
        lpszMenuName: PCWSTR::null(),
        lpszClassName: WINDOW_CLASS_NAME,
        hIconSm: Default::default(),
    };
    unsafe {
        let _ = RegisterClassExW(&wc);
    }
}

unsafe fn host_state<'a>(hwnd: HWND) -> Option<&'a HostState> {
    let ptr = unsafe { GetWindowLongPtrW(hwnd, GWLP_USERDATA) as *const HostState };
    if ptr.is_null() {
        None
    } else {
        unsafe { Some(&*ptr) }
    }
}

#[inline]
fn key_down(vk: u16) -> bool {
    unsafe { (GetKeyState(vk as i32) as u16 & 0x8000) != 0 }
}

#[inline]
fn lparam_point_dp(lparam: LPARAM, dpi_scale: f32) -> (f32, f32) {
    let x_px = (lparam.0 & 0xFFFF) as i16 as f32;
    let y_px = ((lparam.0 >> 16) & 0xFFFF) as i16 as f32;
    let s = if dpi_scale > 0.01 { dpi_scale } else { 1.0 };
    (x_px / s, y_px / s)
}

unsafe extern "system" fn wndproc(
    hwnd: HWND,
    msg: u32,
    wparam: WPARAM,
    lparam: LPARAM,
) -> LRESULT {
    match msg {
        WM_NCCALCSIZE => return LRESULT(0),
        WM_NCHITTEST => return LRESULT(1), // HTCLIENT: keeps WS_CAPTION invisible & non-resizing
        WM_ERASEBKGND => return LRESULT(1),
        WM_PAINT => {
            unsafe {
                let _ = ValidateRect(Some(hwnd), None);
            }
            return LRESULT(0);
        }
        WM_DESTROY => {
            unsafe {
                PostQuitMessage(0);
            }
            return LRESULT(0);
        }
        _ => {}
    }

    let Some(state) = (unsafe { host_state(hwnd) }) else {
        return unsafe { DefWindowProcW(hwnd, msg, wparam, lparam) };
    };

    match msg {
        WM_CLOSE => {
            state.push(PendingEvent::Command(WindowCommand::Quit));
            LRESULT(0)
        }
        WM_QUERYENDSESSION => LRESULT(1),
        WM_ENDSESSION => {
            if wparam.0 != 0 {
                state.push(PendingEvent::Command(WindowCommand::Quit));
            }
            LRESULT(0)
        }
        WM_ACTIVATE => {
            let active_flag = (wparam.0 & 0xFFFF) as u32;
            if active_flag == WA_INACTIVE && !state.suppress_focus_hide.get() {
                state.push(PendingEvent::Command(WindowCommand::FocusLost));
            }
            LRESULT(0)
        }
        WM_HOTKEY => {
            if wparam.0 as i32 == HOTKEY_ID {
                state.push(PendingEvent::HotkeyTriggered);
            }
            LRESULT(0)
        }
        WM_APP_FOREGROUND_CHANGED => {
            state.push(PendingEvent::ForegroundChanged);
            LRESULT(0)
        }
        WM_APP_TOGGLE_OVERLAY => {
            state.push(PendingEvent::Command(WindowCommand::ToggleOverlay));
            LRESULT(0)
        }
        WM_APP_WAKE => {
            state.wake_anim.set(true);
            LRESULT(0)
        }
        WM_TIMER => {
            if wparam.0 == TIMER_PERF_HUD {
                state.push(PendingEvent::AppMessage(
                    WM_APP_PERF_HUD_TICK,
                    WPARAM(0),
                    LPARAM(0),
                ));
                return LRESULT(0);
            }
            if wparam.0 == TIMER_CARET_BLINK {
                state.push(PendingEvent::AppMessage(
                    WM_APP_CARET_BLINK,
                    WPARAM(0),
                    LPARAM(0),
                ));
                return LRESULT(0);
            }
            if wparam.0 == TIMER_IDLE_TRIM {
                unsafe {
                    let _ = KillTimer(Some(hwnd), TIMER_IDLE_TRIM);
                }
                state.push(PendingEvent::AppMessage(
                    WM_APP_IDLE_TRIM,
                    WPARAM(0),
                    LPARAM(0),
                ));
                return LRESULT(0);
            }
            unsafe { DefWindowProcW(hwnd, msg, wparam, lparam) }
        }
        WM_APP_TRAY_ICON => {
            let ev = (lparam.0 & 0xFFFF) as u32;
            if ev == windows::Win32::UI::WindowsAndMessaging::WM_LBUTTONUP
                || ev == WM_LBUTTONDBLCLK
            {
                state.push(PendingEvent::Command(WindowCommand::ToggleOverlay));
            } else if ev == WM_RBUTTONUP
                || ev == windows::Win32::UI::WindowsAndMessaging::WM_CONTEXTMENU
            {
                state.push(PendingEvent::OpenTrayMenu);
            }
            LRESULT(0)
        }
        WM_SETTINGCHANGE => {
            if is_immersive_color_set_change(lparam) {
                let dark = if state.follow_system_theme.get() {
                    system_is_dark()
                } else {
                    state.is_dark.get()
                };
                if dark != state.is_dark.get() {
                    state.is_dark.set(dark);
                    let acrylic = state.use_acrylic.get();
                    state.applied_backdrop.set(Some((dark, acrylic)));
                    apply_backdrop(hwnd, dark, acrylic);
                }
                state.push(PendingEvent::Command(WindowCommand::ThemeChanged(dark)));
            }
            LRESULT(0)
        }
        WM_DWMCOLORIZATIONCOLORCHANGED | WM_SYSCOLORCHANGE => {
            let dark = if state.follow_system_theme.get() {
                system_is_dark()
            } else {
                state.is_dark.get()
            };
            state.push(PendingEvent::Command(WindowCommand::ThemeChanged(dark)));
            LRESULT(0)
        }
        WM_DISPLAYCHANGE => {
            state.push(PendingEvent::Command(WindowCommand::DisplayChanged));
            LRESULT(0)
        }
        WM_DPICHANGED => {
            let new_dpi = (wparam.0 & 0xFFFF) as u32;
            let scale = if new_dpi >= 48 {
                new_dpi as f32 / 96.0
            } else {
                1.0
            };
            state.dpi_scale.set(scale);
            if lparam.0 != 0 {
                let suggested = unsafe { &*(lparam.0 as *const RECT) };
                unsafe {
                    let _ = SetWindowPos(
                        hwnd,
                        None,
                        suggested.left,
                        suggested.top,
                        suggested.right - suggested.left,
                        suggested.bottom - suggested.top,
                        SWP_NOZORDER | SWP_NOACTIVATE,
                    );
                }
            }
            state.push(PendingEvent::Command(WindowCommand::DisplayChanged));
            LRESULT(0)
        }
        WM_SIZE => {
            let w = (lparam.0 & 0xFFFF) as u32;
            let h = ((lparam.0 >> 16) & 0xFFFF) as u32;
            if w > 0 && h > 0 {
                state.push(PendingEvent::Resize(w, h, state.dpi_scale.get()));
            }
            LRESULT(0)
        }
        WM_CLIPBOARDUPDATE => {
            state.push(PendingEvent::Command(WindowCommand::ClipboardUpdated));
            LRESULT(0)
        }
        WM_MOUSEMOVE => {
            if let Some(mut drag) = state.drag.get() {
                let mut cur = POINT::default();
                if unsafe { GetCursorPos(&mut cur).is_ok() } {
                    let dx = cur.x - drag.start_cursor_x;
                    let dy = cur.y - drag.start_cursor_y;
                    if !drag.active && (dx.abs() >= 4 || dy.abs() >= 4) {
                        drag.active = true;
                        state.drag.set(Some(drag));
                    }
                    if drag.active {
                        unsafe {
                            if let Ok(c) = LoadCursorW(None, IDC_SIZEALL) {
                                SetCursor(Some(c));
                            }
                            let _ = SetWindowPos(
                                hwnd,
                                None,
                                drag.start_win_x + dx,
                                drag.start_win_y + dy,
                                0,
                                0,
                                SWP_NOSIZE | SWP_NOZORDER | SWP_NOACTIVATE,
                            );
                        }
                    }
                }
                return LRESULT(0);
            }
            let (x, y) = lparam_point_dp(lparam, state.dpi_scale.get());
            state.push(PendingEvent::MouseMove(x, y));
            LRESULT(0)
        }
        WM_LBUTTONDOWN => {
            let (x, y) = lparam_point_dp(lparam, state.dpi_scale.get());
            state.push(PendingEvent::MouseDown(x, y, false));
            LRESULT(0)
        }
        WM_LBUTTONDBLCLK => {
            let (x, y) = lparam_point_dp(lparam, state.dpi_scale.get());
            state.push(PendingEvent::MouseDown(x, y, true));
            LRESULT(0)
        }
        WM_LBUTTONUP => {
            if let Some(drag) = state.drag.take() {
                unsafe {
                    let _ = ReleaseCapture();
                    if let Ok(c) = LoadCursorW(None, IDC_ARROW) {
                        SetCursor(Some(c));
                    }
                }
                if drag.active {
                    let mut rc = RECT::default();
                    if unsafe { GetWindowRect(hwnd, &mut rc).is_ok() } {
                        state.push(PendingEvent::Command(WindowCommand::WindowMoved(
                            rc.left, rc.top,
                        )));
                    }
                    return LRESULT(0);
                }
            }
            state.push(PendingEvent::MouseUp);
            LRESULT(0)
        }
        WM_CAPTURECHANGED => {
            if let Some(drag) = state.drag.take()
                && drag.active
            {
                let mut rc = RECT::default();
                if unsafe { GetWindowRect(hwnd, &mut rc).is_ok() } {
                    state.push(PendingEvent::Command(WindowCommand::WindowMoved(
                        rc.left, rc.top,
                    )));
                }
            }
            LRESULT(0)
        }
        WM_MOUSEWHEEL => {
            let delta = ((wparam.0 >> 16) & 0xFFFF) as i16 as i32;
            state.push(PendingEvent::MouseWheel(delta));
            LRESULT(0)
        }
        WM_KEYDOWN | WM_SYSKEYDOWN => {
            let vk = (wparam.0 & 0xFFFF) as u16;
            let is_repeat = (lparam.0 & (1 << 30)) != 0;
            if vk == VK_RETURN.0 && is_repeat {
                return LRESULT(0);
            }
            let ctrl = key_down(VK_CONTROL.0);
            let shift = key_down(VK_SHIFT.0);
            let alt = key_down(VK_MENU.0);

            if handle_key(hwnd, state, vk, ctrl, shift, alt) {
                return LRESULT(0);
            }
            unsafe { DefWindowProcW(hwnd, msg, wparam, lparam) }
        }
        WM_KEYUP => {
            let vk = (wparam.0 & 0xFFFF) as u16;
            if vk == VK_RETURN.0 {
                state.push(PendingEvent::AppMessage(
                    WM_APP_ENTER_UP,
                    WPARAM(0),
                    LPARAM(0),
                ));
                return LRESULT(0);
            }
            unsafe { DefWindowProcW(hwnd, msg, wparam, lparam) }
        }
        WM_SYSCHAR => {
            // Suppress system beep when Alt shortcuts are handled directly.
            LRESULT(0)
        }
        WM_CHAR => {
            let ctrl = key_down(VK_CONTROL.0);
            let alt = key_down(VK_MENU.0);
            let ch = (wparam.0 & 0xFFFF) as u16;
            if state.settings_mode.get() && !ctrl && !alt && ch == b' ' as u16 {
                state.push(PendingEvent::AppMessage(
                    WM_APP_SETTINGS_SPACE,
                    WPARAM(0),
                    LPARAM(0),
                ));
                return LRESULT(0);
            }
            // Skip plain Ctrl+<key> control codes while keeping AltGr (Ctrl+Alt) printable chars.
            if !(ctrl && !alt) && state.input.borrow_mut().handle_wm_char(wparam) {
                state.push_query_changed();
            }
            LRESULT(0)
        }
        m if state.taskbar_created_msg != 0 && m == state.taskbar_created_msg => {
            state.push(PendingEvent::TaskbarCreated);
            LRESULT(0)
        }
        WM_IME_COMPOSITION => {
            if state
                .input
                .borrow_mut()
                .handle_ime_composition(hwnd, lparam)
            {
                state.push_query_changed();
            }
            unsafe { DefWindowProcW(hwnd, msg, wparam, lparam) }
        }
        m if m >= WM_APP => {
            state.push(PendingEvent::AppMessage(m, wparam, lparam));
            LRESULT(0)
        }
        _ => unsafe { DefWindowProcW(hwnd, msg, wparam, lparam) },
    }
}

fn handle_key(hwnd: HWND, state: &HostState, vk: u16, ctrl: bool, shift: bool, alt: bool) -> bool {
    const VK_A: u16 = b'A' as u16;
    const VK_1: u16 = b'1' as u16;
    const VK_7: u16 = b'7' as u16;
    const VK_C: u16 = b'C' as u16;
    const VK_O: u16 = b'O' as u16;
    const VK_P: u16 = b'P' as u16;
    const VK_V: u16 = b'V' as u16;
    const VK_X: u16 = b'X' as u16;
    const VK_Y: u16 = b'Y' as u16;
    const VK_Z: u16 = b'Z' as u16;

    if ctrl && shift {
        match vk {
            x if x == VK_RETURN.0 => {
                state.push(PendingEvent::Command(WindowCommand::ExecuteElevated));
                return true;
            }
            VK_C => {
                state.push(PendingEvent::Command(WindowCommand::ExecuteCopyPath));
                return true;
            }
            VK_P => {
                state.push(PendingEvent::Command(WindowCommand::TogglePerfHud));
                return true;
            }
            VK_Z => {
                if state.input.borrow_mut().redo() {
                    state.push_query_changed();
                }
                return true;
            }
            x if x == VK_TAB.0 => {
                state.push(PendingEvent::Command(WindowCommand::CycleCategory(-1)));
                return true;
            }
            x if x == VK_LEFT.0 => {
                if !state.prefer_horizontal_adjust.get() && !state.input.borrow().is_empty() {
                    if state.input.borrow_mut().move_word_left(true) {
                        state.push_query_changed();
                    }
                    return true;
                }
            }
            x if x == VK_RIGHT.0 => {
                if !state.prefer_horizontal_adjust.get() && !state.input.borrow().is_empty() {
                    if state.input.borrow_mut().move_word_right(true) {
                        state.push_query_changed();
                    }
                    return true;
                }
            }
            _ => {}
        }
    }

    if ctrl && !alt {
        match vk {
            VK_A => {
                if state.input.borrow_mut().select_all() {
                    state.push_query_changed();
                }
                return true;
            }
            VK_C => {
                let selected = state.input.borrow().selected_text().map(str::to_owned);
                if let Some(text) = selected {
                    let _ = ime::write_clipboard_text(hwnd, &text);
                    return true;
                }
                state.push(PendingEvent::Command(WindowCommand::ExecuteCopyPath));
                return true;
            }
            VK_X => {
                let selected = state.input.borrow().selected_text().map(str::to_owned);
                if let Some(text) = selected {
                    if ime::write_clipboard_text(hwnd, &text) {
                        if state.input.borrow_mut().delete_forward() {
                            state.push_query_changed();
                        }
                    }
                    return true;
                }
                return true;
            }
            VK_Z => {
                if state.input.borrow_mut().undo() {
                    state.push_query_changed();
                }
                return true;
            }
            VK_Y => {
                if state.input.borrow_mut().redo() {
                    state.push_query_changed();
                }
                return true;
            }
            VK_O => {
                state.push(PendingEvent::Command(WindowCommand::ExecuteReveal));
                return true;
            }
            x if x == VK_OEM_COMMA.0 => {
                state.push(PendingEvent::AppMessage(
                    WM_APP_OPEN_SETTINGS,
                    WPARAM(0),
                    LPARAM(0),
                ));
                return true;
            }
            VK_V => {
                if let Some(clip) = ime::read_clipboard_text(hwnd) {
                    if state.input.borrow_mut().insert_str(&clip) {
                        state.push_query_changed();
                    }
                }
                return true;
            }
            x if x == VK_BACK.0 => {
                if state.input.borrow_mut().delete_word_back() {
                    state.push_query_changed();
                }
                return true;
            }
            x if x == VK_DELETE.0 => {
                if state.input.borrow_mut().delete_word_forward() {
                    state.push_query_changed();
                }
                return true;
            }
            x if x == VK_TAB.0 => {
                state.push(PendingEvent::Command(WindowCommand::CycleCategory(1)));
                return true;
            }
            VK_1..=VK_7 => {
                let idx = (vk - VK_1) as usize;
                state.push(PendingEvent::AppMessage(
                    WM_APP_SELECT_CATEGORY,
                    WPARAM(idx),
                    LPARAM(0),
                ));
                return true;
            }
            x if x == VK_LEFT.0 => {
                if !state.prefer_horizontal_adjust.get() && !state.input.borrow().is_empty() {
                    if state.input.borrow_mut().move_word_left(shift) {
                        state.push_query_changed();
                    }
                } else {
                    state.push(PendingEvent::Command(WindowCommand::AdjustHorizontal(-1)));
                }
                return true;
            }
            x if x == VK_RIGHT.0 => {
                if !state.prefer_horizontal_adjust.get() && !state.input.borrow().is_empty() {
                    if state.input.borrow_mut().move_word_right(shift) {
                        state.push_query_changed();
                    }
                } else {
                    state.push(PendingEvent::Command(WindowCommand::AdjustHorizontal(1)));
                }
                return true;
            }
            _ => {}
        }
    }

    if alt && !ctrl {
        match vk {
            x if x == VK_LEFT.0 => {
                state.push(PendingEvent::Command(WindowCommand::AdjustHorizontal(-1)));
                return true;
            }
            x if x == VK_RIGHT.0 => {
                state.push(PendingEvent::Command(WindowCommand::AdjustHorizontal(1)));
                return true;
            }
            _ => {}
        }
    }

    match vk {
        x if x == VK_ESCAPE.0 => {
            state.push(PendingEvent::Command(WindowCommand::Escape));
            true
        }
        x if x == VK_TAB.0 => {
            if shift && !ctrl && !alt {
                state.push(PendingEvent::AppMessage(
                    WM_APP_SHIFT_TAB,
                    WPARAM(0),
                    LPARAM(0),
                ));
            } else {
                state.push(PendingEvent::Command(WindowCommand::ToggleActionDrawer));
            }
            true
        }
        x if x == VK_UP.0 => {
            state.push(PendingEvent::Command(WindowCommand::MoveSelection(-1)));
            true
        }
        x if x == VK_DOWN.0 => {
            state.push(PendingEvent::Command(WindowCommand::MoveSelection(1)));
            true
        }
        x if x == VK_PRIOR.0 => {
            state.push(PendingEvent::Command(WindowCommand::MoveSelection(-5)));
            true
        }
        x if x == VK_NEXT.0 => {
            state.push(PendingEvent::Command(WindowCommand::MoveSelection(5)));
            true
        }
        x if x == VK_RETURN.0 => {
            if ctrl {
                state.push(PendingEvent::Command(WindowCommand::ExecuteElevated));
            } else if shift {
                state.push(PendingEvent::AppMessage(
                    WM_APP_EXEC_SECONDARY,
                    WPARAM(0),
                    LPARAM(0),
                ));
            } else {
                state.push(PendingEvent::Command(WindowCommand::ExecutePrimary));
            }
            true
        }
        x if x == VK_BACK.0 => {
            if state.input.borrow_mut().backspace() {
                state.push_query_changed();
            }
            true
        }
        x if x == VK_DELETE.0 => {
            if state.input.borrow_mut().delete_forward() {
                state.push_query_changed();
            }
            true
        }
        x if x == VK_HOME.0 => {
            if state.input.borrow_mut().move_home(shift) {
                state.push_query_changed();
            }
            true
        }
        x if x == VK_END.0 => {
            if state.input.borrow_mut().move_end(shift) {
                state.push_query_changed();
            }
            true
        }
        x if x == VK_LEFT.0 => {
            if !shift && state.prefer_horizontal_adjust.get() {
                state.push(PendingEvent::Command(WindowCommand::AdjustHorizontal(-1)));
            } else {
                let is_empty = state.input.borrow().is_empty();
                if !shift && is_empty {
                    state.push(PendingEvent::Command(WindowCommand::CycleCategory(-1)));
                } else if !is_empty && state.input.borrow_mut().move_left(shift) {
                    state.push_query_changed();
                }
            }
            true
        }
        x if x == VK_RIGHT.0 => {
            if !shift && state.prefer_horizontal_adjust.get() {
                state.push(PendingEvent::Command(WindowCommand::AdjustHorizontal(1)));
            } else {
                let is_empty = state.input.borrow().is_empty();
                if !shift && is_empty {
                    state.push(PendingEvent::Command(WindowCommand::CycleCategory(1)));
                } else if !is_empty && state.input.borrow_mut().move_right(shift) {
                    state.push_query_changed();
                }
            }
            true
        }
        _ => false,
    }
}
