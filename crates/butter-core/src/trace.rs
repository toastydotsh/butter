//! Timings for finding out where a command's time goes.
//!
//! With `BUTTER_TRACE` set, each traced step prints how long it took to
//! standard error when it ends, with the time since the process's first
//! traced step:
//!
//! ```text
//! butter trace   2.113s  +1.902s  fetch: read pack
//! ```

use std::sync::OnceLock;
use std::time::Instant;

fn start() -> Option<Instant> {
    static START: OnceLock<Option<Instant>> = OnceLock::new();
    *START.get_or_init(|| std::env::var_os("BUTTER_TRACE").map(|_| Instant::now()))
}

/// A step being timed. It reports when dropped.
pub struct Span {
    name: &'static str,
    began: Option<Instant>,
}

/// Starts timing a step, if tracing is on.
pub fn span(name: &'static str) -> Span {
    Span {
        name,
        began: start().map(|_| Instant::now()),
    }
}

/// Prints what a host said about its own timing for a request, if tracing
/// is on.
pub fn note(what: &str, said: &str) {
    if let Some(start) = start() {
        eprintln!(
            "butter trace {:>8.3}s  host, {what}: {said}",
            start.elapsed().as_secs_f64()
        );
    }
}

impl Drop for Span {
    fn drop(&mut self) {
        if let (Some(began), Some(start)) = (self.began, start()) {
            eprintln!(
                "butter trace {:>8.3}s  +{:.3}s  {}",
                start.elapsed().as_secs_f64(),
                began.elapsed().as_secs_f64(),
                self.name
            );
        }
    }
}
