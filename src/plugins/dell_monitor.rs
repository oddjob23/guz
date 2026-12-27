//! Dell U3225QE & MCCS DDC/CI monitor controller + pure Win32 Easy Arrange tiling.
//!
//! Hardware-verified quirks (`DEL436F`, FW `0x4101`, MCCS `2.1`, AMD RX 580 DP HDR):
//! - `GetCapabilitiesStringLength` fails 100% of the time with `0xC0262589` / `0xC026258B`
//!   when DDPM is running or over DP HDR, so this module probes VCP codes directly with
//!   per-monitor mutex serialization, 50 ms minimum command spacing, and retry/backoff + jitter.
//! - VCP `0x60` (Input Source) returns `0x0F0F` (DP1 duplicated in high/low byte) with bogus
//!   `max = 0x0E`: reads are masked with `& 0xFF`, bogus max is ignored, and only the low byte
//!   is written (`DP 1 = 0x0F`, `TB4 / USB-C = 0x1B`, `HDMI 1 = 0x11`).
//! - Factory/reset codes (`0x04/0x05/0x06/0x08/0x0A/0xB0`) and undocumented Dell vendor codes
//!   (`0xE0..=0xFF`) are strictly blocked from automatic writes.

use crate::core::{
    ActionItem, ActionKind, BuiltinIcon, Category, ExecOutcome, IconRef, InlineControl,
    LauncherPlugin, LayoutOption, MonitorSnapshot, QueryCtx, ResultItem, UiMode,
    WM_APP_MONITOR_STATE,
};
use crate::settings::{MonitorProfileConfig, find_monitor_profile};
use std::ffi::c_void;
use std::mem::size_of;
use std::sync::atomic::{AtomicIsize, Ordering};
use std::sync::{Arc, Condvar, Mutex};
use std::thread::{self, JoinHandle};
use std::time::{Duration, Instant};
use windows::Win32::Devices::Display::{
    DestroyPhysicalMonitors, GetNumberOfPhysicalMonitorsFromHMONITOR,
    GetPhysicalMonitorsFromHMONITOR, GetVCPFeatureAndVCPFeatureReply, MC_VCP_CODE_TYPE,
    PHYSICAL_MONITOR, SetVCPFeature,
};
use windows::Win32::Foundation::{
    ERROR_SUCCESS, GetLastError, HWND, LPARAM, RECT, SetLastError, WPARAM,
};
use windows::Win32::Graphics::Dwm::{DWMWA_CLOAKED, DWMWA_EXTENDED_FRAME_BOUNDS, DwmGetWindowAttribute};
use windows::Win32::Graphics::Gdi::{
    DISPLAY_DEVICEW, EnumDisplayDevicesW, EnumDisplayMonitors, GetMonitorInfoW, HDC, HMONITOR,
    MONITOR_DEFAULTTONEAREST, MONITOR_DEFAULTTOPRIMARY, MONITORINFO, MONITORINFOEXW,
    MonitorFromWindow,
};

const EDD_GET_DEVICE_INTERFACE_NAME: u32 = 0x0000_0001;
use windows::Win32::System::Threading::GetCurrentProcessId;
use windows::Win32::UI::WindowsAndMessaging::{
    EnumWindows, GW_OWNER, GWL_EXSTYLE, GWL_STYLE, GetClassNameW, GetForegroundWindow, GetWindow,
    GetWindowLongW, GetWindowRect, GetWindowThreadProcessId, IsIconic, IsWindowVisible,
    PostMessageW, SET_WINDOW_POS_FLAGS, SW_RESTORE, SWP_NOACTIVATE, SWP_NOZORDER, SWP_SHOWWINDOW,
    SetWindowPos, ShowWindow, WS_EX_APPWINDOW, WS_EX_NOACTIVATE, WS_EX_TOOLWINDOW, WS_THICKFRAME,
};
use windows::core::{BOOL, PCWSTR};

const VCP_BRIGHTNESS: u8 = 0x10;
const VCP_CONTRAST: u8 = 0x12;
const VCP_COLOR_PRESET: u8 = 0x14;
const VCP_INPUT_SOURCE: u8 = 0x60;
const VCP_VOLUME: u8 = 0x62;
const VCP_SHARPNESS: u8 = 0x87;
const VCP_USAGE_HOURS: u8 = 0xC0;
const VCP_FIRMWARE: u8 = 0xC9;
const VCP_POWER_MODE: u8 = 0xD6;
const VCP_DISPLAY_MODE: u8 = 0xDC;
const VCP_MCCS_VERSION: u8 = 0xDF;
const VCP_DELL_KVM: u8 = 0xE7;

const BLOCKED_RESET_CODES: [u8; 6] = [0x04, 0x05, 0x06, 0x08, 0x0A, 0xB0];
const SLIDER_DEBOUNCE_MS: u64 = 60;
const TILE_GAP_PX: i32 = 8;

/// Built-in pure Win32 Easy Arrange layouts.
pub const EASY_ARRANGE_LAYOUTS: &[LayoutOption] = &[
    LayoutOption {
        id: "split-50-50",
        label: "50/50 Split",
        panes: &[(0.0, 0.0, 0.5, 1.0), (0.5, 0.0, 0.5, 1.0)],
    },
    LayoutOption {
        id: "three-col",
        label: "3-Column",
        panes: &[
            (0.0, 0.0, 1.0 / 3.0, 1.0),
            (1.0 / 3.0, 0.0, 1.0 / 3.0, 1.0),
            (2.0 / 3.0, 0.0, 1.0 / 3.0, 1.0),
        ],
    },
    LayoutOption {
        id: "focus-70-30",
        label: "70/30 Focus",
        panes: &[(0.0, 0.0, 0.7, 1.0), (0.7, 0.0, 0.3, 1.0)],
    },
    LayoutOption {
        id: "grid-2x2",
        label: "2×2 Grid",
        panes: &[
            (0.0, 0.0, 0.5, 0.5),
            (0.5, 0.0, 0.5, 0.5),
            (0.0, 0.5, 0.5, 0.5),
            (0.5, 0.5, 0.5, 0.5),
        ],
    },
];

/// RAII guard guaranteeing `DestroyPhysicalMonitors` runs on every exit path.
struct PhysicalMonitorGuard(Vec<PHYSICAL_MONITOR>);

impl Drop for PhysicalMonitorGuard {
    fn drop(&mut self) {
        if !self.0.is_empty() {
            unsafe {
                let _ = DestroyPhysicalMonitors(&self.0);
            }
        }
    }
}

#[derive(Default)]
struct PendingCommands {
    refresh: bool,
    brightness: Option<(i32, Instant)>,
    contrast: Option<(i32, Instant)>,
    volume: Option<(i32, Instant)>,
    input: Option<(usize, Instant)>,
    preset: Option<(usize, Instant)>,
    shutdown: bool,
}

impl PendingCommands {
    fn next_wait(&self) -> Option<Duration> {
        if self.shutdown || self.refresh {
            return Some(Duration::ZERO);
        }
        let now = Instant::now();
        let mut earliest: Option<Instant> = None;
        for slot in [self.brightness, self.contrast, self.volume] {
            if let Some((_, deadline)) = slot {
                earliest = Some(match earliest {
                    Some(prev) => prev.min(deadline),
                    None => deadline,
                });
            }
        }
        for slot in [self.input, self.preset] {
            if let Some((_, deadline)) = slot {
                earliest = Some(match earliest {
                    Some(prev) => prev.min(deadline),
                    None => deadline,
                });
            }
        }
        earliest.map(|d| d.saturating_duration_since(now))
    }
}

const OPTION_DEBOUNCE_MS: u64 = 150;
const PRESET_SETTLE_MS: u64 = 120;
const INPUT_SETTLE_MS: u64 = 180;

struct ReadyBatch {
    refresh: bool,
    brightness: Option<i32>,
    contrast: Option<i32>,
    volume: Option<i32>,
    input: Option<usize>,
    preset: Option<usize>,
    shutdown: bool,
}

