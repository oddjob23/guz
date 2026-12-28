//! `.lnk` shortcut resolution with NTFS zero-fill corruption resilience.

use std::fs::File;
use std::io::{self, Read};
use std::path::{Path, PathBuf};

use windows::Win32::Foundation::{RPC_E_CHANGED_MODE, S_FALSE, S_OK};
use windows::Win32::Storage::FileSystem::WIN32_FIND_DATAW;
use windows::Win32::System::Com::{
    CLSCTX_INPROC_SERVER, COINIT_APARTMENTTHREADED, CoCreateInstance, CoInitializeEx,
    CoUninitialize, IPersistFile, STGM_READ,
};
use windows::Win32::UI::Shell::{
    FOLDERID_CommonPrograms, FOLDERID_Programs, IShellLinkW, KF_FLAG_DEFAULT, SHGetKnownFolderPath,
    SLGP_RAWPATH, ShellLink,
};
use windows::core::{Interface, PCWSTR, PWSTR};

use crate::core::{AppEntry, AppKind};

use super::{build_app_entry, expand_env_vars, to_wide, utf16_z_to_string};

const MAX_SHORTCUT_SCAN_DEPTH: usize = 6;
const MAX_START_MENU_ITEMS: usize = 2_000;
const MAX_CORRUPTION_CHECK_BYTES: usize = 256 * 1024;

/// RAII apartment-threaded COM guard for background worker threads.
pub(crate) struct ComGuard {
    should_uninit: bool,
}

impl ComGuard {
    pub(crate) fn init_sta() -> Self {
        let hr = unsafe { CoInitializeEx(None, COINIT_APARTMENTTHREADED) };
        let should_uninit = hr == S_OK || hr == S_FALSE;
        if !should_uninit && hr != RPC_E_CHANGED_MODE {
            // Best-effort: callers will observe COM failures if initialization truly failed.
        }
        Self { should_uninit }
    }
}

impl Drop for ComGuard {
    fn drop(&mut self) {
        if self.should_uninit {
            unsafe { CoUninitialize() };
        }
    }
}

/// Resolved target metadata extracted from a valid Windows `.lnk` file.
#[derive(Debug, Clone)]
pub struct ResolvedShortcut {
    pub target: String,
    pub args: Option<String>,
    pub working_dir: Option<String>,
    pub icon_path: Option<String>,
    pub description: Option<String>,
}

/// Outcome of inspecting and resolving a single `.lnk` shortcut.
#[derive(Debug, Clone)]
pub enum ShortcutStatus {
    Valid(ResolvedShortcut),
    CorruptedZeroFill,
    Ignored,
    Failed,
}

/// Returns `true` for noisy uninstall, help, documentation, or release-note shortcuts.
pub fn is_noise_shortcut(name: &str) -> bool {
    let lower = name.trim().to_ascii_lowercase();
    if lower.is_empty() {
        return true;
    }

    if lower.contains("uninstall")
        || lower.contains("remove ")
        || lower.contains("documentation")
        || lower.contains("release notes")
        || lower.contains("readme")
        || lower.contains("read me")
        || lower.contains("changelog")
    {
        return true;
    }

    lower == "help"
        || lower.ends_with(" help")
        || lower.starts_with("help ")
        || lower.contains(" help ")
}

/// Returns `true` when an uninstaller executable filename is targeted directly.
fn is_noise_target(target: &str) -> bool {
    let file_name = Path::new(target)
        .file_name()
        .and_then(|s| s.to_str())
        .unwrap_or("")
        .to_ascii_lowercase();

    file_name.starts_with("unins") && file_name.ends_with(".exe")
        || file_name == "uninstall.exe"
        || file_name == "uninst.exe"
}

/// Pure slice helper verifying empty or all-`0x00` NTFS zero-fill corruption.
pub fn is_zero_fill_slice(bytes: &[u8]) -> bool {
    bytes.is_empty() || bytes.iter().all(|&b| b == 0)
}

/// Reads up to 4 KB of a `.lnk` file once to detect zero-fill corruption AND enable direct parsing.
enum RawLnkRead {
    ZeroFilled,
    Bytes { buf: [u8; 4096], len: usize, truncated: bool },
}

