//! Central Guz application controller coordinating Win32 windowing, Direct2D
//! rendering, 120 Hz spring animations, indexing, fuzzy matching, icons, plugins,
//! and Day-0 performance telemetry.

use std::path::PathBuf;
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use windows::Win32::Foundation::{HWND, LPARAM, WPARAM};

use crate::core::{
    ActionKind, Category, ExecOutcome, IconRef, InlineControl, PluginToggle, QueryCtx, UiMode,
    UiState, WM_APP_ICON_READY, WM_APP_INDEX_READY, WM_APP_MONITOR_STATE, WM_APP_PLUGIN_INVALIDATE,
    WindowCommand,
};
use crate::icons::{IconLoader, IconTile};
use crate::indexer::{Indexer, IndexerConfig, build_synthetic_index, path_bins::PathScanConfig};
use crate::launch::{copy_text_to_clipboard, launch_target, move_to_recycle_bin, reveal_in_explorer};
use crate::matcher::{
    FrecencyStore, FuzzyMatcher, PredictionContext, case_insensitive_suffix, time_bucket,
};
use crate::perf::{
    FrameTracker, ProcessSampler, SmokeBreakdown, qpc_frequency, qpc_now_ticks,
    snapshot_to_json_extended, ticks_to_ms, trim_working_set,
};
use crate::plugins::PluginManager;
use crate::render::{HitLayout, Renderer};
use crate::settings::{AppConfig, MonitorProfileConfig, ThemeMode, load_config, load_monitor_profiles, save_config};
use crate::window::{
    DEFAULT_WIDTH_DP, HotkeyRegistration, WM_APP_CARET_BLINK, WM_APP_ENTER_UP,
    WM_APP_EXEC_SECONDARY, WM_APP_HOTKEY_GUARD_CHANGED, WM_APP_IDLE_TRIM, WM_APP_OPEN_SETTINGS,
    WM_APP_SELECT_CATEGORY, WM_APP_SETTINGS_SPACE, WM_APP_SHIFT_TAB, WindowCallbacks, WindowHost,
    acquire_single_instance, active_monitor_geometry, begin_window_drag_hwnd, clamp_window_origin,
    clear_hwnd_input, dpi_scale_for_hwnd, enable_per_monitor_dpi_v2, foreground_exe_name,
    hide_hwnd, is_hotkey_manual_paused_hwnd, is_hwnd_visible, move_hwnd_xy,
    register_hotkey_spec_hwnd, resize_hwnd_px, select_all_hwnd_input, set_backdrop_hwnd,
    set_caret_blink_timer, set_hotkey_guard_config_hwnd, set_hwnd_input, set_idle_trim_timer,
    set_prefer_horizontal_adjust_hwnd, set_settings_mode_hwnd, set_suppress_focus_hide_hwnd,
    show_hwnd_at_origin, show_hwnd_with_monitor, system_is_dark, toggle_hotkey_manual_pause_hwnd,
    tokens_for_mode, wake_message_loop_hwnd,
};

const MAX_VISIBLE_ROWS: usize = 6;
const SLIDER_STEP: i32 = 5;
const HOLD_DELETE_DURATION_S: f32 = 0.75;
const SEQUENCE_WINDOW: Duration = Duration::from_secs(900);
const COMMAND_AUTOCOMPLETE_WORDS: &[&str] = &[
    "monitor",
    "clipboard",
    "settings",
    "language",
    "screenshot",
    "shortcuts",
    "calculator",
];

#[derive(Clone, Copy)]
struct HoldDelete {
    action_idx: usize,
    started: Instant,
    via_mouse: bool,
}

pub struct GuzApp {
    hwnd: HWND,
    config: AppConfig,
    monitor_profiles: Vec<MonitorProfileConfig>,
    state: UiState,
    renderer: Renderer,
    hit_layout: HitLayout,
    indexer: Indexer,
    matcher: FuzzyMatcher,
    frecency: FrecencyStore,
    icons: IconLoader,
    plugins: PluginManager,
    frame_tracker: FrameTracker,
    sampler: ProcessSampler,
    icon_drain_buf: Vec<IconTile>,
    toast_until: Option<Instant>,
    width_dp: f32,
    dpi_scale: f32,
    qpc_freq: f64,
    dragging_slider: Option<usize>,
    hold_delete: Option<HoldDelete>,
    last_visible_height_px: u32,
    active_fg_app: Option<String>,
    last_launched_id: Option<String>,
    last_launched_at: Option<Instant>,
    suppress_auto_hide: bool,
    force_dirty: bool,
}

impl GuzApp {
    pub fn new(
        host: &mut WindowHost,
        config: AppConfig,
        monitor_profiles: Vec<MonitorProfileConfig>,
        probe_only_monitor: bool,
    ) -> windows::core::Result<Self> {
        let hwnd = host.hwnd();
        let mon = active_monitor_geometry();
        let dpi_scale = dpi_scale_for_hwnd(hwnd).max(mon.dpi_scale).max(1.0);
        let width_dp = DEFAULT_WIDTH_DP;
        let max_height_dp = UiMode::Settings.target_height_dp();
        let width_px = (width_dp * dpi_scale).round().max(1.0) as u32;
        let init_height_px = (UiMode::Compact.target_height_dp() * dpi_scale).round().max(1.0) as u32;
        let _ = max_height_dp;

        let is_dark = resolve_is_dark(&config);
        let initial_tokens = tokens_for_mode(is_dark);
        host.set_backdrop(initial_tokens.is_dark, config.use_acrylic);

        let renderer = Renderer::new(hwnd, width_px, init_height_px, dpi_scale, mon.refresh_hz)?;

        let idx_cfg = indexer_config_from(&config);
        let indexer = Indexer::new(Some(hwnd), idx_cfg);
        let frecency = FrecencyStore::load_default();
        let icons = IconLoader::new(Some(hwnd));
        let plugins = PluginManager::new(&config, monitor_profiles.clone(), hwnd.0 as isize, probe_only_monitor);
        if !probe_only_monitor {
            // Seed current Windows clipboard on startup (still respects password-manager exclusions).
            plugins.on_clipboard_changed(hwnd);
        }

        let hotkey_label = match host.register_hotkey_spec(&config.hotkey) {
            HotkeyRegistration::Primary => config.hotkey.clone(),
            HotkeyRegistration::Fallback(label) => {
                if let Some(tray) = host.tray() {
                    tray.show_warning_balloon(
                        "Guz Hotkey Conflict",
                        &format!("{} was taken; using {} instead.", config.hotkey, label),
                    );
                }
                label.to_string()
            }
            HotkeyRegistration::Failed(code) => {
                if let Some(tray) = host.tray() {
                    tray.show_warning_balloon(
                        "Guz Hotkey Unavailable",
                        &format!("Could not register {} (error {code}). Use the tray icon.", config.hotkey),
                    );
                }
                "Tray only".to_string()
            }
        };

        if !probe_only_monitor {
            set_hotkey_guard_config_hwnd(hwnd, config.pause_in_fullscreen, &config.disabled_apps);
        }
        set_backdrop_hwnd(hwnd, is_dark, config.use_acrylic, config.theme == ThemeMode::System);

        let mut state = UiState::default();
        state.is_dark = initial_tokens.is_dark;
        state.theme_tokens = initial_tokens;
        state.use_acrylic = config.use_acrylic;
        state.plugin_toggles = build_settings_toggles_from(&plugins, &config, hwnd);
        state.hotkey_label = hotkey_label;
        state.monitor_status = plugins.monitor_snapshot();

        let mut app = Self {
            hwnd,
            config,
            monitor_profiles,
            state,
            renderer,
            hit_layout: HitLayout::default(),
            indexer,
            matcher: FuzzyMatcher::new(),
            frecency,
            icons,
            plugins,
            frame_tracker: FrameTracker::new(mon.refresh_hz),
            sampler: ProcessSampler::new(),
            icon_drain_buf: Vec::with_capacity(16),
            toast_until: None,
            width_dp,
            dpi_scale,
            qpc_freq: qpc_frequency(),
            dragging_slider: None,
            hold_delete: None,
            last_visible_height_px: init_height_px,
            active_fg_app: None,
            last_launched_id: None,
            last_launched_at: None,
            suppress_auto_hide: false,
            force_dirty: true,
        };
        app.recompute_results();
        // Compile D3D11/D2D1/DirectWrite pipelines while hidden so the first Alt+Space wake is fast.
        app.renderer.warmup_pipeline(&app.state);
        Ok(app)
    }

    fn sync_monitor_cursors(&mut self) {
        self.state.monitor_cursor_input = self.state.monitor_status.active_input;
        self.state.monitor_cursor_preset = self.state.monitor_status.active_preset;
        self.state.monitor_cursor_kvm = self.state.monitor_status.active_kvm;
        self.state.monitor_cursor_layout = self.state.monitor_status.active_layout;
    }

