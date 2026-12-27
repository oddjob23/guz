//! Background Shell icon extraction (`64x64` top-down premultiplied BGRA)
//! backed by `%LocalAppData%\luma\icons.cache`.

pub mod disk_cache;

use std::collections::{HashSet, VecDeque};
use std::ffi::c_void;
use std::mem::size_of;
use std::sync::{
    Arc, Condvar, Mutex,
    mpsc::{self, Receiver, SyncSender, TryRecvError},
};
use std::thread::{self, JoinHandle};

use windows::Win32::Foundation::{HWND, LPARAM, SIZE, WPARAM};
use windows::Win32::Graphics::Gdi::{
    BI_RGB, BITMAP, BITMAPINFO, BITMAPINFOHEADER, CreateCompatibleDC, CreateDIBSection,
    DIB_RGB_COLORS, DeleteDC, DeleteObject, GetDC, GetDIBits, GetObjectW, HBITMAP, HGDIOBJ,
    ReleaseDC, SelectObject,
};
use windows::Win32::Storage::FileSystem::FILE_ATTRIBUTE_NORMAL;
use windows::Win32::UI::Shell::{
    IShellItemImageFactory, SHCreateItemFromParsingName, SHFILEINFOW, SHGFI_ICON,
    SHGFI_LARGEICON, SHGetFileInfoW, SIIGBF_BIGGERSIZEOK, SIIGBF_ICONONLY, SIIGBF_RESIZETOFIT,
};
use windows::Win32::UI::WindowsAndMessaging::{DI_NORMAL, DestroyIcon, DrawIconEx, HICON, PostMessageW};
use windows::core::PCWSTR;

use crate::core::WM_APP_ICON_READY;
use crate::indexer::{lnk::ComGuard, to_wide};

use self::disk_cache::{IconDiskCache, compute_mtime_hash, hash_key};

const TARGET_ICON_SIZE: i32 = 64;
const MAX_PENDING_REQUESTS: usize = 256;
const MAX_READY_TILES: usize = 128;
const PERIODIC_FLUSH_COUNT: usize = 24;

/// Decoded icon tile ready for Direct2D atlas upload on the UI thread.
#[derive(Debug, Clone)]
pub struct IconTile {
    pub key: String,
    pub width: u32,
    pub height: u32,
    pub bgra: Vec<u8>,
}

struct RequestQueue {
    queue: VecDeque<String>,
    in_flight: HashSet<String>,
    shutdown: bool,
}

/// Single-worker asynchronous icon loader posting `WM_APP_ICON_READY` when tiles arrive.
pub struct IconLoader {
    shared: Arc<(Mutex<RequestQueue>, Condvar)>,
    ready_rx: Receiver<IconTile>,
    worker: Option<JoinHandle<()>>,
}

impl IconLoader {
    pub fn new(notify_hwnd: Option<HWND>) -> Self {
        let shared = Arc::new((
            Mutex::new(RequestQueue {
                queue: VecDeque::with_capacity(64),
                in_flight: HashSet::with_capacity(128),
                shutdown: false,
            }),
            Condvar::new(),
        ));
        let (ready_tx, ready_rx) = mpsc::sync_channel(MAX_READY_TILES);

        let notify_raw = notify_hwnd
            .filter(|h| !h.is_invalid())
            .map(|h| h.0 as isize);

        let shared_bg = Arc::clone(&shared);
        let worker = thread::Builder::new()
            .name("luma-icon-loader".to_string())
            .spawn(move || {
                run_worker(shared_bg, ready_tx, notify_raw);
            })
            .ok();

        Self {
            shared,
            ready_rx,
            worker,
        }
    }

    /// Enqueues an icon extraction request if not already pending (never blocks the UI thread).
    pub fn request(&self, path: &str) {
        let trimmed = path.trim();
        if trimmed.is_empty() {
            return;
        }
        let (lock, cvar) = &*self.shared;
        let Ok(mut state) = lock.lock() else {
            return;
        };
        if state.shutdown || state.queue.len() >= MAX_PENDING_REQUESTS {
            return;
        }
        if state.in_flight.insert(trimmed.to_string()) {
            state.queue.push_back(trimmed.to_string());
            cvar.notify_one();
        }
    }

