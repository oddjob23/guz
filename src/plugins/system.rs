//! Windows Settings deep links, power/utility commands, live process killer, and window switcher.

use crate::core::{
    ActionItem, ActionKind, BuiltinIcon, Category, ExecOutcome, IconRef, InlineControl,
    LauncherPlugin, QueryCtx, ResultItem, UiMode,
};
use std::ffi::c_void;
use std::mem::size_of;
use std::os::windows::process::CommandExt;
use std::process::Command;
use std::sync::Mutex;
use std::time::{Duration, Instant};
use windows::Win32::Foundation::{CloseHandle, ERROR_SUCCESS, HANDLE, HWND, LPARAM, WPARAM};
use windows::Win32::Graphics::Dwm::{DWMWA_CLOAKED, DwmGetWindowAttribute};
use windows::Win32::System::Diagnostics::ToolHelp::{
    CreateToolhelp32Snapshot, PROCESSENTRY32W, Process32FirstW, Process32NextW, TH32CS_SNAPPROCESS,
};
use windows::Win32::System::Power::SetSuspendState;
use windows::Win32::System::ProcessStatus::{GetProcessMemoryInfo, PROCESS_MEMORY_COUNTERS};
use windows::Win32::System::Registry::{
    HKEY, HKEY_CURRENT_USER, KEY_READ, KEY_SET_VALUE, REG_DWORD, REG_SAM_FLAGS, REG_VALUE_TYPE,
    RegCloseKey, RegOpenKeyExW, RegQueryValueExW, RegSetValueExW,
};
use windows::Win32::System::Shutdown::LockWorkStation;
use windows::Win32::System::Threading::{
    GetCurrentProcessId, OpenProcess, PROCESS_QUERY_LIMITED_INFORMATION, PROCESS_TERMINATE,
    TerminateProcess,
};
use windows::Win32::UI::Shell::{
    SHERB_NOCONFIRMATION, SHERB_NOPROGRESSUI, SHERB_NOSOUND, SHEmptyRecycleBinW,
};
use windows::Win32::UI::WindowsAndMessaging::{
    ASFW_ANY, AllowSetForegroundWindow, EnumWindows, GW_OWNER, GWL_EXSTYLE, GetWindow,
    GetWindowLongW, GetWindowTextW, GetWindowThreadProcessId, HWND_BROADCAST,
    IsWindow, IsWindowVisible, SMTO_ABORTIFHUNG, SendMessageTimeoutW, WM_SETTINGCHANGE,
    WS_EX_APPWINDOW, WS_EX_TOOLWINDOW,
};
use windows::core::{BOOL, PCWSTR, w};

const CREATE_NO_WINDOW: u32 = 0x0800_0000;
const CONFIRM_WINDOW: Duration = Duration::from_secs(10);
const E_UNEXPECTED_HR: i32 = 0x8000_FFFF_u32 as i32;

struct OwnedHandle(HANDLE);

impl Drop for OwnedHandle {
    fn drop(&mut self) {
        if !self.0.is_invalid() {
            unsafe {
                let _ = CloseHandle(self.0);
            }
        }
    }
}

struct OwnedRegKey(HKEY);

impl Drop for OwnedRegKey {
    fn drop(&mut self) {
        if !self.0.0.is_null() {
            unsafe {
                let _ = RegCloseKey(self.0);
            }
        }
    }
}

struct StaticSystemCmd {
    id: &'static str,
    title: &'static str,
    subtitle: &'static str,
    keywords: &'static str,
    target: &'static str,
    icon: BuiltinIcon,
    badge: &'static str,
    shortcut: Option<&'static str>,
    can_elevate: bool,
    confirm: bool,
}

struct WindowsShortcut {
    id: &'static str,
    title: &'static str,
    subtitle: &'static str,
    badge: &'static str,
    keys: &'static str,
    alternate: Option<&'static str>,
    keywords: &'static str,
    target: &'static str,
    icon: BuiltinIcon,
}