    fn set_monitor_focus(&mut self, focus: Option<usize>) {
        let clamped = focus.map(|i| i.min(6));
        self.state.monitor_focus = clamped;
        set_prefer_horizontal_adjust_hwnd(
            self.hwnd,
            self.state.mode == UiMode::MonitorControl && clamped.is_some(),
        );
        self.force_dirty = true;
    }

    fn set_mode(&mut self, mode: UiMode) {
        if self.state.mode == mode {
            return;
        }
        self.state.mode = mode;
        self.state.selected_action = 0;
        set_settings_mode_hwnd(self.hwnd, mode == UiMode::Settings);
        if mode == UiMode::MonitorControl {
            self.plugins.refresh_monitor();
            self.state.monitor_status = self.plugins.monitor_snapshot();
            self.sync_monitor_cursors();
        } else {
            self.set_monitor_focus(None);
        }
        self.renderer.anim.set_target_height(mode.target_height_dp());
        self.renderer.anim.trigger_preview_fade();
        if matches!(mode, UiMode::Settings) {
            self.state.plugin_toggles = self.build_settings_toggles();
        }
        self.force_dirty = true;
    }

    fn set_toast(&mut self, msg: impl Into<String>) {
        self.state.toast = Some(msg.into());
        self.toast_until = Some(Instant::now() + Duration::from_millis(2200));
        self.force_dirty = true;
    }

    fn show_overlay(&mut self) {
        self.frame_tracker.mark_wake_start();
        set_idle_trim_timer(self.hwnd, false);
        // Capture foreground app BEFORE Guz takes focus so context prediction knows where the user came from.
        self.active_fg_app = foreground_exe_name(self.hwnd);

        let target_h_dp = self.state.mode.target_height_dp();
        let (custom_origin, mon) = if self.config.remember_window_position
            && let (Some(sx), Some(sy)) = (self.config.window_x, self.config.window_y)
        {
            let approx_mon = active_monitor_geometry();
            let est_w = (self.width_dp * approx_mon.dpi_scale.max(1.0)).round() as i32;
            let est_h = (target_h_dp * approx_mon.dpi_scale.max(1.0)).round() as i32;
            let (cx, cy, target_mon) = clamp_window_origin(sx, sy, est_w, est_h);
            // Re-clamp with the target monitor's exact DPI scale if it differs.
            let exact_w = target_mon.dp_to_px(self.width_dp);
            let exact_h = target_mon.dp_to_px(target_h_dp);
            let (fx, fy, exact_mon) = clamp_window_origin(cx, cy, exact_w, exact_h);
            (Some((fx, fy)), exact_mon)
        } else {
            (None, active_monitor_geometry())
        };
        self.dpi_scale = mon.dpi_scale.max(1.0);
        self.frame_tracker.set_target_hz(mon.refresh_hz);
        self.renderer.set_target_hz(mon.refresh_hz);

        let w_px = (self.width_dp * self.dpi_scale).round().max(1.0) as u32;
        let h_px = (target_h_dp * self.dpi_scale).round().max(1.0) as u32;
        self.last_visible_height_px = h_px;
        let (cur_w, cur_h) = self.renderer.surface_size_px();
        let dpi_changed = (self.dpi_scale - self.renderer.surface_dpi_scale()).abs() >= 0.001;
        if w_px != cur_w || h_px > cur_h || dpi_changed {
            let _ = self.renderer.resize(w_px, h_px, self.dpi_scale);
        }

        self.renderer.snap_height_dp(target_h_dp);
        if !self.state.query.is_empty() {
            select_all_hwnd_input(self.hwnd);
        }
        self.renderer.begin_open();
        self.state.caret_visible = true;
        self.recompute_results();

        // Present Frame 0 BEFORE revealing the HWND so DWM never flashes a stale previous-session frame.
        let still_animating = self
            .renderer
            .present_initial_frame(&self.state, &mut self.hit_layout);

        if let Some((ox, oy)) = custom_origin {
            show_hwnd_at_origin(self.hwnd, &mon, ox, oy, self.width_dp, target_h_dp);
        } else {
            show_hwnd_with_monitor(self.hwnd, &mon, self.width_dp, target_h_dp);
        }
        self.frame_tracker.mark_frame_presented();
        set_caret_blink_timer(self.hwnd, true);
        self.force_dirty = still_animating;
        if still_animating {
            wake_message_loop_hwnd(self.hwnd);
        }
    }

    fn cancel_hold_delete(&mut self, show_hint_if_early: bool) {
        if let Some(hold) = self.hold_delete.take() {
            self.state.hold_action_progress = None;
            if show_hint_if_early && hold.started.elapsed() >= Duration::from_millis(100) {
                self.set_toast("Hold longer to confirm");
            }
            self.force_dirty = true;
        }
    }

    fn execute_confirmed_remove(&mut self) {
        let Some(item) = self.state.results.get(self.state.selected_index).cloned() else {
            return;
        };
        if item.plugin_id == "apps" {
            let snap = self.indexer.snapshot();
            let is_broken = snap
                .entries
                .iter()
                .find(|e| e.id == item.id)
                .map(|e| e.kind == crate::core::AppKind::BrokenShortcut)
                .unwrap_or(false);
            if is_broken {
                let lnk_path = item
                    .id
                    .strip_prefix("broken:")
                    .or_else(|| item.id.strip_prefix("lnk:"))
                    .unwrap_or(&item.id);
                match move_to_recycle_bin(lnk_path) {
                    Ok(()) => {
                        self.indexer.trigger_reindex();
                        self.set_mode(UiMode::Search);
                        self.set_toast("Broken shortcut moved to Recycle Bin");
                    }
                    Err(e) => self.set_toast(format!("Delete failed: {e}")),
                }
            } else {
                self.handle_outcome(ExecOutcome::Launch {
                    target: "ms-settings:appsfeatures".to_string(),
                    args: None,
                    working_dir: None,
                    elevated: false,
                    aumid: None,
                });
            }
            return;
        }
        let outcome = self
            .plugins
            .execute(&item.plugin_id, &item.id, ActionKind::Remove);
        self.handle_outcome(outcome);
        if item.plugin_id == "files" && self.state.mode == UiMode::ActionDrawer {
            self.set_mode(UiMode::Search);
        }
    }

    fn begin_hide(&mut self) {
        if !is_hwnd_visible(self.hwnd) {
            return;
        }
        self.cancel_hold_delete(false);
        self.dragging_slider = None;
        self.renderer.anim.pause_clock();
        self.finish_hide();
    }

    fn finish_hide(&mut self) {
        set_caret_blink_timer(self.hwnd, false);
        hide_hwnd(self.hwnd);
        self.frame_tracker.pause_idle();
        let _ = self.frecency.save_if_dirty();
        // Defer working-set trim by 45 s so quick re-opens stay ~2 ms without soft page faults.
        set_idle_trim_timer(self.hwnd, true);
    }

    fn record_item_interaction(&mut self, item_id: &str) {
        let now_s = epoch_now_s();
        let prev = match (self.last_launched_id.as_deref(), self.last_launched_at) {
            (Some(id), Some(at)) if at.elapsed() <= SEQUENCE_WINDOW => Some(id.to_owned()),
            _ => None,
        };
        let fg = self.active_fg_app.clone();
        let ctx = PredictionContext {
            fg_app: fg.as_deref(),
            prev_item_id: prev.as_deref(),
            time_bucket: time_bucket(now_s),
        };
        self.frecency.record_interaction(item_id, &self.state.query, &ctx);
        self.last_launched_id = Some(item_id.to_owned());
        self.last_launched_at = Some(Instant::now());
    }

    fn refresh_ghost_suggestion(&mut self) {
        self.state.ghost_suggestion = compute_ghost_suffix(
            self.state.mode,
            &self.state.query,
            self.state.caret,
            self.state.selection_anchor,
            &self.state.results,
            &self.frecency,
        );
    }

    fn recompute_results(&mut self) {
        self.recompute_results_inner(false);
    }