#[derive(Default)]
struct TelemetryMeta {
    pnp_id: String,
    fw_c9: Option<u16>,
    usage_hours: Option<u32>,
    mccs_version: Option<String>,
    sharpness: Option<u32>,
    power_mode: Option<u32>,
    display_mode: Option<u32>,
}

pub struct DellMonitorPlugin {
    profiles: Vec<MonitorProfileConfig>,
    snapshot: Arc<Mutex<MonitorSnapshot>>,
    meta: Arc<Mutex<TelemetryMeta>>,
    profile: Arc<Mutex<MonitorProfileConfig>>,
    queue: Arc<(Mutex<PendingCommands>, Condvar)>,
    notify_hwnd: Arc<AtomicIsize>,
    probe_only: bool,
    worker: Mutex<Option<JoinHandle<()>>>,
}

impl DellMonitorPlugin {
    pub fn new(
        profiles: Vec<MonitorProfileConfig>,
        notify_hwnd_raw: isize,
        probe_only: bool,
    ) -> Self {
        Self::new_with_enabled(profiles, notify_hwnd_raw, probe_only, true)
    }

    pub fn new_with_enabled(
        profiles: Vec<MonitorProfileConfig>,
        notify_hwnd_raw: isize,
        probe_only: bool,
        start_worker: bool,
    ) -> Self {
        let initial_profile = find_monitor_profile(&profiles, "DEL436F")
            .cloned()
            .unwrap_or_else(MonitorProfileConfig::dell_u3225qe);

        let initial_snapshot = MonitorSnapshot {
            connected: false,
            model_name: format!("{} {}", initial_profile.vendor, initial_profile.model),
            status_text: if !start_worker {
                "Monitor plugin disabled".to_string()
            } else if probe_only {
                "Read-only probe pending…".to_string()
            } else {
                "Probing DDC/CI…".to_string()
            },
            brightness: 51,
            contrast: 75,
            volume: 50,
            active_input: 0,
            pending_input: None,
            inputs: initial_profile
                .inputs
                .iter()
                .map(|i| i.label.clone())
                .collect(),
            active_preset: 0,
            pending_preset: None,
            presets: initial_profile
                .presets
                .iter()
                .map(|p| p.label.clone())
                .collect(),
            active_kvm: 0,
            active_layout: 2,
        };

        let snapshot = Arc::new(Mutex::new(initial_snapshot));
        let meta = Arc::new(Mutex::new(TelemetryMeta::default()));
        let profile = Arc::new(Mutex::new(initial_profile));
        let queue = Arc::new((
            Mutex::new(PendingCommands {
                refresh: start_worker,
                ..Default::default()
            }),
            Condvar::new(),
        ));
        let notify_hwnd = Arc::new(AtomicIsize::new(notify_hwnd_raw));

        let plugin = Self {
            profiles,
            snapshot,
            meta,
            profile,
            queue,
            notify_hwnd,
            probe_only,
            worker: Mutex::new(None),
        };
        if start_worker {
            plugin.ensure_worker_started();
        }
        plugin
    }

    /// Starts the background DDC/CI worker thread lazily if not already running.
    pub fn ensure_worker_started(&self) {
        let Ok(mut slot) = self.worker.lock() else {
            return;
        };
        if slot.is_some() {
            return;
        }
        if let Ok(mut q) = self.queue.0.lock() {
            q.shutdown = false;
            q.refresh = true;
        }
        let profiles = self.profiles.clone();
        let snapshot = Arc::clone(&self.snapshot);
        let meta = Arc::clone(&self.meta);
        let profile = Arc::clone(&self.profile);
        let queue = Arc::clone(&self.queue);
        let notify_hwnd = Arc::clone(&self.notify_hwnd);
        let probe_only = self.probe_only;
        *slot = thread::Builder::new()
            .name("guz-ddc-worker".to_string())
            .spawn(move || {
                ddc_worker_loop(
                    profiles,
                    snapshot,
                    meta,
                    profile,
                    queue,
                    notify_hwnd,
                    probe_only,
                );
            })
            .ok();
    }

    pub fn set_notify_hwnd(&self, hwnd_raw: isize) {
        self.notify_hwnd.store(hwnd_raw, Ordering::Relaxed);
    }

    pub fn monitor_snapshot(&self) -> MonitorSnapshot {
        self.snapshot
            .lock()
            .map(|s| s.clone())
            .unwrap_or_default()
    }

    pub fn set_brightness(&self, v: i32) {
        let clamped = v.clamp(0, 100);
        if let Ok(mut s) = self.snapshot.lock() {
            s.brightness = clamped;
        }
        if self.probe_only {
            return;
        }
        let deadline = Instant::now() + Duration::from_millis(SLIDER_DEBOUNCE_MS);
        let (lock, cvar) = &*self.queue;
        if let Ok(mut q) = lock.lock() {
            q.brightness = Some((clamped, deadline));
            cvar.notify_one();
        }
    }

    pub fn set_contrast(&self, v: i32) {
        let clamped = v.clamp(0, 100);
        if let Ok(mut s) = self.snapshot.lock() {
            s.contrast = clamped;
        }
        if self.probe_only {
            return;
        }
        let deadline = Instant::now() + Duration::from_millis(SLIDER_DEBOUNCE_MS);
        let (lock, cvar) = &*self.queue;
        if let Ok(mut q) = lock.lock() {
            q.contrast = Some((clamped, deadline));
            cvar.notify_one();
        }
    }

    pub fn set_volume(&self, v: i32) {
        let clamped = v.clamp(0, 100);
        if let Ok(mut s) = self.snapshot.lock() {
            s.volume = clamped;
        }
        if self.probe_only {
            return;
        }
        let deadline = Instant::now() + Duration::from_millis(SLIDER_DEBOUNCE_MS);
        let (lock, cvar) = &*self.queue;
        if let Ok(mut q) = lock.lock() {
            q.volume = Some((clamped, deadline));
            cvar.notify_one();
        }
    }

    pub fn set_input(&self, idx: usize) {
        let label = self
            .snapshot
            .lock()
            .ok()
            .and_then(|mut s| {
                let lbl = s.inputs.get(idx)?.clone();
                if s.active_input == idx && s.pending_input.is_none() {
                    return None;
                }
                if self.probe_only {
                    s.pending_input = None;
                    s.status_text = format!("Read-only · cannot switch to {lbl}");
                    return None;
                }
                s.pending_input = Some(idx);
                s.status_text = format!("Applying {lbl}…");
                Some(lbl)
            });
        let Some(_lbl) = label else {
            post_monitor_state(self.notify_hwnd.load(Ordering::Relaxed));
            return;
        };
        let deadline = Instant::now() + Duration::from_millis(OPTION_DEBOUNCE_MS);
        let (lock, cvar) = &*self.queue;
        if let Ok(mut q) = lock.lock() {
            q.input = Some((idx, deadline));
            cvar.notify_one();
        }
        post_monitor_state(self.notify_hwnd.load(Ordering::Relaxed));
    }

    pub fn set_preset(&self, idx: usize) {
        let label = self
            .snapshot
            .lock()
            .ok()
            .and_then(|mut s| {
                let lbl = s.presets.get(idx)?.clone();
                if s.active_preset == idx && s.pending_preset.is_none() {
                    return None;
                }
                if self.probe_only {
                    s.pending_preset = None;
                    s.status_text = format!("Read-only · cannot switch to {lbl}");
                    return None;
                }
                s.pending_preset = Some(idx);
                s.status_text = format!("Applying {lbl}…");
                Some(lbl)
            });
        let Some(_lbl) = label else {
            post_monitor_state(self.notify_hwnd.load(Ordering::Relaxed));
            return;
        };
        let deadline = Instant::now() + Duration::from_millis(OPTION_DEBOUNCE_MS);
        let (lock, cvar) = &*self.queue;
        if let Ok(mut q) = lock.lock() {
            q.preset = Some((idx, deadline));
            cvar.notify_one();
        }
        post_monitor_state(self.notify_hwnd.load(Ordering::Relaxed));
    }

