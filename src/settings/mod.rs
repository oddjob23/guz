//! Persistent TOML configuration and monitor hardware profiles for Guz.

#![allow(dead_code)]

use serde::{Deserialize, Serialize};
use std::fs;
use std::io;
use std::path::{Path, PathBuf};
use windows::Win32::System::Com::CoTaskMemFree;
use windows::Win32::UI::Shell::{
    FOLDERID_Desktop, FOLDERID_Documents, FOLDERID_Downloads, FOLDERID_Music, FOLDERID_Pictures,
    FOLDERID_Videos, KF_FLAG_DEFAULT, SHGetKnownFolderPath,
};

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, Default)]
pub enum ThemeMode {
    #[default]
    System,
    Dark,
    Light,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub struct EnabledPlugins {
    pub calc: bool,
    pub system: bool,
    pub clipboard: bool,
    pub monitor: bool,
    pub files: bool,
}

impl Default for EnabledPlugins {
    fn default() -> Self {
        Self {
            calc: true,
            system: true,
            clipboard: true,
            monitor: true,
            files: true,
        }
    }
}

impl EnabledPlugins {
    pub fn is_enabled(&self, id: &str) -> bool {
        match id {
            "calc" => self.calc,
            "system" => self.system,
            "clipboard" => self.clipboard,
            "monitor" => self.monitor,
            "files" => self.files,
            _ => true,
        }
    }

    pub fn set_enabled(&mut self, id: &str, enabled: bool) {
        match id {
            "calc" => self.calc = enabled,
            "system" => self.system = enabled,
            "clipboard" => self.clipboard = enabled,
            "monitor" => self.monitor = enabled,
            "files" => self.files = enabled,
            _ => {}
        }
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(default)]
pub struct AppConfig {
    pub hotkey: String,
    pub use_acrylic: bool,
    pub theme: ThemeMode,
    pub max_results: usize,
    pub pause_in_fullscreen: bool,
    pub remember_window_position: bool,
    pub window_x: Option<i32>,
    pub window_y: Option<i32>,
    pub disabled_apps: Vec<String>,
    pub custom_exe_dirs: Vec<String>,
    #[serde(default = "default_file_search_roots")]
    pub file_search_roots: Vec<String>,
    pub file_search_exclude_dirs: Vec<String>,
    pub file_search_max_files: usize,
    pub file_search_max_ram_mb: usize,
    pub file_search_max_depth: usize,
    pub scan_path_bins: bool,
    pub enabled_plugins: EnabledPlugins,
}

impl Default for AppConfig {
    fn default() -> Self {
        Self {
            hotkey: "Alt+Space".to_string(),
            use_acrylic: false,
            theme: ThemeMode::System,
            max_results: 8,
            pause_in_fullscreen: true,
            remember_window_position: true,
            window_x: None,
            window_y: None,
            disabled_apps: Vec::new(),
            custom_exe_dirs: Vec::new(),
            file_search_roots: default_file_search_roots(),
            file_search_exclude_dirs: default_file_search_exclude_dirs(),
            file_search_max_files: 250_000,
            file_search_max_ram_mb: 128,
            file_search_max_depth: 12,
            scan_path_bins: false,
            enabled_plugins: EnabledPlugins::default(),
        }
    }
}

impl AppConfig {
    pub fn is_plugin_enabled(&self, id: &str) -> bool {
        self.enabled_plugins.is_enabled(id)
    }

