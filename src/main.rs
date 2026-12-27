#![windows_subsystem = "windows"]

fn main() {
    let args: Vec<String> = std::env::args().collect();
    if args.iter().any(|a| a == "--perf-smoke") {
        let out_path = args
            .windows(2)
            .find(|w| w[0] == "--out")
            .map(|w| w[1].clone())
            .unwrap_or_else(|| "perf/latest.json".to_string());
        luma::app::run_perf_smoke(&out_path);
        return;
    }

    let show_perf_hud = args.iter().any(|a| a == "--perf-hud");
    luma::app::run_interactive(show_perf_hud);
}