    /// Apply a pure Win32 Easy Arrange layout to visible top-level windows on the active monitor.
    pub fn apply_layout(&self, idx: usize) {
        let Some(layout) = EASY_ARRANGE_LAYOUTS.get(idx) else {
            return;
        };
        if let Ok(mut s) = self.snapshot.lock() {
            s.active_layout = idx;
        }
        apply_easy_arrange_layout(layout);
        post_monitor_state(self.notify_hwnd.load(Ordering::Relaxed));
    }

    /// Queue a non-blocking read-only DDC/CI state refresh.
    pub fn refresh(&self) {
        let (lock, cvar) = &*self.queue;
        if let Ok(mut q) = lock.lock() {
            q.refresh = true;
            cvar.notify_one();
        }
    }

    pub fn shutdown(&mut self) {
        self.shutdown_worker();
    }

    pub fn shutdown_worker(&self) {
        let (lock, cvar) = &*self.queue;
        if let Ok(mut q) = lock.lock() {
            q.shutdown = true;
            cvar.notify_one();
        }
        if let Ok(mut w) = self.worker.lock()
            && let Some(handle) = w.take()
        {
            let _ = handle.join();
        }
    }
}

impl Drop for DellMonitorPlugin {
    fn drop(&mut self) {
        self.shutdown_worker();
    }
}

