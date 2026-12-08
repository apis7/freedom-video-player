// Prevents additional console window on Windows in release; ignored in debug.
#![cfg_attr(not(debug_assertions), windows_subsystem = "windows")]

fn main() {
    // Background waveform worker (spawned by the app itself, low priority):
    // never starts the UI.
    let args: Vec<String> = std::env::args().collect();
    if args.get(1).map(String::as_str) == Some(fvp_lib::PEAKS_WORKER_FLAG) {
        std::process::exit(fvp_lib::peaks_worker_main(&args[2..]));
    }
    fvp_lib::run()
}