    fn recompute_results_inner(&mut self, text_changed: bool) {
        let start = qpc_now_ticks();
        let trimmed_owned = self.state.query.trim().to_string();
        let trimmed = trimmed_owned.as_str();
        let (next_mode, next_cat) = resolve_mode_for_query(
            trimmed,
            self.state.active_category,
            self.state.mode,
            text_changed,
        );

        let prev_mode = self.state.mode;
        self.state.mode = next_mode;
        self.state.active_category = next_cat;
        if prev_mode != next_mode {
            self.state.selected_action = 0;
            self.renderer.anim.set_target_height(next_mode.target_height_dp());
            self.renderer.anim.trigger_preview_fade();
            if next_mode == UiMode::MonitorControl {
                self.state.monitor_status = self.plugins.monitor_snapshot();
                self.sync_monitor_cursors();
                // Entering Monitor via typed query ("dell"/"monitor") focuses Brightness immediately.
                let init_focus = if !trimmed.is_empty() { Some(0) } else { None };
                self.set_monitor_focus(init_focus);
            } else {
                self.set_monitor_focus(None);
            }
        } else if next_mode != UiMode::MonitorControl {
            set_prefer_horizontal_adjust_hwnd(self.hwnd, false);
        }

        self.state.results.clear();

        match next_mode {
            UiMode::Settings => {
                self.state.plugin_toggles = self.build_settings_toggles();
                self.state.total_matches = self.state.plugin_toggles.len();
            }
            UiMode::MonitorControl => {
                self.state.monitor_status = self.plugins.monitor_snapshot();
                self.state.total_matches = 0;
            }
            UiMode::Compact => {
                self.state.total_matches = 0;
            }
            UiMode::Clipboard => {
                let snapshot = self.indexer.snapshot();
                let max_results = self.config.max_results.clamp(4, 24);
                let ctx = QueryCtx {
                    raw_query: &self.state.query,
                    trimmed,
                    active_category: Category::Clipboard,
                    index: &snapshot,
                    max_results,
                };
                self.plugins.query(&ctx, &mut self.state.results);
                self.state.total_matches = self.state.results.len();
            }
            UiMode::Search | UiMode::ActionDrawer => {
                let snapshot = self.indexer.snapshot();
                let max_results = self.config.max_results.clamp(4, 24);
                let mut total = 0usize;
                let now_s = epoch_now_s();
                let prev_item_id = match (self.last_launched_id.as_deref(), self.last_launched_at) {
                    (Some(id), Some(at)) if at.elapsed() <= SEQUENCE_WINDOW => Some(id),
                    _ => None,
                };
                let pred_ctx = PredictionContext {
                    fg_app: self.active_fg_app.as_deref(),
                    prev_item_id,
                    time_bucket: time_bucket(now_s),
                };
                let include_apps =
                    matches!(self.state.active_category, Category::All | Category::Apps);
                if include_apps {
                    total += self.matcher.match_apps_with_context(
                        trimmed,
                        self.state.active_category,
                        &snapshot,
                        &self.frecency,
                        &pred_ctx,
                        max_results,
                        &mut self.state.results,
                    );
                }

                let ctx = QueryCtx {
                    raw_query: &self.state.query,
                    trimmed,
                    active_category: self.state.active_category,
                    index: &snapshot,
                    max_results,
                };
                let before_plugins = self.state.results.len();
                self.plugins.query(&ctx, &mut self.state.results);
                let plugin_added = self.state.results.len().saturating_sub(before_plugins);
                total += plugin_added;

                if plugin_added > 0 && !self.frecency.is_empty() {
                    let q_lower = trimmed.to_lowercase();
                    let scorer = self.frecency.context_scorer(&q_lower, &pred_ctx, now_s);
                    for item in &mut self.state.results[before_plugins..] {
                        if item.plugin_id != "calc" && item.plugin_id != "clipboard" {
                            let boost = self.frecency.boost_at(&item.id, now_s)
                                + scorer.extra_boost(&item.id);
                            item.score = item.score.saturating_add(boost as i32);
                        }
                    }
                }

                self.state.results.sort_by(|a, b| b.score.cmp(&a.score));
                if self.state.results.len() > max_results {
                    self.state.results.truncate(max_results);
                }
                self.state.total_matches = total;
            }
        }

        self.refresh_ghost_suggestion();

        if self.state.mode != UiMode::Compact {
            for item in &self.state.results {
                if let IconRef::ShellPath(path) = &item.icon
                    && !self.renderer.has_icon(path)
                {
                    self.icons.request(path);
                }
            }
        }

        if self.state.selected_index >= self.state.results.len() {
            self.state.selected_index = 0;
            self.state.scroll_offset = 0;
        }
        self.sync_scroll();

        let elapsed_us = (ticks_to_ms(qpc_now_ticks() - start, self.qpc_freq) * 1000.0) as f32;
        self.state.query_time_us = elapsed_us;
        self.frame_tracker.record_query_us(elapsed_us);
        self.force_dirty = true;
    }

    fn adjust_monitor_control(&mut self, delta: i32) {
        match self.state.monitor_focus.unwrap_or(0) {
            0 => {
                let next = (self.state.monitor_status.brightness + delta * SLIDER_STEP).clamp(0, 100);
                self.state.monitor_status.brightness = next;
                self.plugins.set_brightness(next);
            }
            1 => {
                let next = (self.state.monitor_status.contrast + delta * SLIDER_STEP).clamp(0, 100);
                self.state.monitor_status.contrast = next;
                self.plugins.set_contrast(next);
            }
            2 => {
                let next = (self.state.monitor_status.volume + delta * SLIDER_STEP).clamp(0, 100);
                self.state.monitor_status.volume = next;
                self.plugins.set_volume(next);
            }
            3 => {
                let len = self.state.monitor_status.inputs.len();
                if len > 0 {
                    self.state.monitor_cursor_input =
                        (self.state.monitor_cursor_input as i32 + delta).rem_euclid(len as i32) as usize;
                }
            }
            4 => {
                let len = self.state.monitor_status.presets.len();
                if len > 0 {
                    self.state.monitor_cursor_preset =
                        (self.state.monitor_cursor_preset as i32 + delta).rem_euclid(len as i32) as usize;
                }
            }
            5 => {
                self.state.monitor_cursor_kvm =
                    (self.state.monitor_cursor_kvm as i32 + delta).rem_euclid(2) as usize;
            }
            _ => {
                self.state.monitor_cursor_layout =
                    (self.state.monitor_cursor_layout as i32 + delta).rem_euclid(4) as usize;
            }
        }
        self.force_dirty = true;
    }

    fn sync_scroll(&mut self) {
        if self.state.selected_index < self.state.scroll_offset {
            self.state.scroll_offset = self.state.selected_index;
        } else if self.state.selected_index >= self.state.scroll_offset + MAX_VISIBLE_ROWS {
            self.state.scroll_offset = self.state.selected_index + 1 - MAX_VISIBLE_ROWS;
        }
    }

