//! Background `ReadDirectoryChangesW` watcher with 400 ms debounce.

use std::ffi::c_void;
use std::path::PathBuf;
use std::thread::{self, JoinHandle};
use std::time::{Duration, Instant};

use windows::Win32::Foundation::{CloseHandle, HANDLE, WAIT_OBJECT_0, WAIT_TIMEOUT};
use windows::Win32::Storage::FileSystem::{
    CreateFileW, FILE_FLAG_BACKUP_SEMANTICS, FILE_FLAG_OVERLAPPED, FILE_LIST_DIRECTORY,
    FILE_NOTIFY_CHANGE_DIR_NAME, FILE_NOTIFY_CHANGE_FILE_NAME, FILE_NOTIFY_CHANGE_LAST_WRITE,
    FILE_SHARE_DELETE, FILE_SHARE_READ, FILE_SHARE_WRITE, OPEN_EXISTING,
};
use windows::Win32::System::Threading::{CreateEventW, SetEvent, WaitForMultipleObjects};
use windows::core::PCWSTR;

use super::to_wide;

/// Default debounce window after filesystem events settle.
pub const DEFAULT_DEBOUNCE: Duration = Duration::from_millis(400);

const NOTIFY_BUF_U32_LEN: usize = 4096; // 16 KiB, 4-byte aligned for FILE_NOTIFY_INFORMATION.
const WAIT_INFINITE: u32 = u32::MAX;

#[repr(C)]
struct Overlapped {
    internal: usize,
    internal_high: usize,
    offset: u32,
    offset_high: u32,
    h_event: HANDLE,
}

// Local kernel32 bindings keep Cargo.toml untouched (no extra `Win32_System_IO` feature required).
#[link(name = "kernel32")]
unsafe extern "system" {
    fn ReadDirectoryChangesW(
        h_directory: HANDLE,
        lp_buffer: *mut c_void,
        n_buffer_length: u32,
        b_watch_subtree: i32,
        dw_notify_filter: u32,
        lp_bytes_returned: *mut u32,
        lp_overlapped: *mut Overlapped,
        lp_completion_routine: *const c_void,
    ) -> i32;

    fn CancelIoEx(h_file: HANDLE, lp_overlapped: *mut Overlapped) -> i32;

    fn GetOverlappedResult(
        h_file: HANDLE,
        lp_overlapped: *mut Overlapped,
        lp_number_of_bytes_transferred: *mut u32,
        b_wait: i32,
    ) -> i32;

    fn ResetEvent(h_event: HANDLE) -> i32;
}

struct WatchEntry {
    dir_handle: HANDLE,
    event: HANDLE,
    overlapped: Box<Overlapped>,
    buffer: Box<[u32; NOTIFY_BUF_U32_LEN]>,
    pending: bool,
}

impl WatchEntry {
    fn issue_read(&mut self) -> bool {
        unsafe {
            let _ = ResetEvent(self.event);
            self.overlapped.internal = 0;
            self.overlapped.internal_high = 0;
            self.overlapped.offset = 0;
            self.overlapped.offset_high = 0;
            self.overlapped.h_event = self.event;

            let filter = (FILE_NOTIFY_CHANGE_FILE_NAME
                | FILE_NOTIFY_CHANGE_DIR_NAME
                | FILE_NOTIFY_CHANGE_LAST_WRITE)
                .0;
            let ok = ReadDirectoryChangesW(
                self.dir_handle,
                self.buffer.as_mut_ptr() as *mut c_void,
                (NOTIFY_BUF_U32_LEN * 4) as u32,
                1,
                filter,
                core::ptr::null_mut(),
                self.overlapped.as_mut() as *mut Overlapped,
                core::ptr::null(),
            );
            self.pending = ok != 0;
            self.pending
        }
    }

    fn cancel_and_drain(&mut self) {
        if self.pending {
            unsafe {
                let _ = CancelIoEx(self.dir_handle, self.overlapped.as_mut() as *mut Overlapped);
                let mut bytes = 0u32;
                let _ = GetOverlappedResult(
                    self.dir_handle,
                    self.overlapped.as_mut() as *mut Overlapped,
                    &mut bytes,
                    1,
                );
            }
            self.pending = false;
        }
    }
}

impl Drop for WatchEntry {
    fn drop(&mut self) {
        self.cancel_and_drain();
        unsafe {
            if !self.event.is_invalid() {
                let _ = CloseHandle(self.event);
            }
            if !self.dir_handle.is_invalid() {
                let _ = CloseHandle(self.dir_handle);
            }
        }
    }
}

/// Watches one or more directories recursively using overlapped `ReadDirectoryChangesW`.
pub struct DirWatcher {
    stop_event: Option<isize>,
    thread: Option<JoinHandle<()>>,
}

