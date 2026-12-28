//! Zero-overhead static plugin registry & router for Guz.

#![allow(dead_code)]

use crate::core::{
    ActionKind, Category, ExecOutcome, LauncherPlugin, MonitorSnapshot, PluginToggle, QueryCtx,
    ResultItem,
};
use crate::settings::{AppConfig, EnabledPlugins, MonitorProfileConfig};
use windows::Win32::Foundation::HWND;

#[cfg(feature = "plugin-calc")]
pub mod calc;
#[cfg(feature = "plugin-clipboard")]
pub mod clipboard;
#[cfg(feature = "plugin-monitor")]
pub mod dell_monitor;
#[cfg(feature = "plugin-files")]
pub mod files;
#[cfg(feature = "plugin-system")]
pub mod system;

pub struct PluginManager {
    enabled: EnabledPlugins,
    #[cfg(feature = "plugin-calc")]
    calc: calc::CalcPlugin,
    #[cfg(feature = "plugin-system")]
    system: system::SystemPlugin,
    #[cfg(feature = "plugin-clipboard")]
    clipboard: clipboard::ClipboardPlugin,
    #[cfg(feature = "plugin-monitor")]
    monitor: dell_monitor::DellMonitorPlugin,
    #[cfg(feature = "plugin-files")]
    files: files::FilesPlugin,
}

impl PluginManager {
    pub fn new(
        config: &AppConfig,
        monitor_profiles: Vec<MonitorProfileConfig>,
        notify_hwnd_raw: isize,
        probe_only: bool,
    ) -> Self {
        let _ = (&monitor_profiles, notify_hwnd_raw, probe_only);
        Self {
            enabled: config.enabled_plugins.clone(),
            #[cfg(feature = "plugin-calc")]
            calc: calc::CalcPlugin::new(),
            #[cfg(feature = "plugin-system")]
            system: system::SystemPlugin::new(),
            #[cfg(feature = "plugin-clipboard")]
            clipboard: clipboard::ClipboardPlugin::new(),
            #[cfg(feature = "plugin-monitor")]
            monitor: dell_monitor::DellMonitorPlugin::new_with_enabled(
                monitor_profiles,
                notify_hwnd_raw,
                probe_only,
                config.enabled_plugins.monitor,
            ),
            #[cfg(feature = "plugin-files")]
            files: files::FilesPlugin::new(
                files::FileIndexConfig::from_parts(
                    config.file_search_roots.clone(),
                    config.file_search_exclude_dirs.clone(),
                    config.file_search_max_files,
                    config.file_search_max_ram_mb,
                    config.file_search_max_depth,
                ),
                notify_hwnd_raw,
            ),
        }
    }

    pub fn set_notify_hwnd(&self, hwnd_raw: isize) {
        let _ = hwnd_raw;
        #[cfg(feature = "plugin-monitor")]
        self.monitor.set_notify_hwnd(hwnd_raw);
        #[cfg(feature = "plugin-files")]
        self.files.set_notify_hwnd(hwnd_raw);
    }

    pub fn enabled_plugins(&self) -> &EnabledPlugins {
        &self.enabled
    }

    pub fn sync_enabled(&mut self, enabled: EnabledPlugins) {
        self.enabled = enabled;
    }

    pub fn set_enabled(&mut self, id: &str, enabled: bool) {
        self.enabled.set_enabled(id, enabled);
        #[cfg(feature = "plugin-monitor")]
        if id == "monitor" && enabled {
            self.monitor.ensure_worker_started();
            self.monitor.refresh();
        }
        #[cfg(feature = "plugin-clipboard")]
        if id == "clipboard" && !enabled {
            self.clipboard.clear();
        }
    }

    pub fn toggles(&self) -> Vec<PluginToggle> {
        let mut out = Vec::with_capacity(5);
        #[cfg(feature = "plugin-calc")]
        out.push(PluginToggle {
            id: self.calc.id(),
            name: self.calc.name(),
            description: self.calc.description(),
            enabled: self.enabled.calc,
        });
        #[cfg(feature = "plugin-system")]
        out.push(PluginToggle {
            id: self.system.id(),
            name: self.system.name(),
            description: self.system.description(),
            enabled: self.enabled.system,
        });
        #[cfg(feature = "plugin-clipboard")]
        out.push(PluginToggle {
            id: self.clipboard.id(),
            name: self.clipboard.name(),
            description: self.clipboard.description(),
            enabled: self.enabled.clipboard,
        });
        #[cfg(feature = "plugin-monitor")]
        out.push(PluginToggle {
            id: self.monitor.id(),
            name: self.monitor.name(),
            description: self.monitor.description(),
            enabled: self.enabled.monitor,
        });
        #[cfg(feature = "plugin-files")]
        out.push(PluginToggle {
            id: self.files.id(),
            name: self.files.name(),
            description: self.files.description(),
            enabled: self.enabled.files,
        });
        out
    }

    pub fn query(&self, ctx: &QueryCtx<'_>, out: &mut Vec<ResultItem>) {
        // Explicit prefix routing (`mon ...`, `cb ...`): route only to the matching plugin.
        let mut matched_prefix = false;
        self.for_each_plugin(|plugin| {
            if matched_prefix {
                return;
            }
            if let Some(stripped) = strip_plugin_prefix(plugin, ctx.trimmed) {
                matched_prefix = true;
                if self.enabled.is_enabled(plugin.id()) {
                    let sub_ctx = QueryCtx {
                        raw_query: ctx.raw_query,
                        trimmed: stripped,
                        active_category: plugin.category(),
                        index: ctx.index,
                        max_results: ctx.max_results,
                    };
                    plugin.query(&sub_ctx, out);
                }
            }
        });
        if matched_prefix {
            return;
        }

        self.for_each_plugin(|plugin| {
            if !self.enabled.is_enabled(plugin.id()) {
                return;
            }
            if ctx.active_category != Category::All && ctx.active_category != plugin.category() {
                return;
            }
            plugin.query(ctx, out);
        });
    }