    fn execute_action(&mut self, action: ActionKind) {
        if self.state.mode == UiMode::MonitorControl {
            match action {
                ActionKind::Primary => match self.state.monitor_focus {
                    Some(3) => {
                        self.plugins.set_input(self.state.monitor_cursor_input);
                        self.state.monitor_status = self.plugins.monitor_snapshot();
                        self.force_dirty = true;
                    }
                    Some(4) => {
                        self.plugins.set_preset(self.state.monitor_cursor_preset);
                        self.state.monitor_status = self.plugins.monitor_snapshot();
                        self.force_dirty = true;
                    }
                    Some(5) => {
                        self.set_toast("KVM switching is opt-in via monitor_profiles.toml");
                    }
                    Some(6) | None => {
                        self.plugins.apply_layout(self.state.monitor_cursor_layout);
                        self.state.monitor_status.active_layout = self.state.monitor_cursor_layout;
                        self.set_toast("Applied window layout");
                    }
                    Some(0..=2) => {
                        // Focused slider already adjusts live via Left/Right; step to next control on Enter.
                        self.set_monitor_focus(self.state.monitor_focus.map(|i| (i + 1) % 7));
                    }
                    _ => {}
                },
                ActionKind::Adjust(delta) => {
                    self.adjust_monitor_control(delta);
                }
                _ => {}
            }
            return;
        }

        if self.state.mode == UiMode::Settings {
            if let Some(toggle) = self.state.plugin_toggles.get(self.state.selected_index) {
                let id = toggle.id;
                let new_val = !toggle.enabled;
                if id == "setting:pause-fullscreen" {
                    self.config.pause_in_fullscreen = new_val;
                    let _ = save_config(&self.config);
                    set_hotkey_guard_config_hwnd(
                        self.hwnd,
                        self.config.pause_in_fullscreen,
                        &self.config.disabled_apps,
                    );
                    self.set_toast(if new_val {
                        "Auto-pause in fullscreen/games enabled"
                    } else {
                        "Auto-pause in fullscreen/games disabled"
                    });
                } else if id == "setting:manual-pause" {
                    let paused = toggle_hotkey_manual_pause_hwnd(self.hwnd);
                    self.set_toast(if paused {
                        "Game Mode ON: hotkey paused"
                    } else {
                        "Game Mode OFF: hotkey resumed"
                    });
                } else if id == "setting:remember-pos" {
                    self.config.remember_window_position = new_val;
                    if !new_val {
                        self.config.window_x = None;
                        self.config.window_y = None;
                    }
                    let _ = save_config(&self.config);
                    self.set_toast(if new_val {
                        "Window position will be remembered when dragged"
                    } else {
                        "Window will auto-center on cursor monitor"
                    });
                } else {
                    self.plugins.set_enabled(id, new_val);
                    self.config.enabled_plugins = self.plugins.enabled_plugins().clone();
                    let _ = save_config(&self.config);
                }
                self.state.plugin_toggles = self.build_settings_toggles();
                self.force_dirty = true;
            }
            return;
        }

        let Some(item) = self.state.results.get(self.state.selected_index).cloned() else {
            return;
        };

        let effective_action = if self.state.mode == UiMode::ActionDrawer {
            item.actions
                .get(self.state.selected_action)
                .map(|a| a.kind)
                .unwrap_or(action)
        } else {
            action
        };

        if self.state.mode == UiMode::ActionDrawer && effective_action == ActionKind::Remove {
            let idx = self.state.selected_action;
            self.hold_delete = Some(HoldDelete {
                action_idx: idx,
                started: Instant::now(),
                via_mouse: false,
            });
            self.state.hold_action_progress = Some((idx, 0.01));
            self.force_dirty = true;
            wake_message_loop_hwnd(self.hwnd);
            return;
        }

        if item.plugin_id == "apps" {
            let outcome = match effective_action {
                ActionKind::Reveal => {
                    let snap = self.indexer.snapshot();
                    let target = snap
                        .entries
                        .iter()
                        .find(|e| e.id == item.id)
                        .and_then(|e| {
                            if !e.target.is_empty() && !e.target.to_ascii_lowercase().starts_with("shell:") {
                                Some(e.target.clone())
                            } else {
                                None
                            }
                        });
                    if let Some(path) = target {
                        ExecOutcome::RevealPath(path)
                    } else {
                        self.set_toast("Cannot reveal UWP / virtual app");
                        return;
                    }
                }
                ActionKind::CopyPath => {
                    let snap = self.indexer.snapshot();
                    let text = snap
                        .entries
                        .iter()
                        .find(|e| e.id == item.id)
                        .and_then(|e| {
                            if !e.target.is_empty() {
                                Some(e.target.clone())
                            } else {
                                e.aumid.clone()
                            }
                        });
                    if let Some(t) = text {
                        ExecOutcome::CopyToClipboard(t)
                    } else {
                        self.set_toast("No path available");
                        return;
                    }
                }
                ActionKind::RunElevated => {
                    let snap = self.indexer.snapshot();
                    if let Some(entry) = snap.entries.iter().find(|e| e.id == item.id) {
                        self.record_item_interaction(&item.id);
                        ExecOutcome::Launch {
                            target: entry.target.clone(),
                            args: entry.args.clone(),
                            working_dir: entry.working_dir.clone(),
                            elevated: true,
                            aumid: entry.aumid.clone(),
                        }
                    } else {
                        ExecOutcome::Dismiss
                    }
                }
                ActionKind::Pin => {
                    self.record_item_interaction(&item.id);
                    self.set_toast("Boosted ranking");
                    return;
                }
                _ => {
                    let snap = self.indexer.snapshot();
                    if let Some(entry) = snap.entries.iter().find(|e| e.id == item.id) {
                        self.record_item_interaction(&item.id);
                        ExecOutcome::Launch {
                            target: entry.target.clone(),
                            args: entry.args.clone(),
                            working_dir: entry.working_dir.clone(),
                            elevated: false,
                            aumid: entry.aumid.clone(),
                        }
                    } else {
                        ExecOutcome::Dismiss
                    }
                }
            };
            self.handle_outcome(outcome);
            return;
        }

        if matches!(effective_action, ActionKind::Primary | ActionKind::RunElevated)
            && item.plugin_id != "calc"
            && item.plugin_id != "clipboard"
        {
            self.record_item_interaction(&item.id);
        }
        let outcome = self.plugins.execute(&item.plugin_id, &item.id, effective_action);
        self.handle_outcome(outcome);
    }

    fn handle_outcome(&mut self, outcome: ExecOutcome) {
        match outcome {
            ExecOutcome::Dismiss => {
                clear_hwnd_input(self.hwnd);
                self.state.query.clear();
                self.state.ghost_suggestion.clear();
                self.state.caret = 0;
                self.state.selection_anchor = 0;
                self.state.mode = UiMode::Compact;
                self.begin_hide();
            }
            ExecOutcome::KeepOpen { toast } => {
                if let Some(t) = toast {
                    self.set_toast(t);
                }
                self.state.monitor_status = self.plugins.monitor_snapshot();
                self.recompute_results();
            }
            ExecOutcome::CopyToClipboard(text) => {
                match copy_text_to_clipboard(Some(self.hwnd), &text) {
                    Ok(()) => self.set_toast("Copied to clipboard"),
                    Err(e) => self.set_toast(format!("Copy failed: {e}")),
                }
            }
            ExecOutcome::ConfirmRequired { prompt } => {
                self.set_toast(prompt);
            }
            ExecOutcome::Launch {
                target,
                args,
                working_dir,
                elevated,
                aumid,
            } => {
                let res = launch_target(
                    &target,
                    args.as_deref(),
                    working_dir.as_deref(),
                    elevated,
                    aumid.as_deref(),
                    Some(self.hwnd),
                );
                match res {
                    Ok(()) => {
                        clear_hwnd_input(self.hwnd);
                        self.state.query.clear();
                        self.state.ghost_suggestion.clear();
                        self.state.caret = 0;
                        self.state.selection_anchor = 0;
                        self.state.mode = UiMode::Compact;
                        self.begin_hide();
                    }
                    Err(e) => self.set_toast(format!("Launch failed: {e}")),
                }
            }
            ExecOutcome::RevealPath(path) => {
                match reveal_in_explorer(&path, Some(self.hwnd)) {
                    Ok(()) => self.begin_hide(),
                    Err(e) => self.set_toast(format!("Reveal failed: {e}")),
                }
            }
            ExecOutcome::SwitchMode(mode) => {
                self.set_mode(mode);
            }
        }
    }

    fn build_settings_toggles(&self) -> Vec<PluginToggle> {
        build_settings_toggles_from(&self.plugins, &self.config, self.hwnd)
    }

    fn reload_config(&mut self) {
        self.config = load_config();
        self.monitor_profiles = load_monitor_profiles();
        let is_dark = resolve_is_dark(&self.config);
        let tokens = tokens_for_mode(is_dark);
        self.state.is_dark = tokens.is_dark;
        self.state.theme_tokens = tokens;
        self.state.use_acrylic = self.config.use_acrylic;
        set_backdrop_hwnd(
            self.hwnd,
            tokens.is_dark,
            self.config.use_acrylic,
            self.config.theme == ThemeMode::System,
        );
        let reg = register_hotkey_spec_hwnd(self.hwnd, &self.config.hotkey);
        self.state.hotkey_label = match reg {
            HotkeyRegistration::Primary => self.config.hotkey.clone(),
            HotkeyRegistration::Fallback(label) => label.to_string(),
            HotkeyRegistration::Failed(_) => "Tray only".to_string(),
        };
        self.plugins.sync_enabled(self.config.enabled_plugins.clone());
        self.plugins.update_file_config(&self.config);
        set_hotkey_guard_config_hwnd(
            self.hwnd,
            self.config.pause_in_fullscreen,
            &self.config.disabled_apps,
        );
        self.state.plugin_toggles = self.build_settings_toggles();
        self.indexer.update_config(indexer_config_from(&self.config));
        self.set_toast("Config reloaded");
    }

    fn drain_ready_icons(&mut self) {
        self.icon_drain_buf.clear();
        self.icons.drain_ready(&mut self.icon_drain_buf);
        if !self.icon_drain_buf.is_empty() {
            let mut any_evicted = false;
            for tile in &self.icon_drain_buf {
                let (_, evicted) =
                    self.renderer
                        .upload_icon(&tile.key, tile.width, tile.height, &tile.bgra);
                any_evicted |= evicted;
            }
            if any_evicted {
                for item in &self.state.results {
                    if let IconRef::ShellPath(path) = &item.icon
                        && !self.renderer.has_icon(path)
                    {
                        self.icons.request(path);
                    }
                }
            }
            self.force_dirty = true;
        }
    }

    fn maybe_clear_toast(&mut self) {
        if let Some(until) = self.toast_until {
            if Instant::now() >= until {
                self.state.toast = None;
                self.toast_until = None;
                self.force_dirty = true;
            }
        }
    }

    fn request_selected_file_preview(&self) {
        if let Some(item) = self.state.results.get(self.state.selected_index)
            && item.plugin_id == "files"
        {
            self.plugins.request_file_preview(&item.id);
        }
    }

    fn sync_window_height_if_needed(&mut self) {
        let target_h_dp = self.state.mode.target_height_dp();
        let target_h_px = (target_h_dp * self.dpi_scale).round().max(48.0) as u32;
        if target_h_px != self.last_visible_height_px {
            let w_px = (self.width_dp * self.dpi_scale).round().max(1.0) as u32;
            self.last_visible_height_px = target_h_px;
            // Keep DWM Mica glass frame and Direct2D specular card border 1:1 pixel-locked.
            self.renderer.snap_height_dp(target_h_dp);
            resize_hwnd_px(self.hwnd, w_px, target_h_px);
            let (cur_w, cur_h) = self.renderer.surface_size_px();
            let dpi_changed = (self.dpi_scale - self.renderer.surface_dpi_scale()).abs() >= 0.001;
            if w_px != cur_w || target_h_px > cur_h || dpi_changed {
                let _ = self.renderer.resize(w_px, target_h_px, self.dpi_scale);
            }
        }
    }