const STATIC_SHORTCUTS: &[WindowsShortcut] = &[
    WindowsShortcut {
        id: "sys:sc-lang",
        title: "Switch Keyboard Language",
        subtitle: "Cycle installed keyboard input languages & layouts",
        badge: "Win+Space",
        keys: "Win + Space",
        alternate: Some("Left Alt + Shift"),
        keywords: "language keyboard layout input switch ime qwertz qwerty typing locale shortcut shortcuts hotkey hotkeys",
        target: "ms-settings:regionlanguage",
        icon: BuiltinIcon::Keyboard,
    },
    WindowsShortcut {
        id: "sys:sc-snip",
        title: "Screenshot / Snip Area",
        subtitle: "Capture a region, window, or full screen",
        badge: "Win+Shift+S",
        keys: "Win + Shift + S",
        alternate: Some("Print Screen"),
        keywords: "screenshot snip capture screen region clip image shortcut shortcuts hotkey hotkeys",
        target: "ms-screenclip:",
        icon: BuiltinIcon::Monitor,
    },
    WindowsShortcut {
        id: "sys:sc-emoji",
        title: "Emoji, Symbols & GIFs",
        subtitle: "Open the Windows emoji, kaomoji, and symbol picker",
        badge: "Win+.",
        keys: "Win + .",
        alternate: Some("Win + ;"),
        keywords: "emoji emoticon symbol kaomoji gif special characters picker shortcut shortcuts hotkey hotkeys",
        target: "",
        icon: BuiltinIcon::Settings,
    },
    WindowsShortcut {
        id: "sys:sc-clip",
        title: "Windows Clipboard History",
        subtitle: "Open built-in Windows clipboard history popup",
        badge: "Win+V",
        keys: "Win + V",
        alternate: None,
        keywords: "clipboard history paste win v shortcut shortcuts hotkey hotkeys",
        target: "ms-settings:clipboard",
        icon: BuiltinIcon::Clipboard,
    },
    WindowsShortcut {
        id: "sys:sc-voice",
        title: "Voice Typing / Dictation",
        subtitle: "Start Windows speech-to-text dictation in any text box",
        badge: "Win+H",
        keys: "Win + H",
        alternate: None,
        keywords: "voice typing dictation speech to text microphone speak shortcut shortcuts hotkey hotkeys",
        target: "ms-settings:speech",
        icon: BuiltinIcon::Audio,
    },
    WindowsShortcut {
        id: "sys:sc-quick",
        title: "Quick Settings (Wi-Fi, BT, Audio)",
        subtitle: "Open taskbar Quick Settings flyout",
        badge: "Win+A",
        keys: "Win + A",
        alternate: None,
        keywords: "quick settings action center wifi bluetooth brightness volume flyout shortcut shortcuts hotkey hotkeys",
        target: "ms-settings:network",
        icon: BuiltinIcon::Settings,
    },
    WindowsShortcut {
        id: "sys:sc-notif",
        title: "Notifications & Calendar",
        subtitle: "Toggle Windows Notification Center and calendar",
        badge: "Win+N",
        keys: "Win + N",
        alternate: None,
        keywords: "notifications calendar clock focus do not disturb alerts shortcut shortcuts hotkey hotkeys",
        target: "ms-settings:notifications",
        icon: BuiltinIcon::Settings,
    },
    WindowsShortcut {
        id: "sys:sc-project",
        title: "Project / Second Screen Mode",
        subtitle: "Switch Duplicate, Extend, or Second Screen Only",
        badge: "Win+P",
        keys: "Win + P",
        alternate: None,
        keywords: "project display duplicate extend second screen monitor presentation shortcut shortcuts hotkey hotkeys",
        target: "ms-settings:display",
        icon: BuiltinIcon::Monitor,
    },
    WindowsShortcut {
        id: "sys:sc-snap",
        title: "Snap Layouts (Tile Windows)",
        subtitle: "Show Windows 11 Snap Layout grids for the active window",
        badge: "Win+Z",
        keys: "Win + Z",
        alternate: Some("Win + ← / → / ↑ / ↓"),
        keywords: "snap layout tile split screen window arrange half quarter multitask shortcut shortcuts hotkey hotkeys",
        target: "ms-settings:multitasking",
        icon: BuiltinIcon::Window,
    },
    WindowsShortcut {
        id: "sys:sc-desktop",
        title: "Show / Hide Desktop",
        subtitle: "Minimize or restore all open windows at once",
        badge: "Win+D",
        keys: "Win + D",
        alternate: Some("Win + M (minimize all)"),
        keywords: "show desktop minimize all windows hide peek shortcut shortcuts hotkey hotkeys",
        target: "",
        icon: BuiltinIcon::Window,
    },
    WindowsShortcut {
        id: "sys:sc-vdesktop",
        title: "Task View & Virtual Desktops",
        subtitle: "View all windows and manage virtual desktops",
        badge: "Win+Tab",
        keys: "Win + Tab",
        alternate: Some("Win + Ctrl + D (new) · Win + Ctrl + ←/→ (switch)"),
        keywords: "virtual desktop task view workspaces switch desktop overview shortcut shortcuts hotkey hotkeys",
        target: "ms-settings:multitasking",
        icon: BuiltinIcon::Window,
    },
    WindowsShortcut {
        id: "sys:sc-taskmgr",
        title: "Task Manager",
        subtitle: "Open Windows Task Manager directly",
        badge: "Ctrl+Shift+Esc",
        keys: "Ctrl + Shift + Esc",
        alternate: None,
        keywords: "task manager cpu ram gpu processes performance kill monitor shortcut shortcuts hotkey hotkeys",
        target: "taskmgr.exe",
        icon: BuiltinIcon::Terminal,
    },
    WindowsShortcut {
        id: "sys:sc-explorer",
        title: "File Explorer",
        subtitle: "Open a new File Explorer window",
        badge: "Win+E",
        keys: "Win + E",
        alternate: None,
        keywords: "file explorer folder files directory shortcut shortcuts hotkey hotkeys",
        target: "explorer.exe",
        icon: BuiltinIcon::Folder,
    },
    WindowsShortcut {
        id: "sys:sc-settings",
        title: "Windows Settings",
        subtitle: "Open the Windows Settings app",
        badge: "Win+I",
        keys: "Win + I",
        alternate: None,
        keywords: "windows settings preferences control panel shortcut shortcuts hotkey hotkeys",
        target: "ms-settings:",
        icon: BuiltinIcon::Settings,
    },
    WindowsShortcut {
        id: "sys:sc-run",
        title: "Run Dialog",
        subtitle: "Open the classic Windows Run command box",
        badge: "Win+R",
        keys: "Win + R",
        alternate: None,
        keywords: "run dialog command execute shortcut shortcuts hotkey hotkeys",
        target: "",
        icon: BuiltinIcon::Terminal,
    },
    WindowsShortcut {
        id: "sys:sc-powermenu",
        title: "Power User Menu (Quick Link)",
        subtitle: "Open Win+X menu for Terminal, Disk Mgmt, Device Mgr, Shutdown",
        badge: "Win+X",
        keys: "Win + X",
        alternate: None,
        keywords: "power user menu quick link admin terminal shutdown shortcut shortcuts hotkey hotkeys",
        target: "",
        icon: BuiltinIcon::Power,
    },
    WindowsShortcut {
        id: "sys:sc-magnifier",
        title: "Magnifier (Zoom In / Out)",
        subtitle: "Zoom the screen in with Magnifier",
        badge: "Win++",
        keys: "Win + +",
        alternate: Some("Win + - (out) · Win + Esc (close)"),
        keywords: "magnifier zoom accessibility screen enlarge shortcut shortcuts hotkey hotkeys",
        target: "ms-settings:easeofaccess-magnifier",
        icon: BuiltinIcon::Settings,
    },
    WindowsShortcut {
        id: "sys:sc-cast",
        title: "Cast to Wireless Display",
        subtitle: "Connect to Miracast or wireless displays/audio",
        badge: "Win+K",
        keys: "Win + K",
        alternate: None,
        keywords: "cast wireless display miracast tv screen share shortcut shortcuts hotkey hotkeys",
        target: "ms-settings:connecteddevices",
        icon: BuiltinIcon::Monitor,
    },
];

