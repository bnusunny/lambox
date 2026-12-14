//! Transfer progress on stderr: a live line on a terminal, and one summary line at the end.

use std::io::{IsTerminal, Write};
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::time::{Duration, Instant};

#[derive(Clone)]
pub struct Progress {
    bytes: Arc<AtomicU64>,
    done: Arc<AtomicBool>,
    started: Instant,
    label: String,
}

pub fn human(bytes: u64) -> String {
    const UNITS: [&str; 4] = ["B", "KiB", "MiB", "GiB"];
    let mut value = bytes as f64;
    let mut unit = 0;
    while value >= 1024.0 && unit < UNITS.len() - 1 {
        value /= 1024.0;
        unit += 1;
    }
    if unit == 0 {
        format!("{bytes} B")
    } else {
        format!("{value:.1} {}", UNITS[unit])
    }
}

impl Progress {
    /// Start counting. On a terminal, a line is redrawn every half second.
    pub fn start(label: impl Into<String>) -> Self {
        let p = Self {
            bytes: Arc::new(AtomicU64::new(0)),
            done: Arc::new(AtomicBool::new(false)),
            started: Instant::now(),
            label: label.into(),
        };
        if std::io::stderr().is_terminal() {
            let ticker = p.clone();
            tokio::spawn(async move {
                while !ticker.done.load(Ordering::Relaxed) {
                    tokio::time::sleep(Duration::from_millis(500)).await;
                    if ticker.done.load(Ordering::Relaxed) {
                        break;
                    }
                    let mut err = std::io::stderr();
                    let _ = write!(err, "\r\x1b[K{}", ticker.line());
                    let _ = err.flush();
                }
            });
        }
        p
    }

    pub fn add(&self, n: u64) {
        self.bytes.fetch_add(n, Ordering::Relaxed);
    }

    fn line(&self) -> String {
        let bytes = self.bytes.load(Ordering::Relaxed);
        let secs = self.started.elapsed().as_secs_f64().max(0.001);
        format!(
            "{}: {} in {secs:.1} s ({}/s)",
            self.label,
            human(bytes),
            human((bytes as f64 / secs) as u64)
        )
    }

    /// Stop the live line and print the summary. Returns the bytes counted and the seconds
    /// since the start.
    pub fn finish(&self) -> (u64, f64) {
        self.done.store(true, Ordering::Relaxed);
        let mut err = std::io::stderr();
        if err.is_terminal() {
            let _ = write!(err, "\r\x1b[K");
        }
        let _ = writeln!(err, "{}", self.line());
        (
            self.bytes.load(Ordering::Relaxed),
            self.started.elapsed().as_secs_f64(),
        )
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn sizes_read_naturally() {
        assert_eq!(human(512), "512 B");
        assert_eq!(human(2048), "2.0 KiB");
        assert_eq!(human(5 * 1024 * 1024 + 512 * 1024), "5.5 MiB");
    }
}
