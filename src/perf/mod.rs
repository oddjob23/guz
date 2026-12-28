//! Day-0 zero-allocation performance, frame-pacing, CPU, and RAM telemetry.
//!
//! Designed to cost 0.0% CPU when hidden/settled and zero heap allocations on
//! the hot rendering path.

#![allow(dead_code)]

use std::fmt::Write as _;
use windows::Win32::Foundation::FILETIME;
use windows::Win32::System::Performance::{QueryPerformanceCounter, QueryPerformanceFrequency};
use windows::Win32::System::ProcessStatus::{GetProcessMemoryInfo, PROCESS_MEMORY_COUNTERS_EX};
use windows::Win32::System::Threading::{GetCurrentProcess, GetProcessTimes, SetProcessWorkingSetSize};

pub const FRAME_HISTORY_CAP: usize = 240;
pub const SPARKLINE_LEN: usize = 60;

/// Current high-resolution timestamp in seconds (monotonic QPC).
#[inline]
pub fn qpc_now_ticks() -> i64 {
    let mut counter = 0i64;
    unsafe {
        let _ = QueryPerformanceCounter(&mut counter);
    }
    counter
}

#[inline]
pub fn qpc_frequency() -> f64 {
    let mut freq = 1i64;
    unsafe {
        let _ = QueryPerformanceFrequency(&mut freq);
    }
    (freq.max(1)) as f64
}

#[inline]
pub fn ticks_to_ms(delta_ticks: i64, freq: f64) -> f64 {
    (delta_ticks as f64) * 1000.0 / freq
}

/// Summary snapshot read by the live Direct2D Perf HUD and `--perf-smoke`.
#[derive(Debug, Clone, Copy, Default)]
pub struct PerfSnapshot {
    pub fps: f32,
    pub last_frame_ms: f32,
    pub avg_frame_ms: f32,
    pub p50_ms: f32,
    pub p95_ms: f32,
    pub p99_ms: f32,
    pub max_frame_ms: f32,
    pub jank_frames: u32,
    pub total_frames: u64,
    pub wake_to_frame_ms: f32,
    pub query_us: f32,
    pub working_set_mb: f32,
    pub private_mb: f32,
    pub cpu_percent: f32,
    pub target_hz: f32,
}

/// Fixed-capacity ring buffer tracking frame times without heap allocations.
pub struct FrameTracker {
    samples_ms: [f32; FRAME_HISTORY_CAP],
    head: usize,
    count: usize,
    total_frames: u64,
    jank_frames: u32,
    freq: f64,
    last_frame_tick: i64,
    wake_start_tick: Option<i64>,
    wake_to_frame_ms: f32,
    query_us: f32,
    target_hz: f32,
}

impl Default for FrameTracker {
    fn default() -> Self {
        Self::new(120.0)
    }
}

impl FrameTracker {
    pub fn new(target_hz: f32) -> Self {
        Self {
            samples_ms: [0.0; FRAME_HISTORY_CAP],
            head: 0,
            count: 0,
            total_frames: 0,
            jank_frames: 0,
            freq: qpc_frequency(),
            last_frame_tick: 0,
            wake_start_tick: None,
            wake_to_frame_ms: 0.0,
            query_us: 0.0,
            target_hz: target_hz.max(30.0),
        }
    }

    pub fn set_target_hz(&mut self, hz: f32) {
        if hz.is_finite() && hz >= 30.0 {
            self.target_hz = hz;
        }
    }

    pub fn target_hz(&self) -> f32 {
        self.target_hz
    }

    /// Marks the moment `Alt+Space` (or wake event) was received.
    #[inline]
    pub fn mark_wake_start(&mut self) {
        self.wake_start_tick = Some(qpc_now_ticks());
        self.last_frame_tick = 0;
    }

    /// Records the end of a presented frame using an explicit duration in milliseconds.
    #[inline]
    pub fn record_frame_ms(&mut self, frame_ms: f32) {
        let ms = frame_ms.clamp(0.0, 250.0);
        self.samples_ms[self.head] = ms;
        self.head = (self.head + 1) % FRAME_HISTORY_CAP;
        if self.count < FRAME_HISTORY_CAP {
            self.count += 1;
        }
        self.total_frames += 1;

        let vsync_budget_ms = 1000.0 / self.target_hz;
        if ms > vsync_budget_ms * 1.25 {
            self.jank_frames += 1;
        }
    }