const STATIC_COMMANDS: &[StaticSystemCmd] = &[
    StaticSystemCmd {
        id: "sys:guz-settings",
        title: "Guz Settings & Plugins",
        subtitle: "Configure Guz plugins, hotkeys, and preferences (Ctrl+,)",
        keywords: "guz settings plugins preferences config",
        target: "",
        icon: BuiltinIcon::Settings,
        badge: "Guz",
        shortcut: Some("Ctrl + ,"),
        can_elevate: false,
        confirm: false,
    },
    StaticSystemCmd {
        id: "sys:ms-language",
        title: "Language & Region",
        subtitle: "Windows display/screen language, preferred languages, and regional format",
        keywords: "language display screen language region locale country format preferred keyboard input",
        target: "ms-settings:regionlanguage",
        icon: BuiltinIcon::Globe,
        badge: "Settings",
        shortcut: Some("Win + Space (switch keyboard layout)"),
        can_elevate: false,
        confirm: false,
    },
    StaticSystemCmd {
        id: "sys:ms-typing",
        title: "Typing & Keyboard Layout",
        subtitle: "Keyboard input languages, spell check, autocorrect, and typing settings",
        keywords: "typing keyboard language layout spell check autocorrect input ime",
        target: "ms-settings:typing",
        icon: BuiltinIcon::Keyboard,
        badge: "Settings",
        shortcut: Some("Win + Space · Left Alt + Shift"),
        can_elevate: false,
        confirm: false,
    },
    StaticSystemCmd {
        id: "sys:ms-keyboard",
        title: "Keyboard Settings",
        subtitle: "Sticky keys, filter keys, Print Screen, and keyboard shortcuts",
        keywords: "keyboard shortcuts sticky keys accessibility language input",
        target: "ms-settings:easeofaccess-keyboard",
        icon: BuiltinIcon::Keyboard,
        badge: "Settings",
        shortcut: None,
        can_elevate: false,
        confirm: false,
    },
    StaticSystemCmd {
        id: "sys:ms-datetime",
        title: "Date & Time",
        subtitle: "Time zone, automatic clock sync, and date format",
        keywords: "date time clock timezone region format language",
        target: "ms-settings:dateandtime",
        icon: BuiltinIcon::Settings,
        badge: "Settings",
        shortcut: None,
        can_elevate: false,
        confirm: false,
    },
    StaticSystemCmd {
        id: "sys:ms-personalization",
        title: "Personalization & Wallpaper",
        subtitle: "Background, colors, themes, taskbar, and fonts",
        keywords: "personalization wallpaper background theme colors taskbar fonts",
        target: "ms-settings:personalization",
        icon: BuiltinIcon::Settings,
        badge: "Settings",
        shortcut: None,
        can_elevate: false,
        confirm: false,
    },
    StaticSystemCmd {
        id: "sys:ms-storage",
        title: "Storage & Disk Cleanup",
        subtitle: "Storage Sense, temporary files, and disk space",
        keywords: "storage disk space cleanup temp files",
        target: "ms-settings:storagesense",
        icon: BuiltinIcon::Settings,
        badge: "Settings",
        shortcut: None,
        can_elevate: false,
        confirm: false,
    },
    StaticSystemCmd {
        id: "sys:ms-power",
        title: "Power & Battery",
        subtitle: "Screen timeout, sleep, and power mode",
        keywords: "power battery sleep screen timeout energy",
        target: "ms-settings:powersleep",
        icon: BuiltinIcon::Settings,
        badge: "Settings",
        shortcut: None,
        can_elevate: false,
        confirm: false,
    },
    StaticSystemCmd {
        id: "sys:ms-sound",
        title: "Sound Settings",
        subtitle: "Output, input, and volume mixer",
        keywords: "audio volume speaker mic headphone sound settings",
        target: "ms-settings:sound",
        icon: BuiltinIcon::Audio,
        badge: "Settings",
        shortcut: None,
        can_elevate: false,
        confirm: false,
    },
    StaticSystemCmd {
        id: "sys:ms-bluetooth",
        title: "Bluetooth & Devices",
        subtitle: "Manage paired Bluetooth devices and peripherals",
        keywords: "bluetooth bt headset mouse keyboard devices settings",
        target: "ms-settings:bluetooth",
        icon: BuiltinIcon::Settings,
        badge: "Settings",
        shortcut: None,
        can_elevate: false,
        confirm: false,
    },
    StaticSystemCmd {
        id: "sys:ms-display",
        title: "Display Settings",
        subtitle: "Resolution, scaling, HDR, and refresh rate",
        keywords: "display monitor screen resolution hdr scale refresh settings",
        target: "ms-settings:display",
        icon: BuiltinIcon::Monitor,
        badge: "Settings",
        shortcut: Some("Win + P (project / multi-display)"),
        can_elevate: false,
        confirm: false,
    },
    StaticSystemCmd {
        id: "sys:ms-network",
        title: "Network & Internet",
        subtitle: "Wi-Fi, Ethernet, VPN, and proxy settings",
        keywords: "network wifi ethernet internet vpn dns settings",
        target: "ms-settings:network",
        icon: BuiltinIcon::Settings,
        badge: "Settings",
        shortcut: None,
        can_elevate: false,
        confirm: false,
    },
    StaticSystemCmd {
        id: "sys:ms-startup",
        title: "Startup Apps",
        subtitle: "Choose apps that launch when you sign in",
        keywords: "startup boot login autostart apps settings",
        target: "ms-settings:startupapps",
        icon: BuiltinIcon::Settings,
        badge: "Settings",
        shortcut: None,
        can_elevate: false,
        confirm: false,
    },
    StaticSystemCmd {
        id: "sys:ms-update",
        title: "Windows Update",
        subtitle: "Check for OS and security updates",
        keywords: "windows update patch upgrade settings",
        target: "ms-settings:windowsupdate",
        icon: BuiltinIcon::Settings,
        badge: "Settings",
        shortcut: None,
        can_elevate: false,
        confirm: false,
    },
    StaticSystemCmd {
        id: "sys:ms-apps",
        title: "Installed Apps",
        subtitle: "Uninstall, repair, and inspect installed apps",
        keywords: "apps features uninstall programs settings",
        target: "ms-settings:appsfeatures",
        icon: BuiltinIcon::Settings,
        badge: "Settings",
        shortcut: None,
        can_elevate: false,
        confirm: false,
    },
    StaticSystemCmd {
        id: "sys:services",
        title: "Services",
        subtitle: "services.msc: manage Windows background services",
        keywords: "services msc daemon background windows",
        target: "services.msc",
        icon: BuiltinIcon::Settings,
        badge: "Admin Tool",
        shortcut: None,
        can_elevate: true,
        confirm: false,
    },
    StaticSystemCmd {
        id: "sys:devmgmt",
        title: "Device Manager",
        subtitle: "devmgmt.msc: hardware and driver manager",
        keywords: "device manager hardware drivers usb gpu devmgmt msc",
        target: "devmgmt.msc",
        icon: BuiltinIcon::Settings,
        badge: "Admin Tool",
        shortcut: None,
        can_elevate: true,
        confirm: false,
    },
    StaticSystemCmd {
        id: "sys:ncpa",
        title: "Network Connections",
        subtitle: "ncpa.cpl: classic network adapters control panel",
        keywords: "network adapters ethernet wifi ncpa cpl",
        target: "ncpa.cpl",
        icon: BuiltinIcon::Settings,
        badge: "Control Panel",
        shortcut: None,
        can_elevate: true,
        confirm: false,
    },
    StaticSystemCmd {
        id: "sys:sysdm",
        title: "System Properties",
        subtitle: "sysdm.cpl: computer name, env vars, and performance",
        keywords: "system properties environment variables sysdm cpl",
        target: "sysdm.cpl",
        icon: BuiltinIcon::Settings,
        badge: "Control Panel",
        shortcut: None,
        can_elevate: true,
        confirm: false,
    },
    StaticSystemCmd {
        id: "sys:restart-explorer",
        title: "Restart Windows Explorer",
        subtitle: "Restart taskbar, desktop shell, and tray icons",
        keywords: "restart explorer taskbar shell desktop",
        target: "",
        icon: BuiltinIcon::Power,
        badge: "Utility",
        shortcut: None,
        can_elevate: false,
        confirm: false,
    },
    StaticSystemCmd {
        id: "sys:lock",
        title: "Lock PC",
        subtitle: "Lock the workstation immediately",
        keywords: "lock screen workstation sign out security",
        target: "",
        icon: BuiltinIcon::Shield,
        badge: "Win+L",
        shortcut: Some("Win + L"),
        can_elevate: false,
        confirm: false,
    },
    StaticSystemCmd {
        id: "sys:sleep",
        title: "Sleep",
        subtitle: "Suspend the computer to low-power sleep",
        keywords: "sleep suspend standby power",
        target: "",
        icon: BuiltinIcon::Power,
        badge: "Power",
        shortcut: None,
        can_elevate: false,
        confirm: false,
    },
    StaticSystemCmd {
        id: "sys:restart-pc",
        title: "Restart PC",
        subtitle: "Reboot Windows (asks for confirmation)",
        keywords: "restart reboot pc computer power",
        target: "",
        icon: BuiltinIcon::Power,
        badge: "Confirm",
        shortcut: None,
        can_elevate: false,
        confirm: true,
    },
    StaticSystemCmd {
        id: "sys:shutdown-pc",
        title: "Shutdown PC",
        subtitle: "Power off Windows (asks for confirmation)",
        keywords: "shutdown power off turn off pc computer",
        target: "",
        icon: BuiltinIcon::Power,
        badge: "Confirm",
        shortcut: None,
        can_elevate: false,
        confirm: true,
    },
    StaticSystemCmd {
        id: "sys:empty-trash",
        title: "Empty Recycle Bin",
        subtitle: "Permanently delete items in the Recycle Bin (asks for confirmation)",
        keywords: "empty recycle bin trash delete cleanup",
        target: "",
        icon: BuiltinIcon::Trash,
        badge: "Confirm",
        shortcut: None,
        can_elevate: false,
        confirm: true,
    },
    StaticSystemCmd {
        id: "sys:toggle-dark",
        title: "Toggle Dark Mode",
        subtitle: "Switch Windows app & system theme between Dark and Light",
        keywords: "toggle dark light theme mode appearance",
        target: "",
        icon: BuiltinIcon::Settings,
        badge: "Utility",
        shortcut: None,
        can_elevate: false,
        confirm: false,
    },
    StaticSystemCmd {
        id: "sys:flush-dns",
        title: "Flush DNS",
        subtitle: "Run ipconfig /flushdns to clear resolver cache",
        keywords: "flush dns cache ipconfig network reset",
        target: "",
        icon: BuiltinIcon::Terminal,
        badge: "Utility",
        shortcut: None,
        can_elevate: false,
        confirm: false,
    },
];