fn read_lnk_prefix(path: &Path) -> io::Result<RawLnkRead> {
    let mut file = File::open(path)?;
    let file_len = file.metadata()?.len();
    if file_len == 0 {
        return Ok(RawLnkRead::ZeroFilled);
    }

    let mut buf = [0u8; 4096];
    let n = file.read(&mut buf)?;
    if n == 0 {
        return Ok(RawLnkRead::ZeroFilled);
    }
    if buf[..n].iter().any(|&b| b != 0) {
        return Ok(RawLnkRead::Bytes {
            buf,
            len: n,
            truncated: file_len > n as u64,
        });
    }

    // First 4 KB was all zero; verify remaining bytes up to cap.
    let mut checked = n;
    let mut extra = [0u8; 4096];
    while checked < MAX_CORRUPTION_CHECK_BYTES {
        let m = file.read(&mut extra)?;
        if m == 0 {
            break;
        }
        if extra[..m].iter().any(|&b| b != 0) {
            return Ok(RawLnkRead::Bytes {
                buf,
                len: n,
                truncated: true,
            });
        }
        checked += m;
    }
    Ok(RawLnkRead::ZeroFilled)
}

/// Fast direct parser for standard MS-SHLLINK local-target `.lnk` files (<= 4 KB).
/// Eliminates double file opens and Shell COM overhead for ~90% of desktop shortcuts;
/// returns `None` for MSI/Darwin, network, or exotic shortcuts so COM fallback handles them.
fn try_parse_lnk_fast(data: &[u8]) -> Option<ResolvedShortcut> {
    const SHLLINK_CLSID: [u8; 16] = [
        0x01, 0x14, 0x02, 0x00, 0x00, 0x00, 0x00, 0x00,
        0xC0, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x46,
    ];
    if data.len() < 0x4C {
        return None;
    }
    let header_size = u32::from_le_bytes(data[0..4].try_into().ok()?);
    if header_size != 0x4C || data[4..20] != SHLLINK_CLSID {
        return None;
    }
    let flags = u32::from_le_bytes(data[20..24].try_into().ok()?);
    const HAS_IDLIST: u32 = 1 << 0;
    const HAS_LINK_INFO: u32 = 1 << 1;
    const HAS_NAME: u32 = 1 << 2;
    const HAS_REL_PATH: u32 = 1 << 3;
    const HAS_WORKING_DIR: u32 = 1 << 4;
    const HAS_ARGS: u32 = 1 << 5;
    const HAS_ICON: u32 = 1 << 6;
    const IS_UNICODE: u32 = 1 << 7;
    const HAS_EXP_STRING: u32 = 1 << 9;
    const HAS_DARWIN_ID: u32 = 1 << 12;
    const HAS_EXP_ICON: u32 = 1 << 14;
    const PREFER_ENV_PATH: u32 = 1 << 25;

    // Defer advertised MSI/Darwin, environment-block, or non-LinkInfo links to COM IShellLinkW.
    if (flags & (HAS_EXP_STRING | HAS_DARWIN_ID | HAS_EXP_ICON | PREFER_ENV_PATH)) != 0
        || (flags & HAS_LINK_INFO) == 0
    {
        return None;
    }

    let mut pos = 0x4Cusize;
    if (flags & HAS_IDLIST) != 0 {
        if pos + 2 > data.len() {
            return None;
        }
        let idlist_size = u16::from_le_bytes(data[pos..pos + 2].try_into().ok()?) as usize;
        pos = pos.checked_add(2 + idlist_size)?;
    }

    // Parse LinkInfo for LocalBasePath (Unicode preferred, else ASCII).
    if pos + 28 > data.len() {
        return None;
    }
    let li_start = pos;
    let li_size = u32::from_le_bytes(data[pos..pos + 4].try_into().ok()?) as usize;
    let li_hdr_size = u32::from_le_bytes(data[pos + 4..pos + 8].try_into().ok()?) as usize;
    let li_flags = u32::from_le_bytes(data[pos + 8..pos + 12].try_into().ok()?);
    if li_size < 28 || li_start + li_size > data.len() || (li_flags & 0x01) == 0 {
        return None;
    }

    let li_slice = &data[li_start..li_start + li_size];
    let local_base = if li_hdr_size >= 0x24 && li_slice.len() >= 36 {
        let u_off = u32::from_le_bytes(li_slice[28..32].try_into().ok()?) as usize;
        let u_suffix_off = u32::from_le_bytes(li_slice[32..36].try_into().ok()?) as usize;
        if u_off < li_hdr_size {
            return None;
        }
        let base = read_utf16_z_slice(li_slice, u_off)?;
        let suffix = if u_suffix_off >= li_hdr_size {
            read_utf16_z_slice(li_slice, u_suffix_off)?
        } else {
            String::new()
        };
        if suffix.is_empty() { base } else { format!("{base}{suffix}") }
    } else {
        let a_off = u32::from_le_bytes(li_slice[16..20].try_into().ok()?) as usize;
        let s_off = u32::from_le_bytes(li_slice[24..28].try_into().ok()?) as usize;
        if a_off < li_hdr_size {
            return None;
        }
        let base = read_ascii_z_slice(li_slice, a_off)?;
        let suffix = if s_off >= li_hdr_size {
            read_ascii_z_slice(li_slice, s_off)?
        } else {
            String::new()
        };
        if suffix.is_empty() { base } else { format!("{base}{suffix}") }
    };

    let target = clean_target_path(&expand_env_vars(&local_base));
    if target.is_empty() || !is_local_drive_path(&target) {
        return None;
    }
    pos = li_start + li_size;

    // Parse optional StringData strictly (any truncation falls back cleanly to COM).
    let is_unicode = (flags & IS_UNICODE) != 0;
    let mut description = None;
    let mut working_dir = None;
    let mut args = None;
    let mut icon_path = None;

    if is_unicode {
        if (flags & HAS_NAME) != 0 {
            let s = read_counted_utf16(data, &mut pos)?;
            if !s.is_empty() {
                description = Some(s);
            }
        }
        if (flags & HAS_REL_PATH) != 0 {
            let _ = read_counted_utf16(data, &mut pos)?;
        }
        if (flags & HAS_WORKING_DIR) != 0 {
            let s = expand_env_vars(&read_counted_utf16(data, &mut pos)?);
            if !s.is_empty() {
                working_dir = Some(s);
            }
        }
        if (flags & HAS_ARGS) != 0 {
            let s = read_counted_utf16(data, &mut pos)?;
            if !s.is_empty() {
                args = Some(s);
            }
        }
        if (flags & HAS_ICON) != 0 {
            let s = clean_target_path(&expand_env_vars(&read_counted_utf16(data, &mut pos)?));
            if !s.is_empty() && Path::new(&s).is_file() {
                icon_path = Some(s);
            }
        }
    } else if (flags & (HAS_NAME | HAS_WORKING_DIR | HAS_ARGS | HAS_ICON)) != 0 {
        return None;
    }

    Some(ResolvedShortcut {
        target,
        args,
        working_dir,
        icon_path,
        description,
    })
}