    pub fn shutdown(&mut self) {
        set_caret_blink_timer(self.hwnd, false);
        set_idle_trim_timer(self.hwnd, false);
        self.icons.shutdown();
        self.indexer.shutdown();
        self.plugins.shutdown();
        let _ = self.frecency.save_if_dirty();
    }
}

impl WindowCallbacks for GuzApp {
    fn hwnd(&self) -> HWND {
        self.hwnd
    }

    fn on_command(&mut self, cmd: WindowCommand) {
        match cmd {
            WindowCommand::ToggleOverlay => {
                if is_hwnd_visible(self.hwnd) && !self.renderer.is_closing() {
                    self.begin_hide();
                } else {
                    self.show_overlay();
                }
            }
            WindowCommand::ShowOverlay => self.show_overlay(),
            WindowCommand::HideOverlay => self.begin_hide(),
            WindowCommand::FocusLost => {
                if !self.suppress_auto_hide && is_hwnd_visible(self.hwnd) {
                    self.begin_hide();
                }
            }
            WindowCommand::QueryChanged(text, caret, anchor) => {
                self.cancel_hold_delete(false);
                let text_changed = self.state.query != text;
                self.state.query = text;
                self.state.caret = caret;
                self.state.selection_anchor = anchor;
                self.state.caret_visible = true;
                set_caret_blink_timer(self.hwnd, true);
                if text_changed {
                    self.recompute_results_inner(true);
                } else {
                    self.refresh_ghost_suggestion();
                    self.force_dirty = true;
                }
            }
            WindowCommand::AcceptGhost => {
                if !self.state.ghost_suggestion.is_empty()
                    && self.state.caret == self.state.query.len()
                    && self.state.selection_anchor == self.state.caret
                {
                    let mut completed = String::with_capacity(
                        self.state.query.len() + self.state.ghost_suggestion.len(),
                    );
                    completed.push_str(&self.state.query);
                    completed.push_str(&self.state.ghost_suggestion);
                    set_hwnd_input(self.hwnd, &completed);
                    self.state.caret = completed.len();
                    self.state.selection_anchor = completed.len();
                    self.state.query = completed;
                    self.state.ghost_suggestion.clear();
                    self.state.caret_visible = true;
                    set_caret_blink_timer(self.hwnd, true);
                    self.recompute_results_inner(true);
                }
            }
            WindowCommand::MoveSelection(delta) => {
                self.cancel_hold_delete(false);
                if self.state.mode == UiMode::MonitorControl {
                    let next = match (self.state.monitor_focus, delta >= 0) {
                        (None, true) => Some(0),
                        (None, false) => None,
                        (Some(0), false) => None,
                        (Some(i), false) => Some(i - 1),
                        (Some(i), true) => Some((i + 1).min(6)),
                    };
                    self.set_monitor_focus(next);
                    return;
                } else if self.state.mode == UiMode::ActionDrawer {
                    let count = self
                        .state
                        .results
                        .get(self.state.selected_index)
                        .map(|r| r.actions.len())
                        .unwrap_or(0);
                    if count > 0 {
                        let next = (self.state.selected_action as i32 + delta).rem_euclid(count as i32);
                        self.state.selected_action = next as usize;
                    }
                } else if self.state.mode == UiMode::Settings {
                    let count = self.state.plugin_toggles.len();
                    if count > 0 {
                        let next = (self.state.selected_index as i32 + delta).rem_euclid(count as i32);
                        self.state.selected_index = next as usize;
                    }
                } else if !self.state.results.is_empty() {
                    let count = self.state.results.len() as i32;
                    let next = (self.state.selected_index as i32 + delta).rem_euclid(count);
                    self.state.selected_index = next as usize;
                    self.sync_scroll();
                    self.request_selected_file_preview();
                    self.renderer.anim.trigger_preview_fade();
                }
                self.force_dirty = true;
            }
            WindowCommand::AdjustHorizontal(delta) => {
                if self.state.mode == UiMode::MonitorControl {
                    self.adjust_monitor_control(delta);
                } else if let Some(item) = self.state.results.get(self.state.selected_index).cloned() {
                    if let Some(crate::core::InlineControl::Slider { .. }) = item.inline_control {
                        let out = self.plugins.execute(&item.plugin_id, &item.id, ActionKind::Adjust(delta));
                        self.handle_outcome(out);
                    }
                }
            }
            WindowCommand::CycleCategory(delta) => {
                let pills = Category::PILLS;
                let cur = pills.iter().position(|c| *c == self.state.active_category).unwrap_or(0);
                let next = (cur as i32 + delta).rem_euclid(pills.len() as i32) as usize;
                let cat = pills[next];
                self.state.active_category = cat;
                if cat == Category::Monitor {
                    self.set_mode(UiMode::MonitorControl);
                    self.set_monitor_focus(None);
                } else if cat == Category::Clipboard {
                    self.set_mode(UiMode::Clipboard);
                    self.recompute_results();
                } else if cat == Category::All && self.state.query.trim().is_empty() {
                    self.state.results.clear();
                    self.state.total_matches = 0;
                    self.set_mode(UiMode::Compact);
                } else {
                    self.state.mode = UiMode::Search;
                    self.renderer.anim.set_target_height(UiMode::Search.target_height_dp());
                    self.recompute_results();
                }
            }
            WindowCommand::ToggleActionDrawer => {
                self.cancel_hold_delete(false);
                if self.state.mode == UiMode::MonitorControl {
                    let next = match self.state.monitor_focus {
                        None => Some(0),
                        Some(i) => Some((i + 1) % 7),
                    };
                    self.set_monitor_focus(next);
                } else if self.state.mode == UiMode::ActionDrawer {
                    self.set_mode(UiMode::Search);
                } else if self
                    .state
                    .results
                    .get(self.state.selected_index)
                    .map(|r| !r.actions.is_empty())
                    .unwrap_or(false)
                {
                    self.set_mode(UiMode::ActionDrawer);
                }
            }
            WindowCommand::ExecutePrimary => self.execute_action(ActionKind::Primary),
            WindowCommand::ExecuteElevated => self.execute_action(ActionKind::RunElevated),
            WindowCommand::ExecuteReveal => self.execute_action(ActionKind::Reveal),
            WindowCommand::ExecuteCopyPath => self.execute_action(ActionKind::CopyPath),
            WindowCommand::ReloadConfig => self.reload_config(),
            WindowCommand::WindowMoved(x, y) => {
                if self.config.remember_window_position {
                    self.config.window_x = Some(x);
                    self.config.window_y = Some(y);
                    let _ = save_config(&self.config);
                }
            }
            WindowCommand::ResetPosition => {
                self.config.window_x = None;
                self.config.window_y = None;
                let _ = save_config(&self.config);
                if is_hwnd_visible(self.hwnd) {
                    let mon = active_monitor_geometry();
                    let w_px = mon.dp_to_px(self.width_dp);
                    let h_px = mon.dp_to_px(self.state.mode.target_height_dp());
                    let (x, y) = mon.center_upper_third_origin(w_px, h_px);
                    move_hwnd_xy(self.hwnd, x, y);
                }
                self.set_toast("Window position reset");
            }
            WindowCommand::ThemeChanged(sys_dark) => {
                let effective_dark = match self.config.theme {
                    ThemeMode::System => sys_dark,
                    ThemeMode::Dark => true,
                    ThemeMode::Light => false,
                };
                let tokens = tokens_for_mode(effective_dark);
                self.state.theme_tokens = tokens;
                self.state.is_dark = tokens.is_dark;
                set_backdrop_hwnd(
                    self.hwnd,
                    tokens.is_dark,
                    self.config.use_acrylic,
                    self.config.theme == ThemeMode::System,
                );
                self.force_dirty = true;
            }
            WindowCommand::DisplayChanged => {
                let mon = active_monitor_geometry();
                self.dpi_scale = mon.dpi_scale.max(1.0);
                self.frame_tracker.set_target_hz(mon.refresh_hz);
                self.renderer.set_target_hz(mon.refresh_hz);
                self.plugins.refresh_monitor();
                self.force_dirty = true;
            }
            WindowCommand::ClipboardUpdated => {
                self.plugins.on_clipboard_changed(self.hwnd);
                if self.state.mode == UiMode::Clipboard {
                    self.recompute_results();
                }
            }
            WindowCommand::Escape => {
                self.cancel_hold_delete(false);
                if self.state.mode == UiMode::ActionDrawer {
                    self.set_mode(UiMode::Search);
                } else if self.state.mode == UiMode::MonitorControl
                    && self.state.monitor_focus.is_some()
                    && self.state.query.is_empty()
                {
                    self.set_monitor_focus(None);
                } else if matches!(self.state.mode, UiMode::MonitorControl | UiMode::Settings | UiMode::Clipboard)
                    || !self.state.query.is_empty()
                    || self.state.active_category != Category::All
                {
                    if !self.state.query.is_empty() {
                        clear_hwnd_input(self.hwnd);
                        self.state.query.clear();
                        self.state.ghost_suggestion.clear();
                        self.state.caret = 0;
                        self.state.selection_anchor = 0;
                    }
                    self.state.active_category = Category::All;
                    self.state.results.clear();
                    self.state.total_matches = 0;
                    self.set_mode(UiMode::Compact);
                } else {
                    self.begin_hide();
                }
            }
            WindowCommand::Quit => {
                self.shutdown();
            }
        }
    }