impl LauncherPlugin for DellMonitorPlugin {
    fn id(&self) -> &'static str {
        "monitor"
    }

    fn name(&self) -> &'static str {
        "Monitor & Display Control"
    }

    fn description(&self) -> &'static str {
        "DDC/CI brightness, contrast, volume, inputs, presets, and Easy Arrange tiling"
    }

    fn category(&self) -> Category {
        Category::Monitor
    }

    fn prefix(&self) -> &'static str {
        "mon"
    }

    fn status_badge(&self) -> Option<String> {
        let s = self.monitor_snapshot();
        if s.connected {
            Some(format!("{} · {}%", s.model_name, s.brightness))
        } else {
            None
        }
    }

    fn query(&self, ctx: &QueryCtx<'_>, out: &mut Vec<ResultItem>) {
        let q = ctx.trimmed.to_ascii_lowercase();
        if q.is_empty() && ctx.active_category != Category::Monitor {
            return;
        }
        let snap = self.monitor_snapshot();
        let meta = self.meta.lock().map(|m| (m.pnp_id.clone(), m.fw_c9, m.usage_hours, m.mccs_version.clone())).unwrap_or_default();

        let mut common_meta = vec![("Monitor", snap.model_name.clone())];
        if !meta.0.is_empty() {
            common_meta.push(("PnP ID", meta.0));
        }
        if let Some(fw) = meta.1 {
            common_meta.push(("Firmware", format!("0x{fw:04X}")));
        }
        if let Some(hrs) = meta.2 {
            common_meta.push(("Usage", format!("{hrs} h")));
        }
        if let Some(mccs) = meta.3 {
            common_meta.push(("MCCS", mccs));
        }

        let match_score = |keys: &[&str], base: i32| -> i32 {
            if q.is_empty() {
                return base;
            }
            if keys.iter().any(|k| *k == q) {
                base + 80
            } else if keys.iter().any(|k| k.starts_with(&q)) {
                base + 40
            } else if keys.iter().any(|k| k.contains(&q)) {
                base
            } else {
                0
            }
        };

        let s = match_score(&["brightness", "bright", "luminance", "dim", "mon", "monitor", "dell"], 860);
        if s > 0 {
            out.push(ResultItem {
                id: "mon:brightness".to_string(),
                plugin_id: self.id(),
                category: Category::Monitor,
                title: "Brightness".to_string(),
                subtitle: format!("{} · {}% (VCP 0x10)", snap.model_name, snap.brightness),
                score: s,
                icon: IconRef::Builtin(BuiltinIcon::Monitor),
                shortcut_hint: Some("← / →"),
                badge: Some(format!("{}%", snap.brightness)),
                inline_control: Some(InlineControl::Slider {
                    min: 0,
                    max: 100,
                    value: snap.brightness,
                    step: 5,
                    unit: "%",
                }),
                preview_meta: common_meta.clone(),
                actions: vec![
                    ActionItem {
                        label: "Open Monitor Deck",
                        shortcut: "↵",
                        kind: ActionKind::Primary,
                        badge: None,
                        icon: BuiltinIcon::Monitor,
                    },
                    ActionItem {
                        label: "Increase +5%",
                        shortcut: "→",
                        kind: ActionKind::Adjust(5),
                        badge: None,
                        icon: BuiltinIcon::Monitor,
                    },
                    ActionItem {
                        label: "Decrease -5%",
                        shortcut: "←",
                        kind: ActionKind::Adjust(-5),
                        badge: None,
                        icon: BuiltinIcon::Monitor,
                    },
                ],
            });
        }

        let s = match_score(&["contrast", "mon", "monitor", "dell"], 850);
        if s > 0 {
            out.push(ResultItem {
                id: "mon:contrast".to_string(),
                plugin_id: self.id(),
                category: Category::Monitor,
                title: "Contrast".to_string(),
                subtitle: format!("{} · {}% (VCP 0x12)", snap.model_name, snap.contrast),
                score: s,
                icon: IconRef::Builtin(BuiltinIcon::Monitor),
                shortcut_hint: Some("← / →"),
                badge: Some(format!("{}%", snap.contrast)),
                inline_control: Some(InlineControl::Slider {
                    min: 0,
                    max: 100,
                    value: snap.contrast,
                    step: 5,
                    unit: "%",
                }),
                preview_meta: common_meta.clone(),
                actions: vec![
                    ActionItem {
                        label: "Increase +5%",
                        shortcut: "→",
                        kind: ActionKind::Adjust(5),
                        badge: None,
                        icon: BuiltinIcon::Monitor,
                    },
                    ActionItem {
                        label: "Decrease -5%",
                        shortcut: "←",
                        kind: ActionKind::Adjust(-5),
                        badge: None,
                        icon: BuiltinIcon::Monitor,
                    },
                ],
            });
        }

        let s = match_score(&["volume", "audio", "speaker", "line-out", "mon", "monitor", "dell"], 840);
        if s > 0 {
            out.push(ResultItem {
                id: "mon:volume".to_string(),
                plugin_id: self.id(),
                category: Category::Monitor,
                title: "Monitor Volume".to_string(),
                subtitle: format!("3.5 mm line-out · {}% (VCP 0x62)", snap.volume),
                score: s,
                icon: IconRef::Builtin(BuiltinIcon::Audio),
                shortcut_hint: Some("← / →"),
                badge: Some(format!("{}%", snap.volume)),
                inline_control: Some(InlineControl::Slider {
                    min: 0,
                    max: 100,
                    value: snap.volume,
                    step: 5,
                    unit: "%",
                }),
                preview_meta: common_meta.clone(),
                actions: vec![
                    ActionItem {
                        label: "Volume +5%",
                        shortcut: "→",
                        kind: ActionKind::Adjust(5),
                        badge: None,
                        icon: BuiltinIcon::Audio,
                    },
                    ActionItem {
                        label: "Volume -5%",
                        shortcut: "←",
                        kind: ActionKind::Adjust(-5),
                        badge: None,
                        icon: BuiltinIcon::Audio,
                    },
                ],
            });
        }

        let s = match_score(&["input", "source", "dp", "hdmi", "usb-c", "tb4", "thunderbolt", "mon", "monitor", "dell"], 830);
        if s > 0 {
            let active_label = snap
                .inputs
                .get(snap.active_input)
                .cloned()
                .unwrap_or_else(|| "DP 1".to_string());
            out.push(ResultItem {
                id: "mon:input".to_string(),
                plugin_id: self.id(),
                category: Category::Monitor,
                title: "Input Source".to_string(),
                subtitle: format!("Active: {active_label} (VCP 0x60)"),
                score: s,
                icon: IconRef::Builtin(BuiltinIcon::Monitor),
                shortcut_hint: Some("← / →"),
                badge: Some(active_label),
                inline_control: Some(InlineControl::Segmented {
                    options: snap.inputs.clone(),
                    active_index: snap.active_input,
                }),
                preview_meta: common_meta.clone(),
                actions: snap
                    .inputs
                    .iter()
                    .enumerate()
                    .map(|(idx, label)| ActionItem {
                        label: leak_static_input_label(idx, label),
                        shortcut: "",
                        kind: ActionKind::SelectOption(idx),
                        badge: (idx == snap.active_input).then(|| "Active".to_string()),
                        icon: BuiltinIcon::Monitor,
                    })
                    .collect(),
            });
        }

        let s = match_score(&["preset", "color", "srgb", "p3", "movie", "standard", "mon", "monitor", "dell"], 820);
        if s > 0 {
            let active_preset = snap
                .presets
                .get(snap.active_preset)
                .cloned()
                .unwrap_or_else(|| "Standard".to_string());
            out.push(ResultItem {
                id: "mon:preset".to_string(),
                plugin_id: self.id(),
                category: Category::Monitor,
                title: "Color Preset".to_string(),
                subtitle: format!("Active: {active_preset} (VCP 0x14)"),
                score: s,
                icon: IconRef::Builtin(BuiltinIcon::Monitor),
                shortcut_hint: Some("← / →"),
                badge: Some(active_preset),
                inline_control: Some(InlineControl::Segmented {
                    options: snap.presets.clone(),
                    active_index: snap.active_preset,
                }),
                preview_meta: common_meta.clone(),
                actions: vec![ActionItem {
                    label: "Open Monitor Deck",
                    shortcut: "↵",
                    kind: ActionKind::Primary,
                    badge: None,
                    icon: BuiltinIcon::Monitor,
                }],
            });
        }

        let s = match_score(&["layout", "tile", "arrange", "easy arrange", "split", "grid", "window", "mon", "monitor"], 810);
        if s > 0 {
            out.push(ResultItem {
                id: "mon:layout".to_string(),
                plugin_id: self.id(),
                category: Category::Monitor,
                title: "Easy Arrange Layouts".to_string(),
                subtitle: "Tile visible windows on the active monitor".to_string(),
                score: s,
                icon: IconRef::Builtin(BuiltinIcon::Window),
                shortcut_hint: Some("↵ Tile"),
                badge: EASY_ARRANGE_LAYOUTS
                    .get(snap.active_layout)
                    .map(|l| l.label.to_string()),
                inline_control: Some(InlineControl::LayoutGrid {
                    layouts: EASY_ARRANGE_LAYOUTS.to_vec(),
                    active_index: snap.active_layout,
                }),
                preview_meta: common_meta.clone(),
                actions: EASY_ARRANGE_LAYOUTS
                    .iter()
                    .enumerate()
                    .map(|(idx, l)| ActionItem {
                        label: l.label,
                        shortcut: "",
                        kind: ActionKind::SelectOption(idx),
                        badge: (idx == snap.active_layout).then(|| "Last".to_string()),
                        icon: BuiltinIcon::Window,
                    })
                    .collect(),
            });
        }

        let s = match_score(&["panel", "deck", "control", "dell", "mon", "monitor"], 800);
        if s > 0 {
            out.push(ResultItem {
                id: "mon:panel".to_string(),
                plugin_id: self.id(),
                category: Category::Monitor,
                title: "Open Monitor Control Deck".to_string(),
                subtitle: snap.status_text.clone(),
                score: s,
                icon: IconRef::Builtin(BuiltinIcon::Monitor),
                shortcut_hint: Some("↵ Open"),
                badge: Some(if snap.connected { "Live" } else { "Offline" }.to_string()),
                inline_control: None,
                preview_meta: common_meta,
                actions: vec![
                    ActionItem {
                        label: "Open Deck",
                        shortcut: "↵",
                        kind: ActionKind::Primary,
                        badge: None,
                        icon: BuiltinIcon::Monitor,
                    },
                    ActionItem {
                        label: "Refresh DDC/CI",
                        shortcut: "Shift+↵",
                        kind: ActionKind::Secondary,
                        badge: None,
                        icon: BuiltinIcon::Monitor,
                    },
                ],
            });
        }
    }

    fn execute(&self, item_id: &str, action: ActionKind) -> ExecOutcome {
        let snap = self.monitor_snapshot();
        match (item_id, action) {
            ("mon:brightness", ActionKind::Adjust(delta)) => {
                self.set_brightness(snap.brightness + delta);
                ExecOutcome::KeepOpen { toast: None }
            }
            ("mon:contrast", ActionKind::Adjust(delta)) => {
                self.set_contrast(snap.contrast + delta);
                ExecOutcome::KeepOpen { toast: None }
            }
            ("mon:volume", ActionKind::Adjust(delta)) => {
                self.set_volume(snap.volume + delta);
                ExecOutcome::KeepOpen { toast: None }
            }
            ("mon:input", ActionKind::SelectOption(idx)) => {
                self.set_input(idx);
                let label = snap.inputs.get(idx).cloned().unwrap_or_default();
                ExecOutcome::KeepOpen {
                    toast: Some(format!("Switching input to {label}")),
                }
            }
            ("mon:input", ActionKind::Adjust(delta)) if !snap.inputs.is_empty() => {
                let len = snap.inputs.len() as i32;
                let next = (snap.active_input as i32 + delta.signum()).rem_euclid(len) as usize;
                self.set_input(next);
                ExecOutcome::KeepOpen { toast: None }
            }
            ("mon:preset", ActionKind::SelectOption(idx)) => {
                self.set_preset(idx);
                let label = snap.presets.get(idx).cloned().unwrap_or_default();
                ExecOutcome::KeepOpen {
                    toast: Some(format!("Setting preset to {label}")),
                }
            }
            ("mon:preset", ActionKind::Adjust(delta)) if !snap.presets.is_empty() => {
                let len = snap.presets.len() as i32;
                let next = (snap.active_preset as i32 + delta.signum()).rem_euclid(len) as usize;
                self.set_preset(next);
                ExecOutcome::KeepOpen { toast: None }
            }
            ("mon:layout", ActionKind::SelectOption(idx)) => {
                self.apply_layout(idx);
                let label = EASY_ARRANGE_LAYOUTS
                    .get(idx)
                    .map(|l| l.label)
                    .unwrap_or("Layout");
                ExecOutcome::KeepOpen {
                    toast: Some(format!("Applied {label} layout")),
                }
            }
            ("mon:layout", ActionKind::Primary) => {
                self.apply_layout(snap.active_layout);
                ExecOutcome::KeepOpen {
                    toast: Some("Applied Easy Arrange layout".to_string()),
                }
            }
            ("mon:panel", ActionKind::Secondary) => {
                self.refresh();
                ExecOutcome::KeepOpen {
                    toast: Some("Refreshing DDC/CI monitor state…".to_string()),
                }
            }
            ("mon:panel" | "mon:brightness" | "mon:contrast" | "mon:volume", ActionKind::Primary) => {
                ExecOutcome::SwitchMode(UiMode::MonitorControl)
            }
            ("mon:refresh", _) => {
                self.refresh();
                ExecOutcome::KeepOpen {
                    toast: Some("Refreshing DDC/CI monitor state…".to_string()),
                }
            }
            _ => ExecOutcome::KeepOpen { toast: None },
        }
    }

    fn shutdown(&self) {
        self.shutdown_worker();
    }
}

/// Maps dynamic input index cleanly to static labels without leaking heap strings.
fn leak_static_input_label(idx: usize, label: &str) -> &'static str {
    let lower = label.to_ascii_lowercase();
    if lower.contains("dp 1") || lower == "dp1" {
        "Switch to DP 1"
    } else if lower.contains("tb4") || lower.contains("usb-c") {
        "Switch to TB4 / USB-C"
    } else if lower.contains("hdmi 1") || lower == "hdmi1" {
        "Switch to HDMI 1"
    } else {
        match idx {
            0 => "Switch to Input 1",
            1 => "Switch to Input 2",
            2 => "Switch to Input 3",
            _ => "Switch Input",
        }
    }
}

// ---------------------------------------------------------------------------
// Central DDC/CI safety gate (NEVER auto-write resets or undocumented 0xE0..0xFF)
// ---------------------------------------------------------------------------