fn read_ascii_z_slice(slice: &[u8], offset: usize) -> Option<String> {
    if offset >= slice.len() {
        return None;
    }
    let tail = &slice[offset..];
    let end = tail.iter().position(|&b| b == 0)?;
    let raw = &tail[..end];
    if !raw.is_ascii() {
        return None;
    }
    std::str::from_utf8(raw).ok().map(str::to_string)
}

fn read_utf16_z_slice(slice: &[u8], offset: usize) -> Option<String> {
    if offset >= slice.len() {
        return None;
    }
    let mut units = Vec::new();
    let mut p = offset;
    let mut found_nul = false;
    while p + 1 < slice.len() {
        let u = u16::from_le_bytes([slice[p], slice[p + 1]]);
        if u == 0 {
            found_nul = true;
            break;
        }
        units.push(u);
        p += 2;
    }
    if !found_nul {
        return None;
    }
    Some(String::from_utf16_lossy(&units))
}

fn read_counted_utf16(data: &[u8], pos: &mut usize) -> Option<String> {
    if *pos + 2 > data.len() {
        return None;
    }
    let count = u16::from_le_bytes(data[*pos..*pos + 2].try_into().ok()?) as usize;
    let byte_len = count.checked_mul(2)?;
    let start = (*pos).checked_add(2)?;
    let end = start.checked_add(byte_len)?;
    if end > data.len() {
        return None;
    }
    let mut units = Vec::with_capacity(count);
    for chunk in data[start..end].chunks_exact(2) {
        units.push(u16::from_le_bytes([chunk[0], chunk[1]]));
    }
    *pos = end;
    Some(String::from_utf16_lossy(&units).trim().to_string())
}

/// Checks whether a `.lnk` file on disk is empty (`0` bytes) or all `0x00` bytes.
pub fn is_zero_filled_or_empty(path: &Path) -> io::Result<bool> {
    Ok(matches!(read_lnk_prefix(path)?, RawLnkRead::ZeroFilled))
}