    fn on_mouse_move(&mut self, x_dp: f32, y_dp: f32) {
        if let Some(slider_idx) = self.dragging_slider {
            if let Some((hit_idx, norm)) = self.hit_layout.hit_monitor_slider(x_dp, y_dp) {
                if hit_idx == slider_idx {
                    let val = (norm * 100.0).round() as i32;
                    match slider_idx {
                        0 => {
                            self.state.monitor_status.brightness = val;
                            self.plugins.set_brightness(val);
                        }
                        1 => {
                            self.state.monitor_status.contrast = val;
                            self.plugins.set_contrast(val);
                        }
                        _ => {
                            self.state.monitor_status.volume = val;
                            self.plugins.set_volume(val);
                        }
                    }
                    self.force_dirty = true;
                }
            }
            return;
        }
        if let Some(row_idx) = self.hit_layout.hit_result(x_dp, y_dp) {
            if row_idx != self.state.selected_index {
                self.state.selected_index = row_idx;
                self.request_selected_file_preview();
                self.renderer.anim.trigger_preview_fade();
                self.force_dirty = true;
            }
        }
    }

    fn on_mouse_down(&mut self, x_dp: f32, y_dp: f32, double: bool) {
        self.dragging_slider = None;
        if HitLayout::contains(self.hit_layout.search_bar, x_dp, y_dp) {
            if self.state.mode == UiMode::ActionDrawer {
                self.set_mode(UiMode::Search);
            } else if self.state.mode == UiMode::MonitorControl {
                self.set_monitor_focus(None);
            }
            if double && !self.state.query.is_empty() {
                select_all_hwnd_input(self.hwnd);
            } else if !double {
                // Allow dragging the search bar smoothly (4 px threshold preserves clicks).
                begin_window_drag_hwnd(self.hwnd);
            }
            self.force_dirty = true;
            return;
        }
        if let Some(cat) = self.hit_layout.hit_category(x_dp, y_dp) {
            self.state.active_category = cat;
            if cat == Category::Monitor {
                self.set_mode(UiMode::MonitorControl);
            } else if cat == Category::Clipboard {
                self.set_mode(UiMode::Clipboard);
                self.recompute_results();
            } else {
                self.set_mode(UiMode::Search);
                self.recompute_results();
            }
            return;
        }
        if self.state.mode == UiMode::Settings {
            if let Some(idx) = self.hit_layout.hit_plugin_toggle(x_dp, y_dp) {
                self.state.selected_index = idx;
                self.execute_action(ActionKind::Primary);
            } else if !double {
                begin_window_drag_hwnd(self.hwnd);
            }
            return;
        }
        if self.state.mode == UiMode::MonitorControl {
            if let Some((idx, norm)) = self.hit_layout.hit_monitor_slider(x_dp, y_dp) {
                self.set_monitor_focus(Some(idx));
                self.dragging_slider = Some(idx);
                let val = (norm * 100.0).round() as i32;
                match idx {
                    0 => {
                        self.state.monitor_status.brightness = val;
                        self.plugins.set_brightness(val);
                    }
                    1 => {
                        self.state.monitor_status.contrast = val;
                        self.plugins.set_contrast(val);
                    }
                    _ => {
                        self.state.monitor_status.volume = val;
                        self.plugins.set_volume(val);
                    }
                }
                self.force_dirty = true;
                return;
            }
            if let Some(i) = self
                .hit_layout
                .monitor_inputs
                .iter()
                .find(|(_, r)| HitLayout::contains(*r, x_dp, y_dp))
                .map(|(i, _)| *i)
            {
                self.set_monitor_focus(Some(3));
                self.state.monitor_cursor_input = i;
                self.plugins.set_input(i);
                self.state.monitor_status = self.plugins.monitor_snapshot();
                self.force_dirty = true;
                return;
            }
            if let Some(i) = self
                .hit_layout
                .monitor_presets
                .iter()
                .find(|(_, r)| HitLayout::contains(*r, x_dp, y_dp))
                .map(|(i, _)| *i)
            {
                self.set_monitor_focus(Some(4));
                self.state.monitor_cursor_preset = i;
                self.plugins.set_preset(i);
                self.state.monitor_status = self.plugins.monitor_snapshot();
                self.force_dirty = true;
                return;
            }
            for (i, r) in self.hit_layout.monitor_kvm.iter().enumerate() {
                if HitLayout::contains(*r, x_dp, y_dp) {
                    self.set_monitor_focus(Some(5));
                    self.state.monitor_cursor_kvm = i;
                    self.set_toast("KVM switching is opt-in via monitor_profiles.toml");
                    return;
                }
            }
            if let Some(i) = self
                .hit_layout
                .monitor_layouts
                .iter()
                .find(|(_, r)| HitLayout::contains(*r, x_dp, y_dp))
                .map(|(i, _)| *i)
            {
                self.set_monitor_focus(Some(6));
                self.state.monitor_cursor_layout = i;
                self.state.monitor_status.active_layout = i;
                self.plugins.apply_layout(i);
                self.set_toast("Layout applied");
                return;
            }
            if !double {
                begin_window_drag_hwnd(self.hwnd);
            }
            return;
        }
        if let Some(cta_rect) = self.hit_layout.preview_cta
            && HitLayout::contains(cta_rect, x_dp, y_dp)
        {
            self.execute_action(ActionKind::Primary);
            return;
        }
        if let Some(action_idx) = self.hit_layout.hit_action(x_dp, y_dp) {
            self.state.selected_action = action_idx;
            let is_remove = self
                .state
                .results
                .get(self.state.selected_index)
                .and_then(|r| r.actions.get(action_idx))
                .map(|a| a.kind == ActionKind::Remove)
                .unwrap_or(false);
            if is_remove {
                self.hold_delete = Some(HoldDelete {
                    action_idx,
                    started: Instant::now(),
                    via_mouse: true,
                });
                self.state.hold_action_progress = Some((action_idx, 0.01));
                self.force_dirty = true;
                wake_message_loop_hwnd(self.hwnd);
            } else {
                self.execute_action(ActionKind::Primary);
            }
            return;
        }
        if let Some(row_idx) = self.hit_layout.hit_result(x_dp, y_dp) {
            self.state.selected_index = row_idx;
            if double {
                self.execute_action(ActionKind::Primary);
            } else {
                self.request_selected_file_preview();
                self.force_dirty = true;
            }
            return;
        }
        // Any non-interactive part of the container (footer, background, preview frame) can drag the window.
        if !double {
            begin_window_drag_hwnd(self.hwnd);
        }
    }

    fn on_mouse_up(&mut self) {
        self.dragging_slider = None;
        if let Some(hold) = self.hold_delete
            && hold.via_mouse
        {
            self.cancel_hold_delete(true);
        }
    }

    fn on_mouse_wheel(&mut self, delta: i32) {
        let step = if delta > 0 { -1 } else { 1 };
        self.on_command(WindowCommand::MoveSelection(step));
    }

    fn on_app_message(&mut self, msg: u32, wparam: WPARAM, _lparam: LPARAM) {
        match msg {
            WM_APP_INDEX_READY => {
                if is_hwnd_visible(self.hwnd) {
                    self.recompute_results();
                }
            }
            WM_APP_ICON_READY => {
                self.drain_ready_icons();
            }
            WM_APP_PLUGIN_INVALIDATE => {
                if is_hwnd_visible(self.hwnd) {
                    self.recompute_results();
                }
            }
            WM_APP_MONITOR_STATE => {
                self.state.monitor_status = self.plugins.monitor_snapshot();
                self.force_dirty = true;
            }
            WM_APP_IDLE_TRIM => {
                if !is_hwnd_visible(self.hwnd) {
                    self.renderer.clear_text_caches();
                    trim_working_set();
                }
            }
            WM_APP_CARET_BLINK => {
                if is_hwnd_visible(self.hwnd) && self.state.caret == self.state.selection_anchor {
                    self.state.caret_visible = !self.state.caret_visible;
                    self.force_dirty = true;
                }
            }
            WM_APP_OPEN_SETTINGS => {
                self.set_mode(UiMode::Settings);
            }
            WM_APP_SETTINGS_SPACE => {
                if self.state.mode == UiMode::Settings {
                    self.execute_action(ActionKind::Primary);
                }
            }
            WM_APP_EXEC_SECONDARY => {
                self.execute_action(ActionKind::Secondary);
            }
            WM_APP_HOTKEY_GUARD_CHANGED => {
                self.state.plugin_toggles = self.build_settings_toggles();
                self.force_dirty = true;
            }
            WM_APP_ENTER_UP => {
                if let Some(hold) = self.hold_delete
                    && !hold.via_mouse
                {
                    self.cancel_hold_delete(true);
                }
            }
            WM_APP_SHIFT_TAB => {
                if self.state.mode == UiMode::MonitorControl {
                    let next = match self.state.monitor_focus {
                        None => Some(6),
                        Some(0) => None,
                        Some(i) => Some(i - 1),
                    };
                    self.set_monitor_focus(next);
                }
            }
            WM_APP_SELECT_CATEGORY => {
                if let Some(&cat) = Category::PILLS.get(wparam.0) {
                    self.state.active_category = cat;
                    if cat == Category::Monitor {
                        self.set_mode(UiMode::MonitorControl);
                    } else if cat == Category::Clipboard {
                        self.set_mode(UiMode::Clipboard);
                        self.recompute_results();
                    } else {
                        self.set_mode(UiMode::Search);
                        self.recompute_results();
                    }
                }
            }
            _ => {}
        }
    }