fn is_write_allowed(code: u8, profile: &MonitorProfileConfig, probe_only: bool) -> bool {
    if probe_only {
        return false;
    }
    if BLOCKED_RESET_CODES.contains(&code) {
        return false;
    }
    if code >= 0xE0 {
        return code == VCP_DELL_KVM && profile.allow_experimental_kvm;
    }
    matches!(
        code,
        VCP_BRIGHTNESS | VCP_CONTRAST | VCP_COLOR_PRESET | VCP_INPUT_SOURCE | VCP_VOLUME | VCP_SHARPNESS
    )
}

// ---------------------------------------------------------------------------
// Background DDC/CI worker thread (serialized, spaced, retried, coalesced)
// ---------------------------------------------------------------------------

struct DiscoveredMonitor {
    guard: PhysicalMonitorGuard,
    hphys: windows::Win32::Foundation::HANDLE,
    pnp_id: String,
    friendly_name: String,
}

fn ddc_worker_loop(
    profiles: Vec<MonitorProfileConfig>,
    snapshot: Arc<Mutex<MonitorSnapshot>>,
    meta: Arc<Mutex<TelemetryMeta>>,
    active_profile: Arc<Mutex<MonitorProfileConfig>>,
    queue: Arc<(Mutex<PendingCommands>, Condvar)>,
    notify_hwnd: Arc<AtomicIsize>,
    probe_only: bool,
) {
    let mut last_io: Option<Instant> = None;

    loop {
        let batch = {
            let (lock, cvar) = &*queue;
            let Ok(mut q) = lock.lock() else {
                return;
            };
            loop {
                match q.next_wait() {
                    Some(wait) if wait.is_zero() => break,
                    Some(wait) => {
                        let Ok((guard, _)) = cvar.wait_timeout(q, wait) else {
                            return;
                        };
                        q = guard;
                    }
                    None => {
                        let Ok(guard) = cvar.wait(q) else {
                            return;
                        };
                        q = guard;
                    }
                }
            }

            if q.shutdown {
                return;
            }

            let now = Instant::now();
            let take_due_i32 = |slot: &mut Option<(i32, Instant)>| -> Option<i32> {
                if let Some((v, deadline)) = *slot
                    && deadline <= now
                {
                    *slot = None;
                    Some(v)
                } else {
                    None
                }
            };
            let take_due_usize = |slot: &mut Option<(usize, Instant)>| -> Option<usize> {
                if let Some((v, deadline)) = *slot
                    && deadline <= now
                {
                    *slot = None;
                    Some(v)
                } else {
                    None
                }
            };

            let refresh = std::mem::take(&mut q.refresh);
            let brightness = take_due_i32(&mut q.brightness);
            let contrast = take_due_i32(&mut q.contrast);
            let volume = take_due_i32(&mut q.volume);
            let input = take_due_usize(&mut q.input);
            let preset = take_due_usize(&mut q.preset);
            ReadyBatch {
                refresh,
                brightness,
                contrast,
                volume,
                input,
                preset,
                shutdown: q.shutdown,
            }
        };

        if batch.shutdown {
            return;
        }
        if !batch.refresh
            && batch.brightness.is_none()
            && batch.contrast.is_none()
            && batch.volume.is_none()
            && batch.input.is_none()
            && batch.preset.is_none()
        {
            continue;
        }

        let Some(mon) = discover_target_monitor(&profiles) else {
            if let Ok(mut s) = snapshot.lock() {
                s.connected = false;
                s.model_name = "External Display".to_string();
                s.pending_input = None;
                s.pending_preset = None;
                s.status_text = "No DDC/CI monitor detected".to_string();
            }
            post_monitor_state(notify_hwnd.load(Ordering::Relaxed));
            continue;
        };

        let prof = find_monitor_profile(&profiles, &mon.pnp_id)
            .cloned()
            .unwrap_or_else(|| {
                if mon.pnp_id.eq_ignore_ascii_case("DEL436F") {
                    MonitorProfileConfig::dell_u3225qe()
                } else {
                    // Use standard MCCS fallback only; never push Dell-specific VCP codes to other displays.
                    MonitorProfileConfig {
                        pnp_id: mon.pnp_id.clone(),
                        vendor: String::new(),
                        model: mon.friendly_name.clone(),
                        verified_firmware_c9: Vec::new(),
                        quirks: Default::default(),
                        inputs: Vec::new(),
                        presets: Vec::new(),
                        allow_experimental_kvm: false,
                        allow_experimental_pbp: false,
                    }
                }
            });

        if let Ok(mut ap) = active_profile.lock() {
            *ap = prof.clone();
        }

        // Targeted read-before-write updates with confirm-before-highlight (no 11-VCP storm!).
        if batch.refresh {
            probe_and_publish(&mon, &prof, &snapshot, &meta, probe_only, None, &mut last_io);
            post_monitor_state(notify_hwnd.load(Ordering::Relaxed));
        }

        if !probe_only {
            if let Some(target) = batch.brightness {
                let res = write_continuous_safe(mon.hphys, VCP_BRIGHTNESS, target as u32, &prof, probe_only, &mut last_io);
                if let Ok(mut s) = snapshot.lock() {
                    match res {
                        Ok(()) => {
                            s.connected = true;
                            s.brightness = target;
                            s.status_text = format!("Brightness · {target}%");
                        }
                        Err(e) => s.status_text = format!("Brightness failed (0x{e:08X})"),
                    }
                }
                post_monitor_state(notify_hwnd.load(Ordering::Relaxed));
            }
            if let Some(target) = batch.contrast {
                let res = write_continuous_safe(mon.hphys, VCP_CONTRAST, target as u32, &prof, probe_only, &mut last_io);
                if let Ok(mut s) = snapshot.lock() {
                    match res {
                        Ok(()) => {
                            s.connected = true;
                            s.contrast = target;
                            s.status_text = format!("Contrast · {target}%");
                        }
                        Err(e) => s.status_text = format!("Contrast failed (0x{e:08X})"),
                    }
                }
                post_monitor_state(notify_hwnd.load(Ordering::Relaxed));
            }
            if let Some(target) = batch.volume {
                let res = write_continuous_safe(mon.hphys, VCP_VOLUME, target as u32, &prof, probe_only, &mut last_io);
                if let Ok(mut s) = snapshot.lock() {
                    match res {
                        Ok(()) => {
                            s.connected = true;
                            s.volume = target;
                            s.status_text = format!("Volume · {target}%");
                        }
                        Err(e) => s.status_text = format!("Volume failed (0x{e:08X})"),
                    }
                }
                post_monitor_state(notify_hwnd.load(Ordering::Relaxed));
            }
            if let Some(idx) = batch.preset
                && let Some(entry) = prof.presets.get(idx)
            {
                let res = write_preset_safe(mon.hphys, entry.code as u32, &prof, probe_only, &mut last_io);
                let mut confirmed_idx: Option<usize> = None;
                let status_msg = match res {
                    Ok(()) => {
                        thread::sleep(Duration::from_millis(PRESET_SETTLE_MS));
                        match read_vcp_with_retry(mon.hphys, VCP_COLOR_PRESET, &prof, &mut last_io) {
                            Ok((cur, _)) => {
                                if let Some(pos) = prof.presets.iter().position(|p| p.code as u32 == cur) {
                                    confirmed_idx = Some(pos);
                                    format!("Applied {}", prof.presets[pos].label)
                                } else {
                                    confirmed_idx = Some(idx);
                                    format!("Applied {}", entry.label)
                                }
                            }
                            Err(_) => {
                                confirmed_idx = Some(idx);
                                format!("Applied {} (unconfirmed)", entry.label)
                            }
                        }
                    }
                    Err(e) => format!("Preset failed (0x{e:08X})"),
                };
                let still_pending_other = queue.0.lock().ok().and_then(|q| q.preset).is_some();
                if let Ok(mut s) = snapshot.lock() {
                    if let Some(ci) = confirmed_idx {
                        s.connected = true;
                        s.active_preset = ci;
                    }
                    if !still_pending_other {
                        s.pending_preset = None;
                    }
                    s.status_text = status_msg;
                }
                post_monitor_state(notify_hwnd.load(Ordering::Relaxed));
            }
            if let Some(idx) = batch.input
                && let Some(entry) = prof.inputs.get(idx)
            {
                let code_val = (entry.code & 0xFF) as u32;
                let res = write_input_safe(mon.hphys, code_val, &prof, probe_only, &mut last_io);
                let mut confirmed_idx: Option<usize> = None;
                let status_msg = match res {
                    Ok(()) => {
                        thread::sleep(Duration::from_millis(INPUT_SETTLE_MS));
                        match read_vcp_with_retry(mon.hphys, VCP_INPUT_SOURCE, &prof, &mut last_io) {
                            Ok((raw_cur, _)) => {
                                let cur = if prof.quirks.mask_vcp_60_low_byte {
                                    raw_cur & 0xFF
                                } else {
                                    raw_cur
                                };
                                if let Some(pos) = prof.inputs.iter().position(|i| i.code as u32 == cur) {
                                    confirmed_idx = Some(pos);
                                    format!("Switched to {}", prof.inputs[pos].label)
                                } else {
                                    confirmed_idx = Some(idx);
                                    format!("Switched to {}", entry.label)
                                }
                            }
                            Err(_) => {
                                confirmed_idx = Some(idx);
                                format!("Switched to {} (unconfirmed)", entry.label)
                            }
                        }
                    }
                    Err(e) => format!("Input failed (0x{e:08X})"),
                };
                let still_pending_other = queue.0.lock().ok().and_then(|q| q.input).is_some();
                if let Ok(mut s) = snapshot.lock() {
                    if let Some(ci) = confirmed_idx {
                        s.connected = true;
                        s.active_input = ci;
                    }
                    if !still_pending_other {
                        s.pending_input = None;
                    }
                    s.status_text = status_msg;
                }
                post_monitor_state(notify_hwnd.load(Ordering::Relaxed));
            }
        }

        // PhysicalMonitorGuard drops at end of loop iteration, freeing handles immediately.
        let _ = mon.guard;
    }
}