    pub fn set_plugin_enabled(&mut self, id: &str, enabled: bool) {
        self.enabled_plugins.set_enabled(id, enabled);
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct VcpValueEntry {
    pub code: u8,
    pub label: String,
    #[serde(default)]
    pub verified: bool,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(default)]
pub struct MonitorQuirks {
    /// Dell U3225QE returns `0x0F0F` for `0x60` (DP1 duplicated across high/low byte).
    pub mask_vcp_60_low_byte: bool,
    /// Dell U3225QE reports bogus `max = 0x0E` on `0x60` even though DP1 is `0x0F`.
    pub ignore_vcp_60_max: bool,
    /// Skip `GetCapabilitiesStringLength` when known broken on GPU/driver combo.
    pub skip_caps_string: bool,
    /// Transient `dxva2.dll` errors that warrant retry with backoff + jitter.
    pub retry_on_errors: Vec<u32>,
    /// Minimum spacing between consecutive DDC/CI commands on the same monitor.
    pub min_command_spacing_ms: u64,
    /// Maximum retries for transient DDC/CI errors.
    pub max_retries: u32,
}

impl Default for MonitorQuirks {
    fn default() -> Self {
        Self {
            mask_vcp_60_low_byte: false,
            ignore_vcp_60_max: false,
            skip_caps_string: false,
            retry_on_errors: vec![0xC026_2589, 0xC026_258B],
            min_command_spacing_ms: 50,
            max_retries: 3,
        }
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(default)]
pub struct MonitorProfileConfig {
    pub pnp_id: String,
    pub vendor: String,
    pub model: String,
    pub verified_firmware_c9: Vec<u16>,
    pub quirks: MonitorQuirks,
    pub inputs: Vec<VcpValueEntry>,
    pub presets: Vec<VcpValueEntry>,
    /// Explicit opt-in required before writing Dell vendor KVM register `0xE7`.
    pub allow_experimental_kvm: bool,
    /// Explicit opt-in required before writing Dell vendor PBP registers `0xE8`/`0xE9`.
    pub allow_experimental_pbp: bool,
}

impl Default for MonitorProfileConfig {
    fn default() -> Self {
        Self::dell_u3225qe()
    }
}

impl MonitorProfileConfig {
    /// Pre-seeded live-verified hardware profile for Dell U3225QE (`DEL436F`, FW `0x4101`).
    pub fn dell_u3225qe() -> Self {
        Self {
            pnp_id: "DEL436F".to_string(),
            vendor: "Dell".to_string(),
            model: "U3225QE".to_string(),
            verified_firmware_c9: vec![0x4101],
            quirks: MonitorQuirks {
                mask_vcp_60_low_byte: true,
                ignore_vcp_60_max: true,
                skip_caps_string: true,
                retry_on_errors: vec![0xC026_2589, 0xC026_258B],
                min_command_spacing_ms: 50,
                max_retries: 3,
            },
            // Order matches `MonitorSnapshot::default()` in `src/core/mod.rs`.
            // Only `0x0F` (DP 1) was observed live (`0x0F0F`); HDMI 1 and TB4/USB-C are standard Dell codes.
            inputs: vec![
                VcpValueEntry {
                    code: 0x0F,
                    label: "DP 1".to_string(),
                    verified: true,
                },
                VcpValueEntry {
                    code: 0x1B,
                    label: "TB4 / USB-C".to_string(),
                    verified: false,
                },
                VcpValueEntry {
                    code: 0x11,
                    label: "HDMI 1".to_string(),
                    verified: false,
                },
            ],
            // MCCS `0x14` (live read returned `5`, max `12`). Verify exact OSD mapping via `monitor_profiles.toml`.
            presets: vec![
                VcpValueEntry {
                    code: 0x05,
                    label: "Standard".to_string(),
                    verified: true,
                },
                VcpValueEntry {
                    code: 0x01,
                    label: "sRGB".to_string(),
                    verified: false,
                },
                VcpValueEntry {
                    code: 0x0B,
                    label: "Display P3".to_string(),
                    verified: false,
                },
                VcpValueEntry {
                    code: 0x08,
                    label: "Movie".to_string(),
                    verified: false,
                },
            ],
            allow_experimental_kvm: false,
            allow_experimental_pbp: false,
        }
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(default)]
pub struct MonitorProfilesFile {
    pub profiles: Vec<MonitorProfileConfig>,
}

impl Default for MonitorProfilesFile {
    fn default() -> Self {
        Self {
            profiles: vec![MonitorProfileConfig::dell_u3225qe()],
        }
    }
}

/// Directory storing Guz's TOML configuration (`%AppData%\guz`).
pub fn config_dir() -> PathBuf {
    if let Some(appdata) = std::env::var_os("APPDATA") {
        let dir = PathBuf::from(appdata).join("guz");
        if !dir.as_os_str().is_empty() {
            return dir;
        }
    }
    PathBuf::from("guz")
}

/// Full path to `%AppData%\guz\config.toml`.
pub fn config_path() -> PathBuf {
    config_dir().join("config.toml")
}

/// Full path to `%AppData%\guz\monitor_profiles.toml`.
pub fn monitor_profiles_path() -> PathBuf {
    config_dir().join("monitor_profiles.toml")
}

/// Default directory names skipped during file & media indexing.
pub fn default_file_search_exclude_dirs() -> Vec<String> {
    [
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
        "obj",
        "bin",
        ".cache",
    ]
    .into_iter()
    .map(str::to_string)
    .collect()
}

/// Resolve user's default Documents, Downloads, Desktop, Pictures, Videos, and Music folders.
pub fn default_file_search_roots() -> Vec<String> {
    let mut roots = Vec::with_capacity(6);
    for (folder_id, fallback_name) in [
        (&FOLDERID_Documents, "Documents"),
        (&FOLDERID_Downloads, "Downloads"),
        (&FOLDERID_Desktop, "Desktop"),
        (&FOLDERID_Pictures, "Pictures"),
        (&FOLDERID_Videos, "Videos"),
        (&FOLDERID_Music, "Music"),
    ] {
        let resolved = resolve_known_folder(folder_id).or_else(|| {
            std::env::var_os("USERPROFILE").map(|home| {
                PathBuf::from(home)
                    .join(fallback_name)
                    .to_string_lossy()
                    .into_owned()
            })
        });
        if let Some(path) = resolved
            && !roots.iter().any(|r: &String| r.eq_ignore_ascii_case(&path))
        {
            roots.push(path);
        }
    }
    roots
}

fn resolve_known_folder(folder_id: &windows::core::GUID) -> Option<String> {
    unsafe {
        let raw = SHGetKnownFolderPath(folder_id, KF_FLAG_DEFAULT, None).ok()?;
        let s = if raw.is_null() {
            None
        } else {
            raw.to_string().ok()
        };
        CoTaskMemFree(Some(raw.0.cast()));
        s.filter(|p| !p.is_empty())
    }
}

/// Load `config.toml`, returning clean defaults when missing or partially populated.
/// Resolves Windows Known Folders lazily only when `file_search_roots` is not specified.
pub fn load_config() -> AppConfig {
    let path = config_path();
    let mut cfg: AppConfig = fs::read_to_string(&path)
        .ok()
        .and_then(|text| toml::from_str(&text).ok())
        .unwrap_or_default();
    if cfg.max_results == 0 {
        cfg.max_results = 8;
    }
    if cfg.hotkey.trim().is_empty() {
        cfg.hotkey = "Alt+Space".to_string();
    }
    cfg.file_search_max_files = cfg.file_search_max_files.clamp(1_000, 3_000_000);
    cfg.file_search_max_ram_mb = cfg.file_search_max_ram_mb.clamp(4, 1024);
    cfg.file_search_max_depth = cfg.file_search_max_depth.clamp(1, 32);
    cfg
}

/// Save `config.toml` atomically to `%AppData%\guz\config.toml`.
pub fn save_config(cfg: &AppConfig) -> io::Result<()> {
    let content = toml::to_string_pretty(cfg)
        .map_err(|e| io::Error::new(io::ErrorKind::InvalidData, e.to_string()))?;
    write_atomic(&config_path(), &content)
}

/// Load monitor profiles from `%AppData%\guz\monitor_profiles.toml`.
///
/// Always ensures the pre-seeded Dell U3225QE (`DEL436F`) profile is available if not overridden.
pub fn load_monitor_profiles() -> Vec<MonitorProfileConfig> {
    let path = monitor_profiles_path();
    let mut profiles = fs::read_to_string(&path)
        .ok()
        .and_then(|text| toml::from_str::<MonitorProfilesFile>(&text).ok())
        .map(|f| f.profiles)
        .unwrap_or_default();

    if !profiles
        .iter()
        .any(|p| p.pnp_id.eq_ignore_ascii_case("DEL436F"))
    {
        profiles.insert(0, MonitorProfileConfig::dell_u3225qe());
    }
    profiles
}

/// Persist monitor profiles to `%AppData%\guz\monitor_profiles.toml`.
pub fn save_monitor_profiles(profiles: &[MonitorProfileConfig]) -> io::Result<()> {
    let wrapper = MonitorProfilesFile {
        profiles: profiles.to_vec(),
    };
    let content = toml::to_string_pretty(&wrapper)
        .map_err(|e| io::Error::new(io::ErrorKind::InvalidData, e.to_string()))?;
    write_atomic(&monitor_profiles_path(), &content)
}

/// Case-insensitive lookup by EDID PnP ID (e.g. `"DEL436F"`).
pub fn find_monitor_profile<'a>(
    profiles: &'a [MonitorProfileConfig],
    pnp_id: &str,
) -> Option<&'a MonitorProfileConfig> {
    profiles
        .iter()
        .find(|p| p.pnp_id.eq_ignore_ascii_case(pnp_id))
}

fn write_atomic(path: &Path, content: &str) -> io::Result<()> {
    if let Some(parent) = path.parent() {
        fs::create_dir_all(parent)?;
    }
    let tmp = path.with_extension("toml.tmp");
    fs::write(&tmp, content)?;
    if let Err(err) = fs::rename(&tmp, path) {
        // Windows `rename` can fail if the destination is momentarily locked; fall back safely.
        let _ = fs::remove_file(&tmp);
        fs::write(path, content).map_err(|_| err)?;
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn partial_config_uses_defaults() {
        let cfg: AppConfig = toml::from_str("hotkey = \"Ctrl+Space\"\nuse_acrylic = true\n").unwrap();
        assert_eq!(cfg.hotkey, "Ctrl+Space");
        assert!(cfg.use_acrylic);
        assert_eq!(cfg.theme, ThemeMode::System);
        assert_eq!(cfg.max_results, 8);
        assert!(!cfg.scan_path_bins);
        assert!(cfg.pause_in_fullscreen);
        assert!(cfg.remember_window_position);
        assert_eq!(cfg.window_x, None);
        assert_eq!(cfg.window_y, None);
        assert!(cfg.disabled_apps.is_empty());
        assert_eq!(cfg.file_search_max_files, 250_000);
        assert_eq!(cfg.file_search_max_ram_mb, 128);
        assert_eq!(cfg.file_search_max_depth, 12);
        assert!(!cfg.file_search_exclude_dirs.is_empty());
        assert!(cfg.enabled_plugins.calc);
        assert!(cfg.enabled_plugins.monitor);
    }

    #[test]
    fn config_round_trips_toml() {
        let mut cfg = AppConfig::default();
        cfg.theme = ThemeMode::Dark;
        cfg.pause_in_fullscreen = false;
        cfg.disabled_apps = vec!["League of Legends.exe".to_string(), "cs2.exe".to_string()];
        cfg.enabled_plugins.files = false;
        let encoded = toml::to_string_pretty(&cfg).unwrap();
        let decoded: AppConfig = toml::from_str(&encoded).unwrap();
        assert_eq!(decoded.theme, ThemeMode::Dark);
        assert!(!decoded.pause_in_fullscreen);
        assert_eq!(decoded.disabled_apps, cfg.disabled_apps);
        assert!(!decoded.enabled_plugins.files);
        assert!(decoded.enabled_plugins.monitor);
    }

    #[test]
    fn dell_u3225qe_profile_defaults_are_safe() {
        let profile = MonitorProfileConfig::dell_u3225qe();
        assert_eq!(profile.pnp_id, "DEL436F");
        assert!(profile.quirks.mask_vcp_60_low_byte);
        assert!(profile.quirks.ignore_vcp_60_max);
        assert!(!profile.allow_experimental_kvm);
        assert!(!profile.allow_experimental_pbp);
        assert_eq!(profile.inputs[0].code, 0x0F);
        assert!(profile.inputs[0].verified);
    }
}