/// Resolves a `.lnk` file using the direct 4 KB MS-SHLLINK fast parser with fallback to `IShellLinkW`.
pub fn resolve_lnk(path: &Path) -> ShortcutStatus {
    resolve_lnk_with(path, None)
}

fn resolve_lnk_with(
    path: &Path,
    reused: Option<&(IShellLinkW, IPersistFile)>,
) -> ShortcutStatus {
    let stem = path
        .file_stem()
        .and_then(|s| s.to_str())
        .unwrap_or("");
    if is_noise_shortcut(stem) {
        return ShortcutStatus::Ignored;
    }

    match read_lnk_prefix(path) {
        Ok(RawLnkRead::ZeroFilled) => return ShortcutStatus::CorruptedZeroFill,
        Ok(RawLnkRead::Bytes { buf, len, truncated }) => {
            if !truncated
                && let Some(rs) = try_parse_lnk_fast(&buf[..len])
            {
                if is_noise_target(&rs.target) {
                    return ShortcutStatus::Ignored;
                }
                return ShortcutStatus::Valid(rs);
            }
        }
        Err(_) => return ShortcutStatus::Failed,
    }

    let owned_pair;
    let (shell_link, persist): (&IShellLinkW, &IPersistFile) = if let Some((l, p)) = reused {
        (l, p)
    } else {
        let _com = ComGuard::init_sta();
        let shell_link: IShellLinkW =
            match unsafe { CoCreateInstance(&ShellLink, None, CLSCTX_INPROC_SERVER) } {
                Ok(link) => link,
                Err(_) => return ShortcutStatus::Failed,
            };
        let persist: IPersistFile = match shell_link.cast() {
            Ok(pf) => pf,
            Err(_) => return ShortcutStatus::Failed,
        };
        owned_pair = (shell_link, persist);
        (&owned_pair.0, &owned_pair.1)
    };

    let wide_path = to_wide(&path.to_string_lossy());
    if unsafe { persist.Load(PCWSTR::from_raw(wide_path.as_ptr()), STGM_READ) }.is_err() {
        return ShortcutStatus::Failed;
    }

    let mut raw_target = read_link_path(shell_link, 0);
    if raw_target.is_empty() {
        raw_target = read_link_path(shell_link, SLGP_RAWPATH.0 as u32);
    }

    let target = clean_target_path(&expand_env_vars(&raw_target));
    if target.is_empty() {
        // Likely a shell/UWP link without a filesystem path; covered by shell:AppsFolder.
        return ShortcutStatus::Ignored;
    }
    if is_noise_target(&target) {
        return ShortcutStatus::Ignored;
    }

    let args = read_link_buf(shell_link, LinkField::Args)
        .filter(|s| !s.is_empty());
    let working_dir = read_link_buf(shell_link, LinkField::WorkingDir)
        .map(|s| expand_env_vars(&s))
        .filter(|s| !s.is_empty());
    let icon_path = read_link_icon_path(shell_link)
        .map(|s| clean_target_path(&expand_env_vars(&s)))
        .filter(|s| !s.is_empty() && Path::new(s).is_file());
    let description = read_link_buf(shell_link, LinkField::Description)
        .filter(|s| !s.is_empty());

    ShortcutStatus::Valid(ResolvedShortcut {
        target,
        args,
        working_dir,
        icon_path,
        description,
    })
}

enum LinkField {
    Args,
    WorkingDir,
    Description,
}

fn read_link_path(link: &IShellLinkW, flags: u32) -> String {
    let mut buf = [0u16; 1024];
    let mut fd = WIN32_FIND_DATAW::default();
    if unsafe { link.GetPath(&mut buf, &mut fd, flags) }.is_ok() {
        utf16_z_to_string(&buf).trim().to_string()
    } else {
        String::new()
    }
}

fn read_link_buf(link: &IShellLinkW, field: LinkField) -> Option<String> {
    let mut buf = [0u16; 1024];
    let res = match field {
        LinkField::Args => unsafe { link.GetArguments(&mut buf) },
        LinkField::WorkingDir => unsafe { link.GetWorkingDirectory(&mut buf) },
        LinkField::Description => unsafe { link.GetDescription(&mut buf) },
    };
    if res.is_ok() {
        let s = utf16_z_to_string(&buf).trim().to_string();
        (!s.is_empty()).then_some(s)
    } else {
        None
    }
}