    /// Marks a presented frame, measuring delta from the previous frame and any pending wake.
    #[inline]
    pub fn mark_frame_presented(&mut self) {
        let now = qpc_now_ticks();
        if let Some(wake) = self.wake_start_tick.take() {
            self.wake_to_frame_ms = ticks_to_ms(now - wake, self.freq) as f32;
        }
        if self.last_frame_tick != 0 {
            let dt = ticks_to_ms(now - self.last_frame_tick, self.freq) as f32;
            self.record_frame_ms(dt);
        }
        self.last_frame_tick = now;
    }

    /// Resets inter-frame delta after entering idle sleep so wakeup isn't counted as jank.
    #[inline]
    pub fn pause_idle(&mut self) {
        self.last_frame_tick = 0;
    }

    #[inline]
    pub fn record_query_us(&mut self, us: f32) {
        self.query_us = us;
    }

    #[inline]
    pub fn wake_to_frame_ms(&self) -> f32 {
        self.wake_to_frame_ms
    }

    #[inline]
    pub fn set_wake_to_frame_ms(&mut self, ms: f32) {
        self.wake_to_frame_ms = ms;
    }

    #[inline]
    pub fn reset_jank(&mut self) {
        self.jank_frames = 0;
    }

    /// Resets frame history, totals, jank counter, and frame clock before a fresh benchmark window.
    #[inline]
    pub fn reset_samples(&mut self) {
        self.samples_ms.fill(0.0);
        self.head = 0;
        self.count = 0;
        self.total_frames = 0;
        self.jank_frames = 0;
        self.last_frame_tick = 0;
    }

    /// Copies the most recent `SPARKLINE_LEN` frames (oldest -> newest) without allocating.
    pub fn copy_sparkline(&self, out: &mut [f32; SPARKLINE_LEN]) {
        out.fill(0.0);
        let n = self.count.min(SPARKLINE_LEN);
        for i in 0..n {
            let idx = (self.head + FRAME_HISTORY_CAP - n + i) % FRAME_HISTORY_CAP;
            out[SPARKLINE_LEN - n + i] = self.samples_ms[idx];
        }
    }

    pub fn snapshot(&self, mem_cpu: &ProcessMetrics) -> PerfSnapshot {
        let mut sorted = [0.0f32; FRAME_HISTORY_CAP];
        let n = self.count;
        let mut sum = 0.0f32;
        let mut max_ms = 0.0f32;
        for i in 0..n {
            let idx = (self.head + FRAME_HISTORY_CAP - n + i) % FRAME_HISTORY_CAP;
            let v = self.samples_ms[idx];
            sorted[i] = v;
            sum += v;
            if v > max_ms {
                max_ms = v;
            }
        }
        sorted[..n].sort_unstable_by(|a, b| a.total_cmp(b));

        let last_ms = if n > 0 {
            self.samples_ms[(self.head + FRAME_HISTORY_CAP - 1) % FRAME_HISTORY_CAP]
        } else {
            0.0
        };
        let avg_ms = if n > 0 { sum / (n as f32) } else { 0.0 };
        let pct = |p: f32| -> f32 {
            if n == 0 {
                return 0.0;
            }
            let pos = ((n - 1) as f32 * p).round() as usize;
            sorted[pos.min(n - 1)]
        };

        let fps = if avg_ms > 0.01 { 1000.0 / avg_ms } else { 0.0 };
        PerfSnapshot {
            fps,
            last_frame_ms: last_ms,
            avg_frame_ms: avg_ms,
            p50_ms: pct(0.50),
            p95_ms: pct(0.95),
            p99_ms: pct(0.99),
            max_frame_ms: max_ms,
            jank_frames: self.jank_frames,
            total_frames: self.total_frames,
            wake_to_frame_ms: self.wake_to_frame_ms,
            query_us: self.query_us,
            working_set_mb: mem_cpu.working_set_mb,
            private_mb: mem_cpu.private_mb,
            cpu_percent: mem_cpu.cpu_percent,
            target_hz: self.target_hz,
        }
    }
}