    fn wait_for_frame_latency(&self, timeout_ms: u32) {
        self.renderer.wait_for_frame_latency(timeout_ms);
    }

    fn on_tick_and_present(&mut self) -> bool {
        if !is_hwnd_visible(self.hwnd) && !self.renderer.is_animating() {
            return false;
        }

        self.maybe_clear_toast();

        // Short-circuit idle hover / no-op events so settled mouse movement costs 0 FPS.
        if !self.force_dirty && !self.renderer.is_animating() && self.hold_delete.is_none() {
            return false;
        }

        self.sync_window_height_if_needed();

        let mut holding_delete = false;
        if let Some(hold) = self.hold_delete {
            let progress = (hold.started.elapsed().as_secs_f32() / HOLD_DELETE_DURATION_S).clamp(0.0, 1.0);
            if progress >= 1.0 {
                self.hold_delete = None;
                self.state.hold_action_progress = None;
                self.execute_confirmed_remove();
            } else {
                self.state.hold_action_progress = Some((hold.action_idx, progress));
                holding_delete = true;
            }
        }

        let still_animating = self
            .renderer
            .render_frame(&self.state, &mut self.hit_layout);
        self.frame_tracker.mark_frame_presented();
        self.force_dirty = false;

        if self.renderer.is_closing() && !still_animating {
            self.finish_hide();
            return false;
        }
        if !still_animating && !holding_delete {
            self.frame_tracker.pause_idle();
        }
        still_animating || holding_delete || self.force_dirty
    }

    fn on_resize(&mut self, width_px: u32, height_px: u32, dpi_scale: f32) {
        self.dpi_scale = dpi_scale.max(1.0);
        let (cur_w, cur_h) = self.renderer.surface_size_px();
        let dpi_changed = (self.dpi_scale - self.renderer.surface_dpi_scale()).abs() >= 0.001;
        if width_px != cur_w || height_px > cur_h || dpi_changed {
            let _ = self.renderer.resize(width_px, height_px, self.dpi_scale);
            self.force_dirty = true;
        }
    }
}

/// Pure mode/category state resolver used by `recompute_results_inner`.
/// Ensures typing/deleting out of `MonitorControl`/`Settings`/`ActionDrawer`
/// never traps focus or leaves stale results when the input box is cleared.
pub(crate) fn resolve_mode_for_query(
    trimmed: &str,
    active_category: Category,
    current_mode: UiMode,
    text_changed: bool,
) -> (UiMode, Category) {
    if trimmed.eq_ignore_ascii_case("guz settings")
        || trimmed.eq_ignore_ascii_case(">settings")
        || trimmed.eq_ignore_ascii_case("guz plugins")
    {
        return (UiMode::Settings, active_category);
    }
    if trimmed.eq_ignore_ascii_case("monitor") || trimmed.eq_ignore_ascii_case("dell") {
        return (UiMode::MonitorControl, active_category);
    }
    let lower = trimmed.to_ascii_lowercase();
    if matches!(lower.as_str(), "clipboard" | "clip" | "cb")
        || lower.starts_with("clipboard ")
        || lower.starts_with("clip ")
        || lower.starts_with("cb ")
    {
        return (UiMode::Clipboard, Category::Clipboard);
    }
    if trimmed.is_empty() {
        if !text_changed && active_category == Category::Monitor {
            return (UiMode::MonitorControl, Category::Monitor);
        }
        if !text_changed && current_mode == UiMode::Clipboard {
            return (UiMode::Clipboard, Category::Clipboard);
        }
        if !text_changed && active_category != Category::All {
            return (UiMode::Search, active_category);
        }
        return (UiMode::Compact, Category::All);
    }
    let next_cat = if matches!(
        current_mode,
        UiMode::MonitorControl | UiMode::Settings | UiMode::ActionDrawer
    ) && active_category == Category::Monitor
    {
        Category::All
    } else if current_mode == UiMode::Clipboard {
        Category::All
    } else {
        active_category
    };
    (UiMode::Search, next_cat)
}

fn build_settings_toggles_from(
    plugins: &PluginManager,
    config: &AppConfig,
    hwnd: HWND,
) -> Vec<PluginToggle> {
    let mut toggles = plugins.toggles();
    toggles.push(PluginToggle {
        id: "setting:pause-fullscreen",
        name: "Pause in Fullscreen / Games",
        description: "Auto-disable Alt+Space in games & fullscreen apps (config.toml disabled_apps)",
        enabled: config.pause_in_fullscreen,
    });
    toggles.push(PluginToggle {
        id: "setting:manual-pause",
        name: "Game Mode (Pause Hotkey)",
        description: "Manually pause global hotkey (also in tray menu)",
        enabled: is_hotkey_manual_paused_hwnd(hwnd),
    });
    toggles.push(PluginToggle {
        id: "setting:remember-pos",
        name: "Remember Window Position",
        description: "Drag search bar or container to move; reset anytime from tray menu",
        enabled: config.remember_window_position,
    });
    toggles
}

fn resolve_is_dark(cfg: &AppConfig) -> bool {
    match cfg.theme {
        ThemeMode::System => system_is_dark(),
        ThemeMode::Dark => true,
        ThemeMode::Light => false,
    }
}

fn indexer_config_from(cfg: &AppConfig) -> IndexerConfig {
    IndexerConfig {
        path_bins: PathScanConfig {
            custom_dirs: cfg.custom_exe_dirs.iter().map(PathBuf::from).collect(),
            include_path_env: cfg.scan_path_bins,
            max_entries: 400,
            max_per_dir: 120,
        },
    }
}

/// Interactive desktop application entry point.
pub fn run_interactive() {
    enable_per_monitor_dpi_v2();
    let Some(_instance_guard) = acquire_single_instance() else {
        return;
    };

    let config = load_config();
    let profiles = load_monitor_profiles();
    let is_dark = resolve_is_dark(&config);

    let Ok(mut host) = WindowHost::create(is_dark, config.use_acrylic) else {
        return;
    };
    let Ok(mut app) = GuzApp::new(&mut host, config, profiles, false) else {
        return;
    };

    // Show immediately on first launch so users get instant visual feedback.
    app.show_overlay();
    host.run_event_loop(&mut app);
    app.shutdown();
}