    /// Drains all completed icon tiles into `out` without blocking.
    pub fn drain_ready(&self, out: &mut Vec<IconTile>) {
        loop {
            match self.ready_rx.try_recv() {
                Ok(tile) => out.push(tile),
                Err(TryRecvError::Empty) | Err(TryRecvError::Disconnected) => break,
            }
        }
    }

    /// Stops the background worker, flushes the disk cache, and joins the thread.
    pub fn shutdown(&mut self) {
        {
            let (lock, cvar) = &*self.shared;
            let mut state = lock.lock().unwrap_or_else(|e| e.into_inner());
            state.shutdown = true;
            state.queue.clear();
            cvar.notify_all();
        }
        if let Some(worker) = self.worker.take() {
            let _ = worker.join();
        }
    }
}

impl Drop for IconLoader {
    fn drop(&mut self) {
        self.shutdown();
    }
}

fn run_worker(
    shared: Arc<(Mutex<RequestQueue>, Condvar)>,
    ready_tx: SyncSender<IconTile>,
    notify_raw: Option<isize>,
) {
    let _com = ComGuard::init_sta();
    let mut cache = IconDiskCache::load_default();
    let mut failed = HashSet::<String>::new();

    loop {
        let next_path = {
            let (lock, cvar) = &*shared;
            let mut state = lock.lock().unwrap_or_else(|e| e.into_inner());
            while state.queue.is_empty() && !state.shutdown {
                state = cvar.wait(state).unwrap_or_else(|e| e.into_inner());
            }
            if state.shutdown {
                break;
            }
            state.queue.pop_front()
        };

        let Some(path) = next_path else {
            continue;
        };

        if !failed.contains(&path) {
            let key_hash = hash_key(&path);
            let mtime_hash = compute_mtime_hash(&path);

            let tile = if let Some(cached) = cache.get(key_hash, mtime_hash) {
                Some(IconTile {
                    key: path.clone(),
                    width: cached.width,
                    height: cached.height,
                    bgra: cached.bgra,
                })
            } else if let Some(extracted) = extract_icon_bgra(&path, TARGET_ICON_SIZE) {
                cache.insert(
                    key_hash,
                    mtime_hash,
                    extracted.width,
                    extracted.height,
                    extracted.bgra.clone(),
                );
                if cache.unsaved_inserts() >= PERIODIC_FLUSH_COUNT {
                    let _ = cache.save_if_dirty();
                }
                Some(extracted)
            } else {
                failed.insert(path.clone());
                None
            };

            if let Some(tile) = tile {
                if ready_tx.try_send(tile).is_ok() {
                    if let Some(raw) = notify_raw {
                        unsafe {
                            let _ = PostMessageW(
                                Some(HWND(raw as *mut c_void)),
                                WM_APP_ICON_READY,
                                WPARAM(0),
                                LPARAM(0),
                            );
                        }
                    }
                }
            }
        }

        // Remove from in-flight once finished so callers can re-request if evicted from atlas.
        let (lock, _) = &*shared;
        if let Ok(mut state) = lock.lock() {
            state.in_flight.remove(&path);
        }
    }

    let _ = cache.save_if_dirty();
}

struct BitmapGuard(HBITMAP);

impl Drop for BitmapGuard {
    fn drop(&mut self) {
        if !self.0.is_invalid() {
            unsafe {
                let _ = DeleteObject(HGDIOBJ(self.0.0));
            }
        }
    }
}

fn normalize_icon_path(path: &str) -> String {
    let trimmed = path.trim().trim_matches('"');
    if trimmed.to_ascii_lowercase().starts_with("shell:") {
        return trimmed.to_string();
    }
    let normalized = trimmed.replace('/', "\\");
    if let Some((base, idx)) = normalized.rsplit_once(',') {
        if !idx.is_empty() && idx.chars().all(|c| c.is_ascii_digit() || c == '-') {
            return base.trim().to_string();
        }
    }
    normalized
}

struct IconGuard(HICON);