pub struct SystemPlugin {
    pending_confirm: Mutex<Option<(&'static str, Instant)>>,
    proc_cache: Mutex<Option<(Instant, Vec<ProcEntry>)>>,
}

impl SystemPlugin {
    pub fn new() -> Self {
        Self {
            pending_confirm: Mutex::new(None),
            proc_cache: Mutex::new(None),
        }
    }

    fn check_or_arm_confirm(&self, id: &'static str, prompt: &'static str) -> Option<ExecOutcome> {
        let mut guard = self.pending_confirm.lock().ok()?;
        let now = Instant::now();
        if let Some((armed_id, at)) = *guard
            && armed_id == id
            && now.duration_since(at) <= CONFIRM_WINDOW
        {
            *guard = None;
            return None; // Confirmed; proceed.
        }
        *guard = Some((id, now));
        Some(ExecOutcome::ConfirmRequired { prompt })
    }
}

impl Default for SystemPlugin {
    fn default() -> Self {
        Self::new()
    }
}

impl LauncherPlugin for SystemPlugin {
    fn id(&self) -> &'static str {
        "system"
    }

    fn name(&self) -> &'static str {
        "System & Windows"
    }

    fn description(&self) -> &'static str {
        "Settings deep links, power actions, Dark Mode, process killer (kill), and window switcher (win)"
    }

    fn category(&self) -> Category {
        Category::System
    }

    fn query(&self, ctx: &QueryCtx<'_>, out: &mut Vec<ResultItem>) {
        let trimmed = ctx.trimmed;
        let lower = trimmed.to_ascii_lowercase();

        // Live process killer: `kill` or `kill <name>`.
        if lower == "kill" || lower.starts_with("kill ") {
            let filter = lower.strip_prefix("kill").unwrap_or("").trim();
            query_processes_cached(
                self.id(),
                filter,
                ctx.max_results.max(8),
                &self.proc_cache,
                out,
            );
            return;
        }

        // Open window switcher: `win` or `win <title>`.
        if lower == "win" || lower.starts_with("win ") {
            let filter = lower.strip_prefix("win").unwrap_or("").trim();
            query_windows(self.id(), filter, ctx.max_results.max(8), out);
            return;
        }

        if trimmed.is_empty() && ctx.active_category != Category::System {
            return;
        }

        for cmd in STATIC_COMMANDS {
            let score = if trimmed.is_empty() {
                500
            } else {
                score_text_and_keywords(cmd.title, cmd.keywords, &lower)
            };
            if score <= 0 {
                continue;
            }
            let mut actions = vec![ActionItem {
                label: if cmd.confirm { "Request Action" } else { "Run" },
                shortcut: "↵",
                kind: ActionKind::Primary,
                badge: cmd.confirm.then(|| "Confirm".to_string()),
                icon: cmd.icon,
            }];
            if cmd.can_elevate {
                actions.push(ActionItem {
                    label: "Run as Administrator",
                    shortcut: "Ctrl+↵",
                    kind: ActionKind::RunElevated,
                    badge: None,
                    icon: BuiltinIcon::Shield,
                });
            }
            let mut preview_meta = Vec::new();
            if let Some(sc) = cmd.shortcut {
                preview_meta.push(("Shortcut", sc.to_string()));
            }
            if !cmd.target.is_empty() {
                preview_meta.push(("Target", cmd.target.to_string()));
            }
            out.push(ResultItem {
                id: cmd.id.to_string(),
                plugin_id: self.id(),
                category: Category::System,
                title: cmd.title.to_string(),
                subtitle: cmd.subtitle.to_string(),
                score,
                icon: IconRef::Builtin(cmd.icon),
                shortcut_hint: if cmd.confirm {
                    Some("Confirm")
                } else {
                    Some("↵ Run")
                },
                badge: Some(cmd.badge.to_string()),
                inline_control: None,
                preview_meta,
                actions,
            });
        }

        if !trimmed.is_empty() {
            for sc in STATIC_SHORTCUTS {
                let score = score_text_and_keywords(sc.title, sc.keywords, &lower);
                if score <= 0 {
                    continue;
                }
                let mut preview_meta = vec![("Shortcut", sc.keys.to_string())];
                if let Some(alt) = sc.alternate {
                    preview_meta.push(("Alternate", alt.to_string()));
                }
                preview_meta.push(("Scope", "Windows global shortcut".to_string()));
                if !sc.target.is_empty() {
                    preview_meta.push(("Settings", sc.target.to_string()));
                }
                let actions = if !sc.target.is_empty() {
                    vec![
                        ActionItem {
                            label: "Open Settings",
                            shortcut: "↵",
                            kind: ActionKind::Primary,
                            badge: None,
                            icon: sc.icon,
                        },
                        ActionItem {
                            label: "Copy Shortcut",
                            shortcut: "Ctrl+C",
                            kind: ActionKind::CopyPath,
                            badge: None,
                            icon: BuiltinIcon::Clipboard,
                        },
                    ]
                } else {
                    vec![ActionItem {
                        label: "Copy Shortcut",
                        shortcut: "↵",
                        kind: ActionKind::Primary,
                        badge: None,
                        icon: BuiltinIcon::Clipboard,
                    }]
                };
                out.push(ResultItem {
                    id: sc.id.to_string(),
                    plugin_id: self.id(),
                    category: Category::System,
                    title: sc.title.to_string(),
                    subtitle: sc.subtitle.to_string(),
                    score,
                    icon: IconRef::Builtin(sc.icon),
                    shortcut_hint: Some(sc.badge),
                    badge: Some(sc.badge.to_string()),
                    inline_control: Some(InlineControl::ShortcutHint {
                        keys: sc.keys.to_string(),
                        alternate: sc.alternate.map(str::to_string),
                        description: sc.subtitle.to_string(),
                    }),
                    preview_meta,
                    actions,
                });
            }
        }
    }

    fn execute(&self, item_id: &str, action: ActionKind) -> ExecOutcome {
        // Dynamic process kill: `sys:kill:<pid>:<exe_lower>`
        if let Some(rest) = item_id.strip_prefix("sys:kill:") {
            let mut parts = rest.splitn(2, ':');
            let Ok(pid) = parts.next().unwrap_or("").parse::<u32>() else {
                return ExecOutcome::KeepOpen {
                    toast: Some("Invalid process ID".to_string()),
                };
            };
            let expected_exe = parts.next().unwrap_or("");
            if !matches!(action, ActionKind::Primary | ActionKind::KillProcess) {
                return ExecOutcome::KeepOpen { toast: None };
            }
            if let Ok(mut guard) = self.proc_cache.lock() {
                *guard = None;
            }
            return match kill_process_verified(pid, expected_exe) {
                Ok(msg) => ExecOutcome::KeepOpen { toast: Some(msg) },
                Err(msg) => ExecOutcome::KeepOpen { toast: Some(msg) },
            };
        }

        // Dynamic window switch: `sys:win:<hwnd>`
        if let Some(hwnd_str) = item_id.strip_prefix("sys:win:") {
            let Ok(raw) = hwnd_str.parse::<isize>() else {
                return ExecOutcome::KeepOpen {
                    toast: Some("Invalid window handle".to_string()),
                };
            };
            let hwnd = HWND(raw as *mut c_void);
            unsafe {
                if IsWindow(Some(hwnd)).as_bool() {
                    let _ = AllowSetForegroundWindow(ASFW_ANY);
                    let _ = crate::launch::bring_window_to_foreground(hwnd);
                    return ExecOutcome::Dismiss;
                }
            }
            return ExecOutcome::KeepOpen {
                toast: Some("Window is no longer open".to_string()),
            };
        }

        // Static Windows shortcut hints.
        if let Some(sc) = STATIC_SHORTCUTS.iter().find(|s| s.id == item_id) {
            if action == ActionKind::CopyPath || sc.target.is_empty() {
                return ExecOutcome::CopyToClipboard(sc.keys.to_string());
            }
            return ExecOutcome::Launch {
                target: sc.target.to_string(),
                args: None,
                working_dir: None,
                elevated: false,
                aumid: None,
            };
        }

        // Static commands.
        if let Some(cmd) = STATIC_COMMANDS.iter().find(|c| c.id == item_id) {
            if !cmd.target.is_empty() {
                return ExecOutcome::Launch {
                    target: cmd.target.to_string(),
                    args: None,
                    working_dir: None,
                    elevated: action == ActionKind::RunElevated && cmd.can_elevate,
                    aumid: None,
                };
            }
        }

        match item_id {
            "sys:guz-settings" => ExecOutcome::SwitchMode(UiMode::Settings),
            "sys:restart-explorer" => {
                restart_explorer();
                ExecOutcome::KeepOpen {
                    toast: Some("Restarted Windows Explorer".to_string()),
                }
            }
            "sys:lock" => {
                let ok = unsafe { LockWorkStation().is_ok() };
                if ok {
                    ExecOutcome::Dismiss
                } else {
                    ExecOutcome::KeepOpen {
                        toast: Some("Failed to lock workstation".to_string()),
                    }
                }
            }
            "sys:sleep" => {
                let ok = unsafe { SetSuspendState(0, 0, 0) != 0 };
                if ok {
                    ExecOutcome::Dismiss
                } else {
                    ExecOutcome::KeepOpen {
                        toast: Some("Sleep request declined by system".to_string()),
                    }
                }
            }
            "sys:restart-pc" => {
                if let Some(outcome) =
                    self.check_or_arm_confirm("sys:restart-pc", "Restart PC? Press Enter again to confirm.")
                {
                    return outcome;
                }
                let _ = Command::new(crate::launch::windows_system_exe("shutdown.exe"))
                    .args(["/r", "/t", "0"])
                    .creation_flags(CREATE_NO_WINDOW)
                    .spawn();
                ExecOutcome::Dismiss
            }
            "sys:shutdown-pc" => {
                if let Some(outcome) = self.check_or_arm_confirm(
                    "sys:shutdown-pc",
                    "Shutdown PC? Press Enter again to confirm.",
                ) {
                    return outcome;
                }
                let _ = Command::new(crate::launch::windows_system_exe("shutdown.exe"))
                    .args(["/s", "/t", "0"])
                    .creation_flags(CREATE_NO_WINDOW)
                    .spawn();
                ExecOutcome::Dismiss
            }
            "sys:empty-trash" => {
                if let Some(outcome) = self.check_or_arm_confirm(
                    "sys:empty-trash",
                    "Empty Recycle Bin permanently? Press Enter again to confirm.",
                ) {
                    return outcome;
                }
                std::thread::spawn(|| {
                    let flags = SHERB_NOCONFIRMATION | SHERB_NOPROGRESSUI | SHERB_NOSOUND;
                    unsafe {
                        let _ = SHEmptyRecycleBinW(None, PCWSTR::null(), flags);
                    }
                });
                ExecOutcome::KeepOpen {
                    toast: Some("Emptying Recycle Bin…".to_string()),
                }
            }
            "sys:toggle-dark" => match toggle_dark_mode() {
                Ok(is_dark) => ExecOutcome::KeepOpen {
                    toast: Some(
                        if is_dark {
                            "Switched Windows to Dark Mode"
                        } else {
                            "Switched Windows to Light Mode"
                        }
                        .to_string(),
                    ),
                },
                Err(msg) => ExecOutcome::KeepOpen { toast: Some(msg) },
            },
            "sys:flush-dns" => {
                let ok = Command::new(crate::launch::windows_system_exe("ipconfig.exe"))
                    .arg("/flushdns")
                    .creation_flags(CREATE_NO_WINDOW)
                    .status()
                    .map(|s| s.success())
                    .unwrap_or(false);
                ExecOutcome::KeepOpen {
                    toast: Some(
                        if ok {
                            "DNS resolver cache flushed"
                        } else {
                            "Failed to flush DNS cache"
                        }
                        .to_string(),
                    ),
                }
            }
            _ => ExecOutcome::KeepOpen { toast: None },
        }
    }
}