#[derive(Debug, Clone, Copy, Default)]
pub struct ProcessMetrics {
    pub working_set_mb: f32,
    pub private_mb: f32,
    pub cpu_percent: f32,
}

/// On-demand Windows process CPU & memory sampler (`0%` overhead when idle).
pub struct ProcessSampler {
    prev_wall_tick: i64,
    prev_proc_100ns: u64,
    freq: f64,
    num_cpus: f64,
    last: ProcessMetrics,
}

impl Default for ProcessSampler {
    fn default() -> Self {
        Self::new()
    }
}

impl ProcessSampler {
    pub fn new() -> Self {
        let num_cpus = std::thread::available_parallelism()
            .map(|n| n.get() as f64)
            .unwrap_or(1.0);
        let mut s = Self {
            prev_wall_tick: qpc_now_ticks(),
            prev_proc_100ns: read_process_cpu_100ns(),
            freq: qpc_frequency(),
            num_cpus,
            last: ProcessMetrics::default(),
        };
        s.refresh_memory_only();
        s
    }

    pub fn last(&self) -> ProcessMetrics {
        self.last
    }

    pub fn refresh_memory_only(&mut self) -> ProcessMetrics {
        let (ws, priv_b) = read_process_memory_bytes();
        self.last.working_set_mb = (ws as f64 / (1024.0 * 1024.0)) as f32;
        self.last.private_mb = (priv_b as f64 / (1024.0 * 1024.0)) as f32;
        self.last
    }

    /// Samples memory and average process CPU% since the previous `sample()` call.
    pub fn sample(&mut self) -> ProcessMetrics {
        self.refresh_memory_only();
        let now_tick = qpc_now_ticks();
        let now_proc = read_process_cpu_100ns();
        let wall_s = (now_tick - self.prev_wall_tick) as f64 / self.freq;
        let proc_s = now_proc.saturating_sub(self.prev_proc_100ns) as f64 / 10_000_000.0;

        if wall_s >= 0.05 {
            self.last.cpu_percent = ((proc_s / (wall_s * self.num_cpus)) * 100.0)
                .clamp(0.0, 100.0) as f32;
            self.prev_wall_tick = now_tick;
            self.prev_proc_100ns = now_proc;
        }
        self.last
    }
}

#[inline]
fn filetime_to_u64(ft: FILETIME) -> u64 {
    ((ft.dwHighDateTime as u64) << 32) | (ft.dwLowDateTime as u64)
}

fn read_process_cpu_100ns() -> u64 {
    let mut create = FILETIME::default();
    let mut exit = FILETIME::default();
    let mut kernel = FILETIME::default();
    let mut user = FILETIME::default();
    unsafe {
        if GetProcessTimes(
            GetCurrentProcess(),
            &mut create,
            &mut exit,
            &mut kernel,
            &mut user,
        )
        .is_ok()
        {
            filetime_to_u64(kernel) + filetime_to_u64(user)
        } else {
            0
        }
    }
}

fn read_process_memory_bytes() -> (usize, usize) {
    let mut pmc = PROCESS_MEMORY_COUNTERS_EX::default();
    pmc.cb = std::mem::size_of::<PROCESS_MEMORY_COUNTERS_EX>() as u32;
    unsafe {
        if GetProcessMemoryInfo(
            GetCurrentProcess(),
            (&mut pmc as *mut PROCESS_MEMORY_COUNTERS_EX).cast(),
            pmc.cb,
        )
        .is_ok()
        {
            (pmc.WorkingSetSize, pmc.PrivateUsage)
        } else {
            (0, 0)
        }
    }
}

/// Gently trims unused resident pages when hiding the overlay to idle in the system tray.
/// Does not modify committed private bytes; D3D/Shell pages fault back in milliseconds on wake.
pub fn trim_working_set() {
    unsafe {
        let _ = SetProcessWorkingSetSize(GetCurrentProcess(), usize::MAX, usize::MAX);
    }
}