fn probe_and_publish(
    mon: &DiscoveredMonitor,
    prof: &MonitorProfileConfig,
    snapshot: &Mutex<MonitorSnapshot>,
    meta: &Mutex<TelemetryMeta>,
    probe_only: bool,
    last_write_err: Option<u32>,
    last_io: &mut Option<Instant>,
) {
    // Direct VCP probing (skips `GetCapabilitiesStringLength`, which fails on RX 580 DP HDR).
    let br = read_vcp_with_retry(mon.hphys, VCP_BRIGHTNESS, prof, last_io);
    let ct = read_vcp_with_retry(mon.hphys, VCP_CONTRAST, prof, last_io);
    let vol = read_vcp_with_retry(mon.hphys, VCP_VOLUME, prof, last_io);
    let inp = read_vcp_with_retry(mon.hphys, VCP_INPUT_SOURCE, prof, last_io);
    let pre = read_vcp_with_retry(mon.hphys, VCP_COLOR_PRESET, prof, last_io);
    let shp = read_vcp_with_retry(mon.hphys, VCP_SHARPNESS, prof, last_io);
    let pwr = read_vcp_with_retry(mon.hphys, VCP_POWER_MODE, prof, last_io);
    let dmode = read_vcp_with_retry(mon.hphys, VCP_DISPLAY_MODE, prof, last_io);
    let usage = read_vcp_with_retry(mon.hphys, VCP_USAGE_HOURS, prof, last_io);
    let fw = read_vcp_with_retry(mon.hphys, VCP_FIRMWARE, prof, last_io);
    let mccs = read_vcp_with_retry(mon.hphys, VCP_MCCS_VERSION, prof, last_io);

    let any_ok = br.is_ok() || ct.is_ok() || vol.is_ok() || inp.is_ok();

    if let Ok(mut m) = meta.lock() {
        m.pnp_id = mon.pnp_id.clone();
        m.fw_c9 = fw.ok().map(|(c, _)| c as u16);
        m.usage_hours = usage.ok().map(|(c, _)| c);
        m.mccs_version = mccs.ok().map(|(c, _)| format!("{}.{}", (c >> 8) & 0xFF, c & 0xFF));
        m.sharpness = shp.ok().map(|(c, _)| c);
        m.power_mode = pwr.ok().map(|(c, _)| c);
        m.display_mode = dmode.ok().map(|(c, _)| c);
    }

    if let Ok(mut s) = snapshot.lock() {
        s.connected = any_ok;
        s.model_name = if !prof.vendor.is_empty() {
            format!("{} {}", prof.vendor, prof.model)
        } else {
            mon.friendly_name.clone()
        };
        s.inputs = prof.inputs.iter().map(|i| i.label.clone()).collect();
        s.presets = prof.presets.iter().map(|p| p.label.clone()).collect();

        if let Ok((cur, max)) = br {
            let cap = if max > 0 { max } else { 100 };
            s.brightness = cur.min(cap) as i32;
        }
        if let Ok((cur, max)) = ct {
            let cap = if max > 0 { max } else { 100 };
            s.contrast = cur.min(cap) as i32;
        }
        if let Ok((cur, max)) = vol {
            let cap = if max > 0 { max } else { 100 };
            s.volume = cur.min(cap) as i32;
        }
        if let Ok((raw_cur, _)) = inp {
            // Apply Dell U3225QE quirk: `0x0F0F` -> `0x0F`, ignoring bogus `max = 0x0E`.
            let cur = if prof.quirks.mask_vcp_60_low_byte {
                raw_cur & 0xFF
            } else {
                raw_cur
            };
            if let Some(pos) = prof.inputs.iter().position(|i| i.code as u32 == cur) {
                s.active_input = pos;
            }
        }
        if let Ok((cur, _)) = pre
            && let Some(pos) = prof.presets.iter().position(|p| p.code as u32 == cur)
        {
            s.active_preset = pos;
        }

        s.status_text = if !any_ok {
            "DDC/CI busy or disabled (check OSD)".to_string()
        } else if let Some(err) = last_write_err {
            format!("Write retry exhausted (0x{err:08X})")
        } else if probe_only {
            match (fw.ok(), usage.ok()) {
                (Some((f, _)), Some((u, _))) => format!("Read-only · FW 0x{f:04X} · {u} h"),
                _ => "Read-only DDC/CI active".to_string(),
            }
        } else {
            match (fw.ok(), mccs.ok()) {
                (Some((f, _)), Some((v, _))) => {
                    format!(
                        "DDC/CI Live · FW 0x{f:04X} · MCCS {}.{}",
                        (v >> 8) & 0xFF,
                        v & 0xFF
                    )
                }
                _ => "DDC/CI Live".to_string(),
            }
        };
    }
}

fn wait_spacing(prof: &MonitorProfileConfig, last_io: &mut Option<Instant>) {
    let min_gap = Duration::from_millis(prof.quirks.min_command_spacing_ms.max(50));
    if let Some(prev) = *last_io {
        let elapsed = prev.elapsed();
        if elapsed < min_gap {
            thread::sleep(min_gap - elapsed);
        }
    }
    *last_io = Some(Instant::now());
}

fn read_vcp_with_retry(
    hphys: windows::Win32::Foundation::HANDLE,
    code: u8,
    prof: &MonitorProfileConfig,
    last_io: &mut Option<Instant>,
) -> Result<(u32, u32), u32> {
    let max_retries = prof.quirks.max_retries.max(1);
    let mut last_err = 0u32;

    for attempt in 0..=max_retries {
        wait_spacing(prof, last_io);
        let mut cur: u32 = 0;
        let mut max: u32 = 0;
        let mut vct = MC_VCP_CODE_TYPE(0);
        let ok = unsafe {
            SetLastError(ERROR_SUCCESS);
            GetVCPFeatureAndVCPFeatureReply(hphys, code, Some(&mut vct), &mut cur, Some(&mut max))
        };
        if ok != 0 {
            return Ok((cur, max));
        }
        let err = unsafe { GetLastError().0 };
        last_err = err;
        let retryable = err == 0xC026_2589
            || err == 0xC026_258B
            || prof.quirks.retry_on_errors.contains(&err);
        if !retryable || attempt == max_retries {
            break;
        }
        // Exponential backoff + deterministic lightweight jitter.
        let base_ms = 60u64 << attempt.min(2);
        let jitter_ms = (attempt as u64 * 17 + code as u64 * 7) % 29;
        thread::sleep(Duration::from_millis(base_ms + jitter_ms));
    }
    Err(last_err)
}

