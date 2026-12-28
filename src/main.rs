#![windows_subsystem = "windows"]

use windows::Win32::UI::Shell::SetCurrentProcessExplicitAppUserModelID;
use windows::core::w;

fn main() {
    unsafe {
        let _ = SetCurrentProcessExplicitAppUserModelID(w!("Guz.Launcher"));
    }

    let args: Vec<String> = std::env::args().collect();
    if args.iter().any(|a| a == "--perf-smoke") {
        let out_path = args
            .windows(2)
            .find(|w| w[0] == "--out")
            .map(|w| w[1].clone())
            .unwrap_or_else(|| "perf/latest.json".to_string());
        guz::app::run_perf_smoke(&out_path);
        return;
    }

    let show_perf_hud = args.iter().any(|a| a == "--perf-hud");
    guz::app::run_interactive(show_perf_hud);
}
