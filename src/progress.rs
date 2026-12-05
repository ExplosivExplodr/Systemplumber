//! Progress reporting for long operations.
//!
//! Hand-rolled rather than a dependency: the display is two shapes (a
//! bracketed bar and a counter) and pulling in a terminal-graphics crate
//! for that would add more surface than it removes.
//!
//! Everything degrades: when stdout is not a TTY (a log file, a test, a
//! pipe) the bars are replaced by one line per completed item. Colour and
//! cursor movement in a log file are noise.

use std::io::{IsTerminal, Write};
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::Arc;
use std::time::{Duration, Instant};

/// Whether pretty output is appropriate for the current stdout.
pub fn is_tty() -> bool {
    // `IsTerminal` is std's portable answer and needs no FFI.
    std::io::stdout().is_terminal()
}

/// A shared progress counter for a set of parallel jobs.
///
/// Threads call [`Progress::advance`] when an item completes; the bar is
/// redrawn at most every `refresh`, so a fast mirror does not spend its
/// time repainting.
pub struct Progress {
    label: String,
    total: usize,
    done: AtomicUsize,
    started: Instant,
    last_draw: std::sync::Mutex<Instant>,
    pretty: bool,
    /// Bytes downloaded so far, for the throughput readout.
    bytes: AtomicUsize,
}

impl Progress {
    pub fn new(label: impl Into<String>, total: usize) -> Arc<Self> {
        let pretty = is_tty();

        let progress = Arc::new(Self {
            label: label.into(),
            total,
            done: AtomicUsize::new(0),
            started: Instant::now(),
            last_draw: std::sync::Mutex::new(Instant::now() - Duration::from_secs(1)),
            pretty,
            bytes: AtomicUsize::new(0),
        });

        if pretty {
            progress.draw();
        }

        progress
    }

    /// Record one finished item of `bytes` bytes.
    pub fn advance(&self, bytes: usize) {
        self.done.fetch_add(1, Ordering::Relaxed);
        self.bytes.fetch_add(bytes, Ordering::Relaxed);

        if self.pretty {
            self.draw();
        }
    }

    /// Print a durable line under the bar (`pretty` mode) or on its own
    /// (plain mode). Used for failures, which must not scroll away.
    pub fn note(&self, message: &str) {
        if self.pretty {
            eprint!("\r\x1b[2K{message}\n");
            self.draw();
        } else {
            eprintln!("{message}");
        }
    }

    fn draw(&self) {
        let now = Instant::now();

        if let Ok(mut last) = self.last_draw.lock() {
            if now.duration_since(*last) < Duration::from_millis(80)
                && self.done.load(Ordering::Relaxed) != self.total
            {
                return;
            }

            *last = now;
        }

        let done = self.done.load(Ordering::Relaxed);
        let bytes = self.bytes.load(Ordering::Relaxed);
        let elapsed = self.started.elapsed().as_secs_f64().max(0.001);

        let rate = bytes as f64 / elapsed / 1024.0 / 1024.0;

        let width = 28;
        let filled = if self.total == 0 {
            width
        } else {
            (done * width) / self.total
        };

        let bar = format!(
            "{}{}",
            "=".repeat(filled.min(width)),
            " ".repeat(width.saturating_sub(filled))
        );

        print!(
            "\r  {label:<10} [{bar}] {done}/{total}  {bytes:>7} KiB  {rate:>6.1} MiB/s\x1b[K",
            label = self.label,
            total = self.total,
            bytes = bytes / 1024,
        );

        let _ = std::io::stdout().flush();
    }

    /// Finish the line so the next output starts cleanly.
    pub fn finish(&self) {
        if self.pretty {
            self.draw();
            println!();
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// In a test run stdout is not a TTY, so the pretty path must be
    /// skipped rather than emitting escape codes into the log.
    #[test]
    fn tests_do_not_get_terminal_escapes() {
        let progress = Progress::new("test", 2);

        assert!(!progress.pretty, "tests must not draw a live bar");

        progress.advance(1024);
        progress.advance(1024);
        progress.finish();

        assert_eq!(progress.done.load(Ordering::Relaxed), 2);
        assert_eq!(progress.bytes.load(Ordering::Relaxed), 2048);
    }

    #[test]
    fn counters_are_shared_across_threads() {
        let progress = Progress::new("test", 8);

        let mut handles = Vec::new();

        for _ in 0..8 {
            let progress = Arc::clone(&progress);

            handles.push(std::thread::spawn(move || progress.advance(100)));
        }

        for handle in handles {
            handle.join().unwrap();
        }

        assert_eq!(progress.done.load(Ordering::Relaxed), 8);
        assert_eq!(progress.bytes.load(Ordering::Relaxed), 800);
    }
}