fn write_vcp_raw_with_retry(
    hphys: windows::Win32::Foundation::HANDLE,
    code: u8,
    value: u32,
    prof: &MonitorProfileConfig,
    probe_only: bool,
    last_io: &mut Option<Instant>,
) -> Result<(), u32> {
    if !is_write_allowed(code, prof, probe_only) {
        return Err(0xC026_2584);
    }
    let max_retries = prof.quirks.max_retries.max(1);
    let mut last_err = 0u32;

    for attempt in 0..=max_retries {
        wait_spacing(prof, last_io);
        let ok = unsafe {
            SetLastError(ERROR_SUCCESS);
            SetVCPFeature(hphys, code, value)
        };
        if ok != 0 {
            return Ok(());
        }
        let err = unsafe { GetLastError().0 };
        last_err = err;
        let retryable = err == 0xC026_2589
            || err == 0xC026_258B
            || prof.quirks.retry_on_errors.contains(&err);
        if !retryable || attempt == max_retries {
            break;
        }
        let base_ms = 60u64 << attempt.min(2);
        let jitter_ms = (attempt as u64 * 19 + code as u64 * 11) % 31;
        thread::sleep(Duration::from_millis(base_ms + jitter_ms));
    }
    Err(last_err)
}

fn write_continuous_safe(
    hphys: windows::Win32::Foundation::HANDLE,
    code: u8,
    target: u32,
    prof: &MonitorProfileConfig,
    probe_only: bool,
    last_io: &mut Option<Instant>,
) -> Result<(), u32> {
    // Strict read-before-write safety: abort if current state cannot be verified.
    let (cur, max) = read_vcp_with_retry(hphys, code, prof, last_io)?;
    let cap = if max > 0 { max } else { 100 };
    let clamped = target.min(cap);
    if cur == clamped {
        return Ok(());
    }
    write_vcp_raw_with_retry(hphys, code, clamped, prof, probe_only, last_io)
}

fn write_input_safe(
    hphys: windows::Win32::Foundation::HANDLE,
    target_low_byte: u32,
    prof: &MonitorProfileConfig,
    probe_only: bool,
    last_io: &mut Option<Instant>,
) -> Result<(), u32> {
    let target = target_low_byte & 0xFF;
    if !prof.inputs.iter().any(|i| i.code as u32 == target) {
        return Err(0xC026_2584);
    }
    let (raw_cur, max) = read_vcp_with_retry(hphys, VCP_INPUT_SOURCE, prof, last_io)?;
    let cur = if prof.quirks.mask_vcp_60_low_byte {
        raw_cur & 0xFF
    } else {
        raw_cur
    };
    // Ignore bogus `max = 0x0E` on Dell U3225QE (`DEL436F`) while enforcing allowlist above.
    if !prof.quirks.ignore_vcp_60_max && max > 0 && target > max {
        return Err(0xC026_2584);
    }
    if cur == target {
        return Ok(());
    }
    write_vcp_raw_with_retry(hphys, VCP_INPUT_SOURCE, target, prof, probe_only, last_io)
}

fn write_preset_safe(
    hphys: windows::Win32::Foundation::HANDLE,
    target: u32,
    prof: &MonitorProfileConfig,
    probe_only: bool,
    last_io: &mut Option<Instant>,
) -> Result<(), u32> {
    if !prof.presets.iter().any(|p| p.code as u32 == target) {
        return Err(0xC026_2584);
    }
    let (cur, max) = read_vcp_with_retry(hphys, VCP_COLOR_PRESET, prof, last_io)?;
    if max > 0 && target > max {
        return Err(0xC026_2584);
    }
    if cur == target {
        return Ok(());
    }
    write_vcp_raw_with_retry(hphys, VCP_COLOR_PRESET, target, prof, probe_only, last_io)
}

// ---------------------------------------------------------------------------
// Monitor discovery & EDID PnP extraction
// ---------------------------------------------------------------------------

struct EnumMonItem {
    hmonitor: HMONITOR,
    device_name: [u16; 32],
}

fn discover_target_monitor(profiles: &[MonitorProfileConfig]) -> Option<DiscoveredMonitor> {
    let mut monitors: Vec<EnumMonItem> = Vec::new();
    unsafe {
        let _ = EnumDisplayMonitors(
            None,
            None,
            Some(enum_monitors_proc),
            LPARAM(&mut monitors as *mut Vec<EnumMonItem> as isize),
        );
    }

    let mut fallback: Option<DiscoveredMonitor> = None;

    for mon in monitors {
        let (pnp_id, dev_string) = query_monitor_pnp_and_name(&mon.device_name);
        let mut count: u32 = 0;
        if unsafe { GetNumberOfPhysicalMonitorsFromHMONITOR(mon.hmonitor, &mut count) }.is_err()
            || count == 0
        {
            continue;
        }
        let mut phys = vec![PHYSICAL_MONITOR::default(); count as usize];
        if unsafe { GetPhysicalMonitorsFromHMONITOR(mon.hmonitor, &mut phys) }.is_err() {
            continue;
        }
        let hphys = phys[0].hPhysicalMonitor;
        let desc_buf = phys[0].szPhysicalMonitorDescription;
        let desc = wide_null_to_string(&desc_buf);
        let friendly_name = if !dev_string.is_empty() {
            dev_string
        } else if !desc.is_empty() {
            desc
        } else {
            "Monitor".to_string()
        };
        let discovered = DiscoveredMonitor {
            guard: PhysicalMonitorGuard(phys),
            hphys,
            pnp_id: pnp_id.clone(),
            friendly_name,
        };
        if find_monitor_profile(profiles, &pnp_id).is_some() {
            return Some(discovered);
        }
        if fallback.is_none() {
            fallback = Some(discovered);
        }
    }

    fallback
}

unsafe extern "system" fn enum_monitors_proc(
    hmonitor: HMONITOR,
    _hdc: HDC,
    _rect: *mut RECT,
    lparam: LPARAM,
) -> BOOL {
    unsafe {
        let list = &mut *(lparam.0 as *mut Vec<EnumMonItem>);
        let mut info = MONITORINFOEXW::default();
        info.monitorInfo.cbSize = size_of::<MONITORINFOEXW>() as u32;
        if GetMonitorInfoW(
            hmonitor,
            (&mut info as *mut MONITORINFOEXW).cast::<MONITORINFO>(),
        )
        .as_bool()
        {
            list.push(EnumMonItem {
                hmonitor,
                device_name: info.szDevice,
            });
        }
        BOOL(1)
    }
}

fn query_monitor_pnp_and_name(device_name: &[u16; 32]) -> (String, String) {
    let mut dd = DISPLAY_DEVICEW::default();
    dd.cb = size_of::<DISPLAY_DEVICEW>() as u32;
    let ok = unsafe {
        EnumDisplayDevicesW(
            PCWSTR(device_name.as_ptr()),
            0,
            &mut dd,
            EDD_GET_DEVICE_INTERFACE_NAME,
        )
        .as_bool()
    };
    if !ok {
        return (String::new(), String::new());
    }
    let dev_id = wide_null_to_string(&dd.DeviceID);
    let dev_str = wide_null_to_string(&dd.DeviceString);
    (extract_pnp_id(&dev_id), dev_str)
}

fn extract_pnp_id(device_id: &str) -> String {
    for part in device_id.split(['#', '\\']) {
        let bytes = part.as_bytes();
        if bytes.len() == 7
            && bytes[..3].iter().all(|b| b.is_ascii_uppercase())
            && bytes[3..].iter().all(|b| b.is_ascii_hexdigit())
        {
            return part.to_ascii_uppercase();
        }
    }
    String::new()
}

