//! Tiny `log!` macro that wraps eprintln with an HH:MM:SS.mmm timestamp
//! and the calling subsystem tag. Goal: when the user reports "it
//! froze," the terminal scroll shows EXACTLY where + when.
//!
//! Usage:
//!     log!("library", "list_items: starting");
//!     log!("library:enrich", "TMDb details fetch begin tmdb_id={}", id);
//!
//! Output looks like:
//!     [20:30:14.123 fvp:library] list_items: starting
//!
//! The macro is `vis pub` so subsystems just `use crate::log;`.
//!
//! In addition to emitting to stderr the macro also pushes each line
//! into a 500-line ring buffer (`LOG_RING`). The
//! `get_recent_log_lines` Tauri command reads from it so the in-app
//! Error Report dialog can attach recent context to the report stub.

use std::sync::Mutex;

const RING_CAP: usize = 500;

static LOG_RING: Mutex<Vec<String>> = Mutex::new(Vec::new());

/// Push one rendered log line into the ring buffer. Called by the
/// `log!` macro; you generally won't call this directly.
pub fn push_log_line(line: String) {
    // Optional tee to a file: set FVP_LOG_FILE=<path> before launching.
    // Lets logs be captured when there's no console (shortcut launches).
    static LOG_FILE: std::sync::OnceLock<Option<Mutex<std::fs::File>>> =
        std::sync::OnceLock::new();
    let file = LOG_FILE.get_or_init(|| {
        std::env::var_os("FVP_LOG_FILE").and_then(|p| {
            std::fs::OpenOptions::new()
                .create(true)
                .append(true)
                .open(p)
                .ok()
                .map(Mutex::new)
        })
    });
    if let Some(f) = file {
        if let Ok(mut f) = f.lock() {
            use std::io::Write;
            let _ = writeln!(f, "{line}");
        }
    }
    if let Ok(mut guard) = LOG_RING.lock() {
        if guard.len() >= RING_CAP {
            let drop = guard.len() - RING_CAP + 1;
            guard.drain(0..drop);
        }
        guard.push(line);
    }
}

/// Return up to `n` of the most recent log lines, oldest first.
pub fn recent_log_lines(n: usize) -> Vec<String> {
    let guard = match LOG_RING.lock() {
        Ok(g) => g,
        Err(_) => return Vec::new(),
    };
    let start = guard.len().saturating_sub(n);
    guard[start..].to_vec()
}

/// Hand a line to the dedicated stderr writer thread.
///
/// Writing to an attached Windows console BLOCKS while that console is
/// in QuickEdit "Select" mode (one stray click in the debug window).
/// When `log!` wrote stderr inline, that froze every logging thread —
/// including the main/UI thread — and the whole app hung until the
/// user pressed Esc in the console. Now only this writer thread can
/// block; the bounded queue drops lines (never blocks callers) if the
/// console stays stuck. The file tee + ring buffer are unaffected.
pub fn write_console(line: String) {
    use std::sync::mpsc::{sync_channel, SyncSender};
    use std::sync::OnceLock;
    static TX: OnceLock<SyncSender<String>> = OnceLock::new();
    let tx = TX.get_or_init(|| {
        let (tx, rx) = sync_channel::<String>(2000);
        let _ = std::thread::Builder::new()
            .name("log:console".into())
            .spawn(move || {
                use std::io::Write;
                for l in rx {
                    let _ = writeln!(std::io::stderr(), "{l}");
                }
            });
        tx
    });
    let _ = tx.try_send(line);
}

#[macro_export]
macro_rules! log {
    ($tag:literal, $($arg:tt)*) => {{
        let now = chrono::Local::now();
        let line = format!("[{} fvp:{}] {}", now.format("%H:%M:%S%.3f"), $tag, format!($($arg)*));
        $crate::logging::write_console(line.clone());
        $crate::logging::push_log_line(line);
    }};
}