impl Drop for IconGuard {
    fn drop(&mut self) {
        if !self.0.is_invalid() {
            unsafe {
                let _ = DestroyIcon(self.0);
            }
        }
    }
}

/// Extracts a top-down premultiplied BGRA icon via `IShellItemImageFactory`
/// with fallback to `SHGetFileInfoW` + `DrawIconEx` for `.ico` / shell edge cases.
fn extract_icon_bgra(path: &str, size: i32) -> Option<IconTile> {
    let norm = normalize_icon_path(path);
    let wide = to_wide(&norm);
    if let Some(tile) = extract_via_image_factory(path, &wide, size) {
        return Some(tile);
    }
    extract_via_shgetfileinfo(path, &wide, size)
}

fn extract_via_image_factory(orig_key: &str, wide: &[u16], size: i32) -> Option<IconTile> {
    let factory: IShellItemImageFactory = unsafe {
        SHCreateItemFromParsingName(PCWSTR::from_raw(wide.as_ptr()), None)
    }
    .ok()?;

    let req = SIZE { cx: size, cy: size };
    let hbm = unsafe {
        factory
            .GetImage(req, SIIGBF_ICONONLY | SIIGBF_RESIZETOFIT)
            .or_else(|_| factory.GetImage(req, SIIGBF_ICONONLY | SIIGBF_BIGGERSIZEOK))
    }
    .ok()?;
    let hbm_guard = BitmapGuard(hbm);

    let mut bm = BITMAP::default();
    let got = unsafe {
        GetObjectW(
            HGDIOBJ(hbm_guard.0.0),
            size_of::<BITMAP>() as i32,
            Some(&mut bm as *mut BITMAP as *mut c_void),
        )
    };
    if got == 0 || bm.bmWidth <= 0 || bm.bmHeight <= 0 {
        return None;
    }

    let width = bm.bmWidth as u32;
    let height = bm.bmHeight as u32;
    if width > 256 || height > 256 {
        return None;
    }

    let mut bmi = BITMAPINFO::default();
    bmi.bmiHeader = BITMAPINFOHEADER {
        biSize: size_of::<BITMAPINFOHEADER>() as u32,
        biWidth: width as i32,
        biHeight: -(height as i32), // Negative height = top-down rows for Direct2D.
        biPlanes: 1,
        biBitCount: 32,
        biCompression: BI_RGB.0,
        ..Default::default()
    };

    let mut bgra = vec![0u8; (width as usize) * (height as usize) * 4];
    let hdc = unsafe { GetDC(None) };
    if hdc.is_invalid() {
        return None;
    }
    let lines = unsafe {
        GetDIBits(
            hdc,
            hbm_guard.0,
            0,
            height,
            Some(bgra.as_mut_ptr() as *mut c_void),
            &mut bmi,
            DIB_RGB_COLORS,
        )
    };
    unsafe {
        let _ = ReleaseDC(None, hdc);
    }
    if lines == 0 {
        return None;
    }

    ensure_premultiplied_bgra(&mut bgra);

    Some(IconTile {
        key: orig_key.to_string(),
        width,
        height,
        bgra,
    })
}