fn score_text_and_keywords(title_raw: &str, keywords: &str, q: &str) -> i32 {
    let title = title_raw.to_ascii_lowercase();
    if title == q {
        return 920;
    }
    if title.starts_with(q) {
        return 840;
    }
    if title.contains(q) {
        return 740;
    }
    let words: Vec<&str> = q.split_whitespace().collect();
    if words.is_empty() {
        return 0;
    }
    if words
        .iter()
        .all(|w| title.contains(w) || keywords.contains(w))
    {
        return 640;
    }
    if words.iter().all(|w| {
        title.contains(w)
            || keywords.contains(w)
            || (w.len() >= 4
                && (title.split(|c: char| !c.is_ascii_alphanumeric()).any(|t| within_one_edit(w.as_bytes(), t.as_bytes()))
                    || keywords.split_whitespace().any(|t| within_one_edit(w.as_bytes(), t.as_bytes()))))
    }) {
        return 540;
    }
    0
}

/// Zero-alloc check for exact match or <= 1 edit (insert, delete, substitute, adjacent swap).
fn within_one_edit(a: &[u8], b: &[u8]) -> bool {
    let la = a.len();
    let lb = b.len();
    if la.abs_diff(lb) > 1 {
        return false;
    }
    if la == lb {
        let mut diffs = 0usize;
        let mut first = 0usize;
        let mut second = 0usize;
        for i in 0..la {
            if a[i] != b[i] {
                if diffs == 0 {
                    first = i;
                } else if diffs == 1 {
                    second = i;
                } else {
                    return false;
                }
                diffs += 1;
            }
        }
        return diffs <= 1
            || (diffs == 2 && second == first + 1 && a[first] == b[second] && a[second] == b[first]);
    }
    let (short, long) = if la < lb { (a, b) } else { (b, a) };
    let (mut i, mut j, mut skipped) = (0usize, 0usize, false);
    while i < short.len() && j < long.len() {
        if short[i] == long[j] {
            i += 1;
            j += 1;
        } else if !skipped {
            skipped = true;
            j += 1;
        } else {
            return false;
        }
    }
    true
}