fn read_link_icon_path(link: &IShellLinkW) -> Option<String> {
    let mut buf = [0u16; 1024];
    let mut index = 0i32;
    if unsafe { link.GetIconLocation(&mut buf, &mut index) }.is_ok() {
        let s = utf16_z_to_string(&buf).trim().to_string();
        (!s.is_empty()).then_some(s)
    } else {
        None
    }
}

fn clean_target_path(s: &str) -> String {
    let trimmed = s.trim().trim_matches('"');
    if trimmed.to_ascii_lowercase().starts_with("shell:") {
        return trimmed.to_string();
    }
    let normalized = trimmed.replace('/', "\\");
    // Strip trailing icon-index suffix like `,0` if present.
    if let Some((base, idx)) = normalized.rsplit_once(',') {
        if !idx.is_empty() && idx.chars().all(|c| c.is_ascii_digit() || c == '-') {
            return base.trim().to_string();
        }
    }
    normalized
}

/// Discovers Start Menu Programs directories (per-user and machine-wide).
pub fn start_menu_dirs() -> Vec<PathBuf> {
    let _com = ComGuard::init_sta();
    let mut dirs = Vec::new();

    if let Some(p) = known_folder_path(&FOLDERID_Programs) {
        dirs.push(p);
    } else if let Ok(appdata) = std::env::var("APPDATA") {
        dirs.push(PathBuf::from(appdata).join("Microsoft\\Windows\\Start Menu\\Programs"));
    }

    if let Some(p) = known_folder_path(&FOLDERID_CommonPrograms) {
        dirs.push(p);
    } else if let Ok(program_data) = std::env::var("PROGRAMDATA") {
        dirs.push(PathBuf::from(program_data).join("Microsoft\\Windows\\Start Menu\\Programs"));
    }

    dirs.retain(|d| d.is_dir());
    dirs.sort();
    dirs.dedup();
    dirs
}

fn known_folder_path(folder_id: *const windows::core::GUID) -> Option<PathBuf> {
    let pwstr: PWSTR = unsafe { SHGetKnownFolderPath(folder_id, KF_FLAG_DEFAULT, None) }.ok()?;
    let s = super::pwstr_to_string_and_free(pwstr);
    (!s.is_empty()).then(|| PathBuf::from(s))
}

/// Scans Start Menu `.lnk` shortcuts, counting any zero-filled corrupted files.
pub fn scan_start_menu(broken_out: &mut usize) -> Vec<AppEntry> {
    let _com = ComGuard::init_sta();
    let reused = unsafe { CoCreateInstance::<_, IShellLinkW>(&ShellLink, None, CLSCTX_INPROC_SERVER) }
        .ok()
        .and_then(|link| link.cast::<IPersistFile>().ok().map(|pf| (link, pf)));
    let dirs = start_menu_dirs();
    let mut entries = Vec::new();

    for root in dirs {
        walk_lnk_dir(&root, 0, &reused, &mut entries, broken_out);
        if entries.len() >= MAX_START_MENU_ITEMS {
            break;
        }
    }

    entries
}