/// Automated Day-0 performance smoke test (`guz.exe --perf-smoke --out <json>`).
///
/// Creates the real Win32 + Direct2D/DirectComposition window (probe-only monitor,
/// ZERO DDC/CI writes), renders 120 real animated frames, benchmarks 2,000-item
/// fuzzy matching, measures 2 s settled idle CPU%, and writes JSON telemetry.
pub fn run_perf_smoke(out_path: &str) {
    enable_per_monitor_dpi_v2();

    let mut config = AppConfig::default();
    config.enabled_plugins.monitor = false; // Zero I2C side-effects during perf smoke
    config.enabled_plugins.files = false;   // Keep smoke deterministic across machines
    let profiles = load_monitor_profiles();
    let is_dark = resolve_is_dark(&config);

    let startup_start = qpc_now_ticks();
    let Ok(mut host) = WindowHost::create(is_dark, false) else {
        return;
    };
    host.set_suppress_focus_hide(true);
    let Ok(mut app) = GuzApp::new(&mut host, config, profiles, true) else {
        return;
    };
    let startup_warmup_ms = ticks_to_ms(qpc_now_ticks() - startup_start, app.qpc_freq) as f32;
    app.suppress_auto_hide = true;
    set_suppress_focus_hide_hwnd(host.hwnd(), true);

    // 1. Measure first visible wake-to-first-frame latency (post startup warm-up)
    app.show_overlay();
    let cold_wake_ms = app.frame_tracker.wake_to_frame_ms();

    // 2. Benchmark fuzzy search over 2,000 synthetic apps (reused matcher buffers)
    let synth = build_synthetic_index(2_000);
    let frec = FrecencyStore::in_memory();
    let mut matcher = FuzzyMatcher::new();
    let mut buf = Vec::with_capacity(16);
    let queries = ["vs", "brave", "term", "dell", "calc", "audio", "spot", "dock"];
    let q_start = qpc_now_ticks();
    for _ in 0..5 {
        for q in &queries {
            buf.clear();
            let _ = matcher.match_apps(q, &synth, &frec, 8, &mut buf);
        }
    }
    let avg_query_us = (ticks_to_ms(qpc_now_ticks() - q_start, app.qpc_freq) * 1000.0
        / (queries.len() * 5) as f64) as f32;
    app.frame_tracker.record_query_us(avg_query_us);

    // Populate a rich search state with real results for the 120-frame animation run
    set_hwnd_input(host.hwnd(), "br");
    app.state.query = "br".to_string();
    app.state.caret = 2;
    app.state.selection_anchor = 2;
    app.state.mode = UiMode::Search;
    app.state.results = buf.clone();
    app.state.total_matches = 120;
    app.sync_window_height_if_needed();
    app.renderer.snap_height_dp(UiMode::Search.target_height_dp());
    app.renderer.anim.trigger_preview_fade();

    // 3. Render 120 real Direct2D frames exercising springs + glass
    app.frame_tracker.reset_samples();
    for i in 0..120usize {
        if i % 18 == 0 && !app.state.results.is_empty() {
            app.state.selected_index = (app.state.selected_index + 1) % app.state.results.len();
            app.renderer.anim.trigger_preview_fade();
        }
        app.renderer.draw_synthetic_perf_frame(&app.state);
        app.frame_tracker.mark_frame_presented();
    }

    // 4. Wait (bounded) for initial background Indexer pass so idle CPU reflects true settled state,
    //    and honestly capture peak active WS/Private AFTER Shell/AppsFolder DLLs are loaded.
    let idx_wait_start = Instant::now();
    while app.indexer.snapshot().generation == 0 && idx_wait_start.elapsed() < Duration::from_secs(3) {
        std::thread::sleep(Duration::from_millis(10));
    }
    let indexer_startup_ms = ticks_to_ms(qpc_now_ticks() - startup_start, app.qpc_freq) as f32;
    let active_metrics = app.sampler.refresh_memory_only();

    // 5. Hide to tray and simulate 45 s settled idle trim, then measure idle CPU% over 2 seconds
    app.finish_hide();
    trim_working_set();
    let _ = app.sampler.sample(); // reset CPU & capture idle-trimmed WS baseline
    std::thread::sleep(Duration::from_secs(2));
    let idle_metrics = app.sampler.sample();

    // 6. Measure warm wake-to-first-frame straight out of hidden trimmed idle
    let warm_start = qpc_now_ticks();
    app.show_overlay();
    let warm_wake_ms = ticks_to_ms(qpc_now_ticks() - warm_start, app.qpc_freq) as f32;

    // Preserve Step 1 wake and Step 2 2,000-item query telemetry in final snapshot.
    app.frame_tracker.set_wake_to_frame_ms(cold_wake_ms);
    app.frame_tracker.record_query_us(avg_query_us);

    let exe_bytes = std::env::current_exe()
        .and_then(|p| std::fs::metadata(p))
        .map(|m| m.len())
        .unwrap_or(0);
    let final_snap = app.frame_tracker.snapshot(&idle_metrics);
    let breakdown = SmokeBreakdown {
        active_working_set_mb: active_metrics.working_set_mb,
        idle_trimmed_working_set_mb: idle_metrics.working_set_mb,
        startup_warmup_ms,
        warm_wake_ms,
        indexer_startup_ms,
    };
    let json = snapshot_to_json_extended(
        &final_snap,
        exe_bytes,
        synth.entries.len(),
        idle_metrics.cpu_percent,
        &breakdown,
    );
    if let Some(parent) = std::path::Path::new(out_path).parent() {
        let _ = std::fs::create_dir_all(parent);
    }
    let _ = std::fs::write(out_path, json);
    app.shutdown();
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn query_mode_transitions_never_trap_focus() {
        assert_eq!(
            resolve_mode_for_query("", Category::All, UiMode::Compact, true),
            (UiMode::Compact, Category::All)
        );
        assert_eq!(
            resolve_mode_for_query("dell", Category::All, UiMode::Search, true),
            (UiMode::MonitorControl, Category::All)
        );
        assert_eq!(
            resolve_mode_for_query("del", Category::All, UiMode::MonitorControl, true),
            (UiMode::Search, Category::All)
        );
        assert_eq!(
            resolve_mode_for_query("", Category::All, UiMode::MonitorControl, true),
            (UiMode::Compact, Category::All)
        );
        assert_eq!(
            resolve_mode_for_query("", Category::All, UiMode::Settings, true),
            (UiMode::Compact, Category::All)
        );
        assert_eq!(
            resolve_mode_for_query("brave", Category::Monitor, UiMode::MonitorControl, true),
            (UiMode::Search, Category::All)
        );
        assert_eq!(
            resolve_mode_for_query("", Category::Monitor, UiMode::MonitorControl, false),
            (UiMode::MonitorControl, Category::Monitor)
        );
        assert_eq!(
            resolve_mode_for_query("", Category::Monitor, UiMode::MonitorControl, true),
            (UiMode::Compact, Category::All)
        );
        assert_eq!(
            resolve_mode_for_query("settings", Category::All, UiMode::Search, true),
            (UiMode::Search, Category::All)
        );
        assert_eq!(
            resolve_mode_for_query("guz settings", Category::All, UiMode::Search, true),
            (UiMode::Settings, Category::All)
        );
        assert_eq!(
            resolve_mode_for_query(">settings", Category::All, UiMode::Search, true),
            (UiMode::Settings, Category::All)
        );
        assert_eq!(
            resolve_mode_for_query("clipboard", Category::All, UiMode::Search, true),
            (UiMode::Clipboard, Category::Clipboard)
        );
        assert_eq!(
            resolve_mode_for_query("clip rust", Category::All, UiMode::Search, true),
            (UiMode::Clipboard, Category::Clipboard)
        );
        assert_eq!(
            resolve_mode_for_query("", Category::Clipboard, UiMode::Clipboard, true),
            (UiMode::Compact, Category::All)
        );
    }

    #[test]
    fn ghost_suffix_completes_top_result_history_and_commands() {
        let mut frec = FrecencyStore::in_memory();
        let ctx = PredictionContext::default();
        frec.record_interaction_at("sys:lang", "language", &ctx, epoch_now_s());

        let brave = crate::core::ResultItem {
            id: "app:brave".into(),
            plugin_id: "apps",
            category: Category::Apps,
            title: "Brave Browser".into(),
            subtitle: String::new(),
            score: 900,
            icon: IconRef::Builtin(crate::core::BuiltinIcon::App),
            shortcut_hint: None,
            badge: None,
            inline_control: None,
            preview_meta: Vec::new(),
            actions: Vec::new(),
        };

        // Top result title takes priority.
        assert_eq!(
            compute_ghost_suffix(UiMode::Search, "br", 2, 2, &[brave.clone()], &frec),
            "ave Browser"
        );
        // Caret not at end suppresses ghost text.
        assert_eq!(
            compute_ghost_suffix(UiMode::Search, "br", 1, 1, &[brave.clone()], &frec),
            ""
        );
        // Learned query history completes non-app searches.
        assert_eq!(
            compute_ghost_suffix(UiMode::Search, "lan", 3, 3, &[], &frec),
            "guage"
        );
        // Built-in command keyword fallback for >= 2 chars.
        assert_eq!(
            compute_ghost_suffix(UiMode::Search, "mo", 2, 2, &[], &frec),
            "nitor"
        );
        // Calculator expressions never show ghost noise.
        let mut calc = brave;
        calc.inline_control = Some(InlineControl::CalcHero {
            expression: "2+2".into(),
            value: "4".into(),
            badge: Some("Calc".into()),
            secondary: None,
        });
        assert_eq!(
            compute_ghost_suffix(UiMode::Search, "2+2", 3, 3, &[calc], &frec),
            ""
        );
    }
}

#[inline]
fn epoch_now_s() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_secs())
        .unwrap_or(0)
}

fn compute_ghost_suffix(
    mode: UiMode,
    query: &str,
    caret: usize,
    selection_anchor: usize,
    results: &[crate::core::ResultItem],
    frecency: &FrecencyStore,
) -> String {
    if mode != UiMode::Search
        || query.is_empty()
        || caret != query.len()
        || selection_anchor != caret
        || query.starts_with(char::is_whitespace)
    {
        return String::new();
    }

    if let Some(top) = results.first() {
        if matches!(top.inline_control, Some(InlineControl::CalcHero { .. })) {
            return String::new();
        }
        if let Some(suffix) = case_insensitive_suffix(&top.title, query) {
            return suffix.to_string();
        }
    }

    if let Some(suffix) = frecency.suggest_history_suffix(query) {
        return suffix;
    }

    if query.chars().count() >= 2 {
        for &cmd in COMMAND_AUTOCOMPLETE_WORDS {
            if let Some(suffix) = case_insensitive_suffix(cmd, query) {
                return suffix.to_string();
            }
        }
    }

    String::new()
}