// Process enumerator & killer (`kill <name>`)

#[derive(Clone)]
struct ProcEntry {
    pid: u32,
    exe: String,
    ram_bytes: u64,
}

const PROC_CACHE_TTL: Duration = Duration::from_millis(500);

fn query_processes_cached(
    plugin_id: &'static str,
    filter: &str,
    limit: usize,
    cache: &Mutex<Option<(Instant, Vec<ProcEntry>)>>,
    out: &mut Vec<ResultItem>,
) {
    let self_pid = unsafe { GetCurrentProcessId() };
    let all_procs: Vec<ProcEntry> = {
        let mut guard = cache.lock().unwrap_or_else(|e| e.into_inner());
        let fresh = guard
            .as_ref()
            .is_some_and(|(at, _)| at.elapsed() < PROC_CACHE_TTL);
        if !fresh {
            *guard = Some((Instant::now(), enumerate_processes(self_pid, "")));
        }
        guard
            .as_ref()
            .map(|(_, list)| list.clone())
            .unwrap_or_default()
    };

    let mut procs: Vec<ProcEntry> = if filter.is_empty() {
        all_procs
    } else {
        all_procs
            .into_iter()
            .filter(|p| p.exe.to_ascii_lowercase().contains(filter))
            .collect()
    };
    procs.sort_by(|a, b| b.ram_bytes.cmp(&a.ram_bytes));
    procs.truncate(limit);

    for (idx, proc_item) in procs.into_iter().enumerate() {
        let ram_mb = proc_item.ram_bytes as f64 / (1024.0 * 1024.0);
        let ram_badge = if ram_mb >= 1024.0 {
            format!("{:.2} GB", ram_mb / 1024.0)
        } else {
            format!("{:.0} MB", ram_mb)
        };
        let exe_lower = proc_item.exe.to_ascii_lowercase();
        out.push(ResultItem {
            id: format!("sys:kill:{}:{exe_lower}", proc_item.pid),
            plugin_id,
            category: Category::System,
            title: proc_item.exe.clone(),
            subtitle: format!("PID {} · Terminate process", proc_item.pid),
            score: 860 - idx as i32,
            icon: IconRef::Builtin(BuiltinIcon::Warning),
            shortcut_hint: Some("↵ Kill"),
            badge: Some(ram_badge.clone()),
            inline_control: None,
            preview_meta: vec![
                ("PID", proc_item.pid.to_string()),
                ("Memory", ram_badge),
            ],
            actions: vec![ActionItem {
                label: "Kill Process",
                shortcut: "↵",
                kind: ActionKind::KillProcess,
                badge: Some("Force".to_string()),
                icon: BuiltinIcon::Warning,
            }],
        });
    }
}

