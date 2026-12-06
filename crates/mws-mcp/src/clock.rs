//! The clock the server reads for every call.

use std::time::Instant;

/// Where `now_ms` comes from. The engine wants milliseconds on the host's
/// monotonic or ledger clock; hosts and tests inject their own.
///
/// Any `Fn() -> u64 + Send + Sync + 'static` is a clock.
pub trait Clock: Send + Sync + 'static {
    /// Milliseconds now.
    fn now_ms(&self) -> u64;
}

impl<F> Clock for F
where
    F: Fn() -> u64 + Send + Sync + 'static,
{
    fn now_ms(&self) -> u64 {
        self()
    }
}

/// Milliseconds since this clock was made, from the OS monotonic clock.
#[derive(Debug, Clone, Copy)]
pub struct MonotonicClock {
    start: Instant,
}

impl MonotonicClock {
    /// A clock that starts at zero now.
    #[must_use]
    pub fn new() -> Self {
        Self {
            start: Instant::now(),
        }
    }
}

impl Default for MonotonicClock {
    fn default() -> Self {
        Self::new()
    }
}

impl Clock for MonotonicClock {
    fn now_ms(&self) -> u64 {
        u64::try_from(self.start.elapsed().as_millis()).unwrap_or(u64::MAX)
    }
}