fn extract_via_shgetfileinfo(orig_key: &str, wide: &[u16], size: i32) -> Option<IconTile> {
    let mut shfi = SHFILEINFOW::default();
    let res = unsafe {
        SHGetFileInfoW(
            PCWSTR::from_raw(wide.as_ptr()),
            FILE_ATTRIBUTE_NORMAL,
            Some(&mut shfi),
            size_of::<SHFILEINFOW>() as u32,
            SHGFI_ICON | SHGFI_LARGEICON,
        )
    };
    if res == 0 || shfi.hIcon.is_invalid() {
        return None;
    }
    let icon_guard = IconGuard(shfi.hIcon);
    let dim = size.clamp(16, 128) as u32;

    let mut bmi = BITMAPINFO::default();
    bmi.bmiHeader = BITMAPINFOHEADER {
        biSize: size_of::<BITMAPINFOHEADER>() as u32,
        biWidth: dim as i32,
        biHeight: -(dim as i32),
        biPlanes: 1,
        biBitCount: 32,
        biCompression: BI_RGB.0,
        ..Default::default()
    };

    unsafe {
        let screen_dc = GetDC(None);
        if screen_dc.is_invalid() {
            return None;
        }
        let mem_dc = CreateCompatibleDC(Some(screen_dc));
        let _ = ReleaseDC(None, screen_dc);
        if mem_dc.is_invalid() {
            return None;
        }

        let mut bits: *mut c_void = std::ptr::null_mut();
        let dib = CreateDIBSection(Some(mem_dc), &bmi, DIB_RGB_COLORS, &mut bits, None, 0);
        let Ok(hbm) = dib else {
            let _ = DeleteDC(mem_dc);
            return None;
        };
        let _hbm_guard = BitmapGuard(hbm);
        if bits.is_null() {
            let _ = DeleteDC(mem_dc);
            return None;
        }

        let byte_len = (dim as usize) * (dim as usize) * 4;
        std::ptr::write_bytes(bits.cast::<u8>(), 0, byte_len);

        let old_obj = SelectObject(mem_dc, HGDIOBJ(hbm.0));
        let _ = DrawIconEx(
            mem_dc,
            0,
            0,
            icon_guard.0,
            dim as i32,
            dim as i32,
            0,
            None,
            DI_NORMAL,
        );
        let _ = SelectObject(mem_dc, old_obj);

        let mut bgra = vec![0u8; byte_len];
        std::ptr::copy_nonoverlapping(bits.cast::<u8>(), bgra.as_mut_ptr(), byte_len);
        let _ = DeleteDC(mem_dc);

        ensure_premultiplied_bgra(&mut bgra);
        Some(IconTile {
            key: orig_key.to_string(),
            width: dim,
            height: dim,
            bgra,
        })
    }
}

/// Ensures BGRA pixels conform to Direct2D's `PREMULTIPLIED` alpha invariant without
/// double-premultiplying icons already premultiplied by the Shell.
fn ensure_premultiplied_bgra(bgra: &mut [u8]) {
    let mut any_alpha = false;
    let mut any_rgb = false;
    let mut needs_premultiply = false;

    for px in bgra.chunks_exact(4) {
        let (b, g, r, a) = (px[0], px[1], px[2], px[3]);
        if a > 0 {
            any_alpha = true;
            if b > a || g > a || r > a {
                needs_premultiply = true;
            }
        } else if b > 0 || g > 0 || r > 0 {
            any_rgb = true;
        }
    }

    if !any_alpha && any_rgb {
        for px in bgra.chunks_exact_mut(4) {
            px[3] = 255;
        }
        return;
    }

    if needs_premultiply {
        for px in bgra.chunks_exact_mut(4) {
            let a = px[3] as u16;
            px[0] = ((px[0] as u16 * a + 127) / 255) as u8;
            px[1] = ((px[1] as u16 * a + 127) / 255) as u8;
            px[2] = ((px[2] as u16 * a + 127) / 255) as u8;
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn premultiply_handles_straight_and_legacy_zero_alpha() {
        let mut straight = [200u8, 100, 50, 128];
        ensure_premultiplied_bgra(&mut straight);
        assert!(straight[0] <= straight[3]);
        assert!(straight[1] <= straight[3]);
        assert!(straight[2] <= straight[3]);

        let mut legacy = [10u8, 20, 30, 0, 0, 0, 0, 0];
        ensure_premultiplied_bgra(&mut legacy);
        assert_eq!(legacy[3], 255);
        assert_eq!(legacy[7], 255);
    }

    #[test]
    fn normalizes_forward_slashes_and_icon_index() {
        assert_eq!(
            normalize_icon_path("C:/ProgramData/Riot Games/Metadata/league_of_legends.live/league_of_legends.live.ico,0"),
            "C:\\ProgramData\\Riot Games\\Metadata\\league_of_legends.live\\league_of_legends.live.ico"
        );
        assert_eq!(
            normalize_icon_path("shell:AppsFolder\\Microsoft.ScreenSketch_8wekyb3d8bbwe!App"),
            "shell:AppsFolder\\Microsoft.ScreenSketch_8wekyb3d8bbwe!App"
        );
    }
}
