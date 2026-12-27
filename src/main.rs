#![windows_subsystem = "windows"]

use luma::perf::{FrameTracker, ProcessSampler, snapshot_to_json};

fn main() {
    let args: Vec<String> = std::env::args().collect();
    if args.iter().any(|a| a == "--perf-smoke") {
        let out_path = args
            .windows(2)
            .find(|w| w[0] == "--out")
            .map(|w| w[1].clone())
            .unwrap_or_else(|| "perf/latest.json".to_string());

        let mut sampler = ProcessSampler::new();
        let mut tracker = FrameTracker::new(120.0);
        tracker.mark_wake_start();
        tracker.mark_frame_presented();

        let exe_bytes = std::env::current_exe()
            .and_then(|p| std::fs::metadata(p))
            .map(|m| m.len())
            .unwrap_or(0);

        let metrics = sampler.sample();
        let snap = tracker.snapshot(&metrics);
        let json = snapshot_to_json(&snap, exe_bytes, 0, metrics.cpu_percent);
        if let Some(parent) = std::path::Path::new(&out_path).parent() {
            let _ = std::fs::create_dir_all(parent);
        }
        let _ = std::fs::write(out_path, json);
    }
}