fn walk_lnk_dir(
    dir: &Path,
    depth: usize,
    reused: &Option<(IShellLinkW, IPersistFile)>,
    out: &mut Vec<AppEntry>,
    broken_out: &mut usize,
) {
    if depth > MAX_SHORTCUT_SCAN_DEPTH || out.len() >= MAX_START_MENU_ITEMS {
        return;
    }

    let Ok(read_dir) = std::fs::read_dir(dir) else {
        return;
    };

    for item in read_dir.flatten() {
        if out.len() >= MAX_START_MENU_ITEMS {
            break;
        }
        let path = item.path();
        let Ok(file_type) = item.file_type() else {
            continue;
        };
        if file_type.is_dir() {
            walk_lnk_dir(&path, depth + 1, reused, out, broken_out);
            continue;
        }
        let is_lnk = path
            .extension()
            .and_then(|e| e.to_str())
            .is_some_and(|e| e.eq_ignore_ascii_case("lnk"));
        if !is_lnk {
            continue;
        }

        let name = path
            .file_stem()
            .and_then(|s| s.to_str())
            .unwrap_or("")
            .trim()
            .to_string();
        if name.is_empty() || is_noise_shortcut(&name) {
            continue;
        }

        let modified = item.metadata().ok().and_then(|m| m.modified().ok());
        match resolve_lnk_with(&path, reused.as_ref()) {
            ShortcutStatus::Valid(rs) => {
                // Skip shortcuts targeting missing local files so dead entries don't pollute search
                // (network paths are left untouched without blocking stat checks).
                if is_local_drive_path(&rs.target) && !Path::new(&rs.target).exists() {
                    continue;
                }
                let subtitle = rs
                    .description
                    .filter(|d| d.len() <= 64)
                    .unwrap_or_else(|| "Application".to_string());
                let icon_path = rs.icon_path.or_else(|| Some(rs.target.clone()));
                let id = format!("lnk:{}", path.to_string_lossy().to_ascii_lowercase());
                out.push(build_app_entry(
                    id,
                    name,
                    subtitle,
                    rs.target,
                    rs.args,
                    rs.working_dir,
                    None,
                    icon_path,
                    AppKind::Win32,
                    modified,
                ));
            }
            ShortcutStatus::CorruptedZeroFill => {
                *broken_out += 1;
                let id = format!("broken:{}", path.to_string_lossy().to_ascii_lowercase());
                out.push(build_app_entry(
                    id,
                    name,
                    "Broken shortcut (zero-filled)".to_string(),
                    String::new(),
                    None,
                    None,
                    None,
                    None,
                    AppKind::BrokenShortcut,
                    modified,
                ));
            }
            ShortcutStatus::Ignored | ShortcutStatus::Failed => {}
        }
    }
}

fn is_local_drive_path(path: &str) -> bool {
    let bytes = path.as_bytes();
    bytes.len() >= 3 && bytes[0].is_ascii_alphabetic() && bytes[1] == b':' && (bytes[2] == b'\\' || bytes[2] == b'/')
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn zero_fill_detection() {
        assert!(is_zero_fill_slice(&[]));
        assert!(is_zero_fill_slice(&[0u8; 64]));
        assert!(!is_zero_fill_slice(&[0x4C, 0x00, 0x00, 0x00]));
        assert!(!is_zero_fill_slice(&[0, 0, 0, 1]));
    }

    #[test]
    fn noise_shortcut_filtering() {
        assert!(is_noise_shortcut("Uninstall Brave"));
        assert!(is_noise_shortcut("Remove Foo"));
        assert!(is_noise_shortcut("Help"));
        assert!(is_noise_shortcut("Python Documentation"));
        assert!(is_noise_shortcut("Release Notes"));
        assert!(!is_noise_shortcut("Brave"));
        assert!(!is_noise_shortcut("Windows Terminal"));
        assert!(!is_noise_shortcut("Helpdesk Client"));
    }

    #[test]
    fn fast_lnk_parser_reads_standard_local_target() {
        let mut raw = vec![0u8; 0x4C];
        raw[0..4].copy_from_slice(&0x4Cu32.to_le_bytes());
        raw[4..20].copy_from_slice(&[
            0x01, 0x14, 0x02, 0x00, 0x00, 0x00, 0x00, 0x00,
            0xC0, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x46,
        ]);
        // HasLinkInfo | IsUnicode
        raw[20..24].copy_from_slice(&((1u32 << 1) | (1u32 << 7)).to_le_bytes());

        let path_bytes = b"C:\\Windows\\notepad.exe\0";
        let suffix_bytes = b"\0";
        let li_hdr = 0x1Cu32;
        let li_size = li_hdr + path_bytes.len() as u32 + suffix_bytes.len() as u32;
        let mut li = vec![0u8; li_size as usize];
        li[0..4].copy_from_slice(&li_size.to_le_bytes());
        li[4..8].copy_from_slice(&li_hdr.to_le_bytes());
        li[8..12].copy_from_slice(&1u32.to_le_bytes()); // VolumeIDAndLocalBasePath
        li[16..20].copy_from_slice(&li_hdr.to_le_bytes());
        let suffix_off = li_hdr + path_bytes.len() as u32;
        li[24..28].copy_from_slice(&suffix_off.to_le_bytes());
        li[li_hdr as usize..suffix_off as usize].copy_from_slice(path_bytes);
        li[suffix_off as usize] = 0;
        raw.extend_from_slice(&li);

        let parsed = try_parse_lnk_fast(&raw).expect("fast parse");
        assert_eq!(parsed.target, "C:\\Windows\\notepad.exe");
    }
}