fn enumerate_processes(self_pid: u32, filter: &str) -> Vec<ProcEntry> {
    let mut results = Vec::new();
    let Ok(snap_raw) = (unsafe { CreateToolhelp32Snapshot(TH32CS_SNAPPROCESS, 0) }) else {
        return results;
    };
    let _snap = OwnedHandle(snap_raw);

    let mut entry = PROCESSENTRY32W::default();
    entry.dwSize = size_of::<PROCESSENTRY32W>() as u32;

    if unsafe { Process32FirstW(_snap.0, &mut entry) }.is_err() {
        return results;
    }

    loop {
        let pid = entry.th32ProcessID;
        if pid > 4 && pid != self_pid {
            let exe = wide_null_to_string(&entry.szExeFile);
            if filter.is_empty() || exe.to_ascii_lowercase().contains(filter) {
                let ram_bytes = query_process_ram(pid);
                results.push(ProcEntry {
                    pid,
                    exe,
                    ram_bytes,
                });
            }
        }
        if unsafe { Process32NextW(_snap.0, &mut entry) }.is_err() {
            break;
        }
    }
    results
}

fn query_process_ram(pid: u32) -> u64 {
    unsafe {
        let Ok(handle_raw) = OpenProcess(PROCESS_QUERY_LIMITED_INFORMATION, false, pid) else {
            return 0;
        };
        let _handle = OwnedHandle(handle_raw);
        let mut counters = PROCESS_MEMORY_COUNTERS::default();
        let cb = size_of::<PROCESS_MEMORY_COUNTERS>() as u32;
        counters.cb = cb;
        if GetProcessMemoryInfo(_handle.0, &mut counters, cb).is_ok() {
            counters.WorkingSetSize as u64
        } else {
            0
        }
    }
}

fn kill_process_verified(pid: u32, expected_exe_lower: &str) -> Result<String, String> {
    let self_pid = unsafe { GetCurrentProcessId() };
    if pid <= 4 || pid == self_pid {
        return Err("Refused to terminate protected process".to_string());
    }
    // Verify PID still belongs to the expected executable name (guards against PID reuse).
    let live = enumerate_processes(self_pid, "")
        .into_iter()
        .find(|p| p.pid == pid)
        .ok_or_else(|| format!("Process {pid} already exited"))?;
    if !expected_exe_lower.is_empty() && !live.exe.eq_ignore_ascii_case(expected_exe_lower) {
        return Err(format!("PID {pid} changed to {}; aborted", live.exe));
    }
    unsafe {
        let handle_raw = OpenProcess(PROCESS_TERMINATE, false, pid)
            .map_err(|_| format!("Access denied terminating {} (PID {pid})", live.exe))?;
        let _handle = OwnedHandle(handle_raw);
        TerminateProcess(_handle.0, 1)
            .map_err(|_| format!("Failed to terminate {}", live.exe))?;
    }
    Ok(format!("Terminated {} (PID {pid})", live.exe))
}

fn restart_explorer() {
    let self_pid = unsafe { GetCurrentProcessId() };
    for proc_item in enumerate_processes(self_pid, "explorer.exe") {
        if proc_item.exe.eq_ignore_ascii_case("explorer.exe") {
            let _ = kill_process_verified(proc_item.pid, "explorer.exe");
        }
    }
    std::thread::sleep(Duration::from_millis(300));
    let _ = Command::new(crate::launch::windows_system_exe("explorer.exe")).spawn();
}

// Open Window Switcher (`win <title>`)

struct EnumWinState<'a> {
    self_pid: u32,
    filter: &'a str,
    items: Vec<(isize, String, u32)>,
}