/// Extended breakdown metrics reported by `--perf-smoke` alongside core fields.
#[derive(Debug, Clone, Copy, Default)]
pub struct SmokeBreakdown {
    pub active_working_set_mb: f32,
    pub idle_trimmed_working_set_mb: f32,
    pub startup_warmup_ms: f32,
    pub warm_wake_ms: f32,
    pub indexer_startup_ms: f32,
}

/// Minimal dependency-free JSON serializer for `--perf-smoke` reports.
pub fn snapshot_to_json(snap: &PerfSnapshot, exe_bytes: u64, indexed_items: usize, settled_cpu_pct: f32) -> String {
    snapshot_to_json_extended(snap, exe_bytes, indexed_items, settled_cpu_pct, &SmokeBreakdown::default())
}

/// Extended JSON serializer including active vs idle-trimmed WS and cold/warm wake breakdown.
pub fn snapshot_to_json_extended(
    snap: &PerfSnapshot,
    exe_bytes: u64,
    indexed_items: usize,
    settled_cpu_pct: f32,
    extra: &SmokeBreakdown,
) -> String {
    let mut s = String::with_capacity(640);
    let _ = writeln!(s, "{{");
    let _ = writeln!(s, "  \"exe_bytes\": {exe_bytes},");
    let _ = writeln!(s, "  \"indexed_items\": {indexed_items},");
    let _ = writeln!(s, "  \"target_hz\": {:.1},", snap.target_hz);
    let _ = writeln!(s, "  \"fps\": {:.2},", snap.fps);
    let _ = writeln!(s, "  \"avg_frame_ms\": {:.3},", snap.avg_frame_ms);
    let _ = writeln!(s, "  \"p50_ms\": {:.3},", snap.p50_ms);
    let _ = writeln!(s, "  \"p95_ms\": {:.3},", snap.p95_ms);
    let _ = writeln!(s, "  \"p99_ms\": {:.3},", snap.p99_ms);
    let _ = writeln!(s, "  \"max_frame_ms\": {:.3},", snap.max_frame_ms);
    let _ = writeln!(s, "  \"jank_frames\": {},", snap.jank_frames);
    let _ = writeln!(s, "  \"total_frames\": {},", snap.total_frames);
    let _ = writeln!(s, "  \"startup_warmup_ms\": {:.3},", extra.startup_warmup_ms);
    let _ = writeln!(s, "  \"wake_to_frame_ms\": {:.3},", snap.wake_to_frame_ms);
    let _ = writeln!(s, "  \"warm_wake_ms\": {:.3},", extra.warm_wake_ms);
    let _ = writeln!(s, "  \"indexer_startup_ms\": {:.1},", extra.indexer_startup_ms);
    let _ = writeln!(s, "  \"query_us\": {:.1},", snap.query_us);
    let _ = writeln!(s, "  \"working_set_mb\": {:.2},", snap.working_set_mb);
    let _ = writeln!(s, "  \"active_working_set_mb\": {:.2},", extra.active_working_set_mb);
    let _ = writeln!(s, "  \"idle_trimmed_working_set_mb\": {:.2},", extra.idle_trimmed_working_set_mb);
    let _ = writeln!(s, "  \"private_mb\": {:.2},", snap.private_mb);
    let _ = writeln!(s, "  \"idle_cpu_percent\": {:.4}", settled_cpu_pct);
    let _ = write!(s, "}}");
    s
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn frame_tracker_percentiles_and_jank() {
        let mut ft = FrameTracker::new(120.0);
        for _ in 0..100 {
            ft.record_frame_ms(8.0);
        }
        ft.record_frame_ms(14.0); // > 8.33 * 1.25 = 10.41 -> jank
        let snap = ft.snapshot(&ProcessMetrics::default());
        assert_eq!(snap.jank_frames, 1);
        assert!(snap.p50_ms <= 8.1);
        assert!(snap.max_frame_ms >= 13.9);
        assert!(snap.fps > 115.0);
    }

    #[test]
    fn process_sampler_reports_memory() {
        let mut s = ProcessSampler::new();
        let m = s.sample();
        assert!(m.working_set_mb > 0.1);
    }
}