fn post_monitor_state(hwnd_raw: isize) {
    if hwnd_raw == 0 {
        return;
    }
    unsafe {
        let _ = PostMessageW(
            Some(HWND(hwnd_raw as *mut c_void)),
            WM_APP_MONITOR_STATE,
            WPARAM(0),
            LPARAM(0),
        );
    }
}

// ---------------------------------------------------------------------------
// Pure Win32 Easy Arrange window tiling
// ---------------------------------------------------------------------------

struct TileEnumState {
    self_pid: u32,
    target_hmon_raw: isize,
    max_count: usize,
    windows: Vec<HWND>,
}

fn apply_easy_arrange_layout(layout: &LayoutOption) {
    let fg = unsafe { GetForegroundWindow() };
    let target_hmon = unsafe {
        if !fg.0.is_null() {
            MonitorFromWindow(fg, MONITOR_DEFAULTTONEAREST)
        } else {
            MonitorFromWindow(HWND(std::ptr::null_mut()), MONITOR_DEFAULTTOPRIMARY)
        }
    };
    let work = active_monitor_work_area();
    let work_w = work.right - work.left;
    let work_h = work.bottom - work.top;
    if work_w <= 0 || work_h <= 0 {
        return;
    }

    let self_pid = unsafe { GetCurrentProcessId() };
    let mut state = TileEnumState {
        self_pid,
        target_hmon_raw: target_hmon.0 as isize,
        max_count: layout.panes.len(),
        windows: Vec::new(),
    };

    unsafe {
        let _ = EnumWindows(
            Some(enum_tileable_windows_proc),
            LPARAM(&mut state as *mut TileEnumState as isize),
        );
    }

    let flags = SET_WINDOW_POS_FLAGS(SWP_NOZORDER.0 | SWP_NOACTIVATE.0 | SWP_SHOWWINDOW.0);
    let half_gap = TILE_GAP_PX / 2;

    for (hwnd, pane) in state.windows.into_iter().zip(layout.panes.iter()) {
        let px = work.left + (pane.0 * work_w as f32).round() as i32 + half_gap;
        let py = work.top + (pane.1 * work_h as f32).round() as i32 + half_gap;
        let pw = ((pane.2 * work_w as f32).round() as i32 - TILE_GAP_PX).max(200);
        let ph = ((pane.3 * work_h as f32).round() as i32 - TILE_GAP_PX).max(160);

        unsafe {
            let _ = ShowWindow(hwnd, SW_RESTORE);
            let (pad_l, pad_t, pad_r, pad_b) = dwm_border_insets(hwnd);
            let _ = SetWindowPos(
                hwnd,
                None,
                px - pad_l,
                py - pad_t,
                pw + pad_l + pad_r,
                ph + pad_t + pad_b,
                flags,
            );
        }
    }
}

fn active_monitor_work_area() -> RECT {
    unsafe {
        let fg = GetForegroundWindow();
        let hmon = if !fg.0.is_null() {
            MonitorFromWindow(fg, MONITOR_DEFAULTTONEAREST)
        } else {
            MonitorFromWindow(HWND(std::ptr::null_mut()), MONITOR_DEFAULTTOPRIMARY)
        };
        let mut info = MONITORINFO {
            cbSize: size_of::<MONITORINFO>() as u32,
            ..Default::default()
        };
        if GetMonitorInfoW(hmon, &mut info).as_bool() {
            info.rcWork
        } else {
            RECT {
                left: 0,
                top: 0,
                right: 1920,
                bottom: 1040,
            }
        }
    }
}

unsafe fn dwm_border_insets(hwnd: HWND) -> (i32, i32, i32, i32) {
    let mut outer = RECT::default();
    let mut frame = RECT::default();
    unsafe {
        if GetWindowRect(hwnd, &mut outer).is_err() {
            return (0, 0, 0, 0);
        }
        if DwmGetWindowAttribute(
            hwnd,
            DWMWA_EXTENDED_FRAME_BOUNDS,
            (&mut frame as *mut RECT).cast::<c_void>(),
            size_of::<RECT>() as u32,
        )
        .is_err()
        {
            return (0, 0, 0, 0);
        }
    }
    (
        (frame.left - outer.left).max(0),
        (frame.top - outer.top).max(0),
        (outer.right - frame.right).max(0),
        (outer.bottom - frame.bottom).max(0),
    )
}

unsafe extern "system" fn enum_tileable_windows_proc(hwnd: HWND, lparam: LPARAM) -> BOOL {
    unsafe {
        let state = &mut *(lparam.0 as *mut TileEnumState);
        if state.windows.len() >= state.max_count {
            return BOOL(0);
        }
        if !IsWindowVisible(hwnd).as_bool() || IsIconic(hwnd).as_bool() {
            return BOOL(1);
        }
        let style = GetWindowLongW(hwnd, GWL_STYLE) as u32;
        if (style & WS_THICKFRAME.0) == 0 {
            return BOOL(1);
        }
        let hmon = MonitorFromWindow(hwnd, MONITOR_DEFAULTTONEAREST);
        if hmon.0 as isize != state.target_hmon_raw {
            return BOOL(1);
        }
        let ex_style = GetWindowLongW(hwnd, GWL_EXSTYLE) as u32;
        if (ex_style & WS_EX_NOACTIVATE.0) != 0 {
            return BOOL(1);
        }
        if (ex_style & WS_EX_TOOLWINDOW.0) != 0 && (ex_style & WS_EX_APPWINDOW.0) == 0 {
            return BOOL(1);
        }
        if let Ok(owner) = GetWindow(hwnd, GW_OWNER)
            && !owner.0.is_null()
        {
            return BOOL(1);
        }
        let mut cloaked: u32 = 0;
        let _ = DwmGetWindowAttribute(
            hwnd,
            DWMWA_CLOAKED,
            (&mut cloaked as *mut u32).cast::<c_void>(),
            size_of::<u32>() as u32,
        );
        if cloaked != 0 {
            return BOOL(1);
        }
        let mut pid: u32 = 0;
        GetWindowThreadProcessId(hwnd, Some(&mut pid));
        if pid == state.self_pid {
            return BOOL(1);
        }
        let mut cls = [0u16; 64];
        let n = GetClassNameW(hwnd, &mut cls);
        if n > 0 {
            let class_name = String::from_utf16_lossy(&cls[..n as usize]);
            if matches!(
                class_name.as_str(),
                "Progman" | "WorkerW" | "Shell_TrayWnd" | "Shell_SecondaryTrayWnd"
            ) {
                return BOOL(1);
            }
        }
        state.windows.push(hwnd);
        BOOL(1)
    }
}

fn wide_null_to_string(buf: &[u16]) -> String {
    let len = buf.iter().position(|&c| c == 0).unwrap_or(buf.len());
    String::from_utf16_lossy(&buf[..len])
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn safety_blocks_resets_and_experimental_codes() {
        let mut prof = MonitorProfileConfig::dell_u3225qe();
        for code in BLOCKED_RESET_CODES {
            assert!(!is_write_allowed(code, &prof, false));
        }
        assert!(!is_write_allowed(0xE7, &prof, false));
        assert!(!is_write_allowed(0xE8, &prof, false));
        assert!(!is_write_allowed(0xE9, &prof, false));
        assert!(!is_write_allowed(0x10, &prof, true)); // probe_only blocks ALL writes
        assert!(is_write_allowed(0x10, &prof, false));
        assert!(is_write_allowed(0x60, &prof, false));

        prof.allow_experimental_kvm = true;
        assert!(is_write_allowed(0xE7, &prof, false));
        assert!(!is_write_allowed(0xE8, &prof, false));
    }

    #[test]
    fn extracts_edid_pnp_id() {
        let id = r"\\?\DISPLAY#DEL436F#5&1234abcd&0&UID264#{e6f07b5f-ee97-4a90-b076-33f57bf4eaa7}";
        assert_eq!(extract_pnp_id(id), "DEL436F");
        assert_eq!(extract_pnp_id(r"MONITOR\DEL436F\5&1234ABCD&0&UID264"), "DEL436F");
    }
}