fn query_windows(plugin_id: &'static str, filter: &str, limit: usize, out: &mut Vec<ResultItem>) {
    let self_pid = unsafe { GetCurrentProcessId() };
    let mut state = EnumWinState {
        self_pid,
        filter,
        items: Vec::new(),
    };
    unsafe {
        let _ = EnumWindows(
            Some(enum_windows_proc),
            LPARAM(&mut state as *mut EnumWinState<'_> as isize),
        );
    }

    for (idx, (hwnd_raw, title, pid)) in state.items.into_iter().take(limit).enumerate() {
        out.push(ResultItem {
            id: format!("sys:win:{hwnd_raw}"),
            plugin_id,
            category: Category::System,
            title,
            subtitle: format!("Switch to window · PID {pid}"),
            score: 865 - idx as i32,
            icon: IconRef::Builtin(BuiltinIcon::Window),
            shortcut_hint: Some("↵ Focus"),
            badge: Some("Window".to_string()),
            inline_control: None,
            preview_meta: vec![("PID", pid.to_string())],
            actions: vec![ActionItem {
                label: "Switch to Window",
                shortcut: "↵",
                kind: ActionKind::Primary,
                badge: None,
                icon: BuiltinIcon::Window,
            }],
        });
    }
}

unsafe extern "system" fn enum_windows_proc(hwnd: HWND, lparam: LPARAM) -> BOOL {
    unsafe {
        let state = &mut *(lparam.0 as *mut EnumWinState<'_>);
        if !IsWindowVisible(hwnd).as_bool() {
            return BOOL(1);
        }
        let ex_style = GetWindowLongW(hwnd, GWL_EXSTYLE) as u32;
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
        let mut buf = [0u16; 256];
        let written = GetWindowTextW(hwnd, &mut buf);
        if written <= 0 {
            return BOOL(1);
        }
        let title = String::from_utf16_lossy(&buf[..written as usize]);
        if title == "Program Manager" {
            return BOOL(1);
        }
        if !state.filter.is_empty() && !title.to_ascii_lowercase().contains(state.filter) {
            return BOOL(1);
        }
        state.items.push((hwnd.0 as isize, title, pid));
        BOOL(1)
    }
}

// Dark Mode toggle (HKCU registry + WM_SETTINGCHANGE broadcast)

fn toggle_dark_mode() -> Result<bool, String> {
    let subkey = w!(r"SOFTWARE\Microsoft\Windows\CurrentVersion\Themes\Personalize");
    let mut raw_key = HKEY::default();
    let sam = REG_SAM_FLAGS(KEY_READ.0 | KEY_SET_VALUE.0);
    let err = unsafe { RegOpenKeyExW(HKEY_CURRENT_USER, subkey, None, sam, &mut raw_key) };
    if err != ERROR_SUCCESS {
        return Err("Unable to open Windows theme registry key".to_string());
    }
    let _key = OwnedRegKey(raw_key);

    let mut cur_light: u32 = 0;
    let mut val_type = REG_VALUE_TYPE::default();
    let mut size = size_of::<u32>() as u32;
    let q_err = unsafe {
        RegQueryValueExW(
            _key.0,
            w!("AppsUseLightTheme"),
            None,
            Some(&mut val_type),
            Some((&mut cur_light as *mut u32).cast::<u8>()),
            Some(&mut size),
        )
    };
    let next_light: u32 = if q_err == ERROR_SUCCESS {
        u32::from(cur_light == 0)
    } else {
        0
    };
    let bytes = next_light.to_le_bytes();
    let s1 = unsafe { RegSetValueExW(_key.0, w!("AppsUseLightTheme"), None, REG_DWORD, Some(&bytes)) };
    let _ = unsafe { RegSetValueExW(_key.0, w!("SystemUsesLightTheme"), None, REG_DWORD, Some(&bytes)) };
    if s1 != ERROR_SUCCESS {
        return Err("Failed to write AppsUseLightTheme".to_string());
    }

    let param: Vec<u16> = "ImmersiveColorSet\0".encode_utf16().collect();
    unsafe {
        let _ = SendMessageTimeoutW(
            HWND_BROADCAST,
            WM_SETTINGCHANGE,
            WPARAM(0),
            LPARAM(param.as_ptr() as isize),
            SMTO_ABORTIFHUNG,
            250,
            None,
        );
    }
    Ok(next_light == 0)
}

fn wide_null_to_string(buf: &[u16]) -> String {
    let len = buf.iter().position(|&c| c == 0).unwrap_or(buf.len());
    String::from_utf16_lossy(&buf[..len])
}

#[cfg(test)]
mod tests {
    use super::*;

    fn query_titles(q: &str) -> Vec<String> {
        let plugin = SystemPlugin::new();
        let idx = crate::core::IndexSnapshot::default();
        let mut out = Vec::new();
        plugin.query(
            &QueryCtx {
                raw_query: q,
                trimmed: q,
                active_category: Category::All,
                index: &idx,
                max_results: 16,
            },
            &mut out,
        );
        out.sort_by(|a, b| b.score.cmp(&a.score));
        out.into_iter().map(|r| r.title).collect()
    }

    #[test]
    fn language_typo_and_keyboard_queries_match() {
        let lang = query_titles("language");
        assert!(lang.iter().any(|t| t == "Language & Region"));
        assert!(lang.iter().any(|t| t == "Typing & Keyboard Layout"));

        let typo = query_titles("languge");
        assert!(typo.iter().any(|t| t == "Language & Region"));

        let screen = query_titles("screen language");
        assert!(screen.iter().any(|t| t == "Language & Region"));

        let kb = query_titles("keyboard");
        assert!(kb.iter().any(|t| t == "Keyboard Settings"));
        assert!(kb.iter().any(|t| t == "Typing & Keyboard Layout"));
    }

    #[test]
    fn one_edit_checks_insert_delete_sub_and_swap() {
        assert!(within_one_edit(b"languge", b"language"));
        assert!(within_one_edit(b"keybord", b"keyboard"));
        assert!(within_one_edit(b"setitngs", b"settings"));
        assert!(!within_one_edit(b"abc", b"xyz"));
    }

    #[test]
    fn shortcuts_match_language_intent_and_browse_all() {
        let plugin = SystemPlugin::new();
        let idx = crate::core::IndexSnapshot::default();
        let run = |q: &str| {
            let mut out = Vec::new();
            plugin.query(
                &QueryCtx {
                    raw_query: q,
                    trimmed: q,
                    active_category: Category::All,
                    index: &idx,
                    max_results: 32,
                },
                &mut out,
            );
            out
        };

        for q in ["language", "langauage"] {
            let hits = run(q);
            assert!(
                hits.iter().any(|r| {
                    r.title == "Switch Keyboard Language"
                        && r.badge.as_deref() == Some("Win+Space")
                }),
                "missing Win+Space shortcut for query {q}"
            );
        }

        let snip = run("screenshot");
        assert!(snip.iter().any(|r| {
            r.title == "Screenshot / Snip Area" && r.badge.as_deref() == Some("Win+Shift+S")
        }));

        let all_sc = run("shortcuts");
        let sc_count = all_sc.iter().filter(|r| r.id.starts_with("sys:sc-")).count();
        assert!(sc_count >= 15, "expected >= 15 shortcuts, got {sc_count}");

        match plugin.execute("sys:sc-lang", ActionKind::CopyPath) {
            ExecOutcome::CopyToClipboard(s) => assert_eq!(s, "Win + Space"),
            other => panic!("expected CopyToClipboard, got {other:?}"),
        }
    }
}