    pub fn execute(&self, plugin_id: &str, item_id: &str, action: ActionKind) -> ExecOutcome {
        let mut outcome = None;
        self.for_each_plugin(|plugin| {
            if outcome.is_none() && plugin.id() == plugin_id {
                outcome = Some(plugin.execute(item_id, action));
            }
        });
        outcome.unwrap_or(ExecOutcome::KeepOpen { toast: None })
    }

    pub fn status_badge(&self) -> Option<String> {
        #[cfg(feature = "plugin-monitor")]
        if self.enabled.monitor {
            return self.monitor.status_badge();
        }
        None
    }

    pub fn shutdown(&mut self) {
        #[cfg(feature = "plugin-monitor")]
        self.monitor.shutdown();
        #[cfg(feature = "plugin-calc")]
        self.calc.shutdown();
        #[cfg(feature = "plugin-system")]
        self.system.shutdown();
        #[cfg(feature = "plugin-clipboard")]
        self.clipboard.shutdown();
        #[cfg(feature = "plugin-files")]
        self.files.shutdown();
    }

    // Direct fast hooks for `src/app.rs`

    pub fn on_clipboard_changed(&self, hwnd: HWND) {
        let _ = hwnd;
        #[cfg(feature = "plugin-clipboard")]
        if self.enabled.clipboard {
            self.clipboard.on_clipboard_changed(hwnd);
        }
    }

    pub fn monitor_snapshot(&self) -> MonitorSnapshot {
        #[cfg(feature = "plugin-monitor")]
        {
            self.monitor.monitor_snapshot()
        }
        #[cfg(not(feature = "plugin-monitor"))]
        {
            MonitorSnapshot::default()
        }
    }

    pub fn set_brightness(&self, v: i32) {
        let _ = v;
        #[cfg(feature = "plugin-monitor")]
        if self.enabled.monitor {
            self.monitor.set_brightness(v);
        }
    }

    pub fn set_contrast(&self, v: i32) {
        let _ = v;
        #[cfg(feature = "plugin-monitor")]
        if self.enabled.monitor {
            self.monitor.set_contrast(v);
        }
    }

    pub fn set_volume(&self, v: i32) {
        let _ = v;
        #[cfg(feature = "plugin-monitor")]
        if self.enabled.monitor {
            self.monitor.set_volume(v);
        }
    }

    pub fn set_input(&self, idx: usize) {
        let _ = idx;
        #[cfg(feature = "plugin-monitor")]
        if self.enabled.monitor {
            self.monitor.set_input(idx);
        }
    }

    pub fn set_preset(&self, idx: usize) {
        let _ = idx;
        #[cfg(feature = "plugin-monitor")]
        if self.enabled.monitor {
            self.monitor.set_preset(idx);
        }
    }

    pub fn apply_layout(&self, idx: usize) {
        let _ = idx;
        #[cfg(feature = "plugin-monitor")]
        if self.enabled.monitor {
            self.monitor.apply_layout(idx);
        }
    }

    pub fn refresh_monitor(&self) {
        #[cfg(feature = "plugin-monitor")]
        if self.enabled.monitor {
            self.monitor.refresh();
        }
    }

    pub fn refresh_files(&self) {
        #[cfg(feature = "plugin-files")]
        self.files.refresh_index();
    }

    pub fn update_file_config(&self, config: &AppConfig) {
        let _ = config;
        #[cfg(feature = "plugin-files")]
        self.files.update_config(files::FileIndexConfig::from_parts(
            config.file_search_roots.clone(),
            config.file_search_exclude_dirs.clone(),
            config.file_search_max_files,
            config.file_search_max_ram_mb,
            config.file_search_max_depth,
        ));
    }

    pub fn request_file_preview(&self, item_id: &str) {
        let _ = item_id;
        #[cfg(feature = "plugin-files")]
        if self.enabled.files {
            self.files.request_preview_for_id(item_id);
        }
    }

    fn for_each_plugin(&self, mut f: impl FnMut(&dyn LauncherPlugin)) {
        #[cfg(feature = "plugin-calc")]
        f(&self.calc);
        #[cfg(feature = "plugin-clipboard")]
        f(&self.clipboard);
        #[cfg(feature = "plugin-monitor")]
        f(&self.monitor);
        #[cfg(feature = "plugin-system")]
        f(&self.system);
        #[cfg(feature = "plugin-files")]
        f(&self.files);
    }
}

fn strip_plugin_prefix<'a>(plugin: &dyn LauncherPlugin, trimmed: &'a str) -> Option<&'a str> {
    let prefix = plugin.prefix();
    if prefix.is_empty() || trimmed.len() < prefix.len() {
        return None;
    }
    if !trimmed.as_bytes()[..prefix.len()].eq_ignore_ascii_case(prefix.as_bytes()) {
        return None;
    }
    let rest = &trimmed[prefix.len()..];
    if rest.is_empty() {
        return Some("");
    }
    if rest.starts_with(char::is_whitespace) {
        return Some(rest.trim_start());
    }
    None
}