impl DirWatcher {
    pub fn start(
        dirs: Vec<PathBuf>,
        debounce: Duration,
        on_change: impl Fn() + Send + 'static,
    ) -> Self {
        let stop_handle = match unsafe { CreateEventW(None, true, false, PCWSTR::null()) } {
            Ok(h) => h,
            Err(_) => {
                return Self {
                    stop_event: None,
                    thread: None,
                };
            }
        };
        let stop_raw = stop_handle.0 as isize;

        let handle = thread::Builder::new()
            .name("guz-dir-watcher".to_string())
            .stack_size(256 * 1024)
            .spawn(move || {
                let stop = HANDLE(stop_raw as *mut c_void);
                run_watcher(dirs, stop, debounce, on_change);
            })
            .ok();

        if handle.is_none() {
            unsafe {
                let _ = CloseHandle(stop_handle);
            }
            return Self {
                stop_event: None,
                thread: None,
            };
        }

        Self {
            stop_event: Some(stop_raw),
            thread: handle,
        }
    }

    pub fn shutdown(&mut self) {
        if let Some(raw) = self.stop_event {
            let stop = HANDLE(raw as *mut c_void);
            unsafe {
                let _ = SetEvent(stop);
            }
        }
        if let Some(join) = self.thread.take() {
            let _ = join.join();
        }
        if let Some(raw) = self.stop_event.take() {
            unsafe {
                let _ = CloseHandle(HANDLE(raw as *mut c_void));
            }
        }
    }
}

impl Drop for DirWatcher {
    fn drop(&mut self) {
        self.shutdown();
    }
}

fn run_watcher(
    dirs: Vec<PathBuf>,
    stop_event: HANDLE,
    debounce: Duration,
    on_change: impl Fn() + Send + 'static,
) {
    let mut watches = Vec::new();
    for dir in dirs {
        if !dir.is_dir() {
            continue;
        }
        let wide = to_wide(&dir.to_string_lossy());
        let dir_handle = match unsafe {
            CreateFileW(
                PCWSTR::from_raw(wide.as_ptr()),
                FILE_LIST_DIRECTORY.0,
                FILE_SHARE_READ | FILE_SHARE_WRITE | FILE_SHARE_DELETE,
                None,
                OPEN_EXISTING,
                FILE_FLAG_BACKUP_SEMANTICS | FILE_FLAG_OVERLAPPED,
                None,
            )
        } {
            Ok(h) => h,
            Err(_) => continue,
        };

        let event = match unsafe { CreateEventW(None, true, false, PCWSTR::null()) } {
            Ok(e) => e,
            Err(_) => {
                unsafe {
                    let _ = CloseHandle(dir_handle);
                }
                continue;
            }
        };

        let mut entry = WatchEntry {
            dir_handle,
            event,
            overlapped: Box::new(Overlapped {
                internal: 0,
                internal_high: 0,
                offset: 0,
                offset_high: 0,
                h_event: event,
            }),
            buffer: Box::new([0u32; NOTIFY_BUF_U32_LEN]),
            pending: false,
        };
        if entry.issue_read() {
            watches.push(entry);
        }
    }

    if watches.is_empty() {
        return;
    }

    let mut wait_handles = Vec::with_capacity(1 + watches.len());
    wait_handles.push(stop_event);
    for w in &watches {
        wait_handles.push(w.event);
    }

    let mut dirty_deadline: Option<Instant> = None;

    loop {
        let timeout_ms = match dirty_deadline {
            Some(deadline) => {
                let now = Instant::now();
                if now >= deadline {
                    dirty_deadline = None;
                    on_change();
                    WAIT_INFINITE
                } else {
                    deadline.duration_since(now).as_millis().min(WAIT_INFINITE as u128 - 1) as u32
                }
            }
            None => WAIT_INFINITE,
        };

        let res = unsafe { WaitForMultipleObjects(&wait_handles, false, timeout_ms) };
        if res == WAIT_OBJECT_0 {
            break;
        }
        if res == WAIT_TIMEOUT {
            if dirty_deadline.is_some() {
                dirty_deadline = None;
                on_change();
            }
            continue;
        }

        let base = WAIT_OBJECT_0.0;
        let idx = res.0.wrapping_sub(base) as usize;
        if idx >= 1 && idx <= watches.len() {
            let w = &mut watches[idx - 1];
            let mut bytes = 0u32;
            let _ = unsafe {
                GetOverlappedResult(
                    w.dir_handle,
                    w.overlapped.as_mut() as *mut Overlapped,
                    &mut bytes,
                    0,
                )
            };
            w.pending = false;
            let _ = w.issue_read();
            dirty_deadline = Some(Instant::now() + debounce);
        } else {
            // Unexpected wait failure; exit cleanly rather than busy-spinning.
            break;
        }
    }
    // `watches` drops here and calls `cancel_and_drain` on every pending overlapped read.
}
