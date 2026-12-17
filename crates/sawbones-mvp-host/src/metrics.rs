//! Poll timing and the periodic `ev=metrics` log lines (telemetry brief, item 7).
//!
//! Each instrument keeps a [`PollTiming`]: how many polls, how many failed, the
//! slowest, and four fixed buckets. It is a handful of integers, so memory is
//! bounded however long the daemon runs. The host feeds it from its injected
//! clock, so a test drives it with a `ManualClock`. [`MetricsSchedule`] says
//! when the lines are due (once 60 s after start, then every 10 minutes), and
//! [`metrics_line`] and [`sawd_line`] make them. All of it is pure: the daemon
//! only writes the strings to stderr (through `sawbones-telemetry`).

use sawbones_driver_host::StatsSnapshot;
use sawbones_reading::UtcNanos;

use sawbones_telemetry::{Event, Level};

/// A poll under this many milliseconds goes in the first bucket.
pub const BUCKET_FAST_MS: u64 = 10;
/// A poll under this many milliseconds (and not faster) goes in the second.
pub const BUCKET_MID_MS: u64 = 100;
/// A poll under this many milliseconds (and not faster) goes in the third;
/// anything at or over it is slow.
pub const BUCKET_SLOW_MS: u64 = 1000;
/// Delay of the first metrics lines after the host starts, in nanoseconds.
pub const FIRST_AFTER_NS: i64 = 60_000_000_000;
/// Gap between metrics lines after the first, in nanoseconds.
pub const EVERY_NS: i64 = 600_000_000_000;

/// How one instrument's polls have gone since the daemon started.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct PollTiming {
    /// Polls made.
    pub count: u64,
    /// Of those, polls that returned an error.
    pub errors: u64,
    /// The slowest poll, in milliseconds.
    pub max_ms: u64,
    /// Polls under 10 ms.
    pub b10: u64,
    /// Polls from 10 ms up to under 100 ms.
    pub b100: u64,
    /// Polls from 100 ms up to under 1000 ms.
    pub b1000: u64,
    /// Polls of 1000 ms or more.
    pub bslow: u64,
}

impl PollTiming {
    /// Notes one poll that took `ms` milliseconds and did or did not fail.
    pub fn record(&mut self, ms: u64, failed: bool) {
        self.count = self.count.saturating_add(1);
        if failed {
            self.errors = self.errors.saturating_add(1);
        }
        self.max_ms = self.max_ms.max(ms);
        let bucket = if ms < BUCKET_FAST_MS {
            &mut self.b10
        } else if ms < BUCKET_MID_MS {
            &mut self.b100
        } else if ms < BUCKET_SLOW_MS {
            &mut self.b1000
        } else {
            &mut self.bslow
        };
        *bucket = bucket.saturating_add(1);
    }

    /// Notes one poll from the clock reads either side of it. A clock that
    /// stepped back counts as 0 ms.
    pub fn record_span(&mut self, start: UtcNanos, end: UtcNanos, failed: bool) {
        let ns = end.nanos_since(start).max(0);
        self.record(u64::try_from(ns / 1_000_000).unwrap_or(0), failed);
    }
}

/// The `timing:` line of `sawd diag` (without its indent).
#[must_use]
pub fn timing_text(t: &PollTiming) -> String {
    format!(
        "timing: polls={} errors={} max_ms={} <10ms={} <100ms={} <1000ms={} slow={}",
        t.count, t.errors, t.max_ms, t.b10, t.b100, t.b1000, t.bslow
    )
}

/// When the metrics lines are due, on the host clock.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct MetricsSchedule {
    started: UtcNanos,
    next: UtcNanos,
}

impl MetricsSchedule {
    /// A schedule for a host that started at `started`.
    #[must_use]
    pub fn new(started: UtcNanos) -> Self {
        Self {
            started,
            next: started.saturating_add_nanos(FIRST_AFTER_NS),
        }
    }

    /// Whether the lines are due at `now`; when they are, the next time is set
    /// 10 minutes on. A clock that stepped back far enough that the next time
    /// is more than 10 minutes away pulls it in, so the lines do not stop.
    pub fn due(&mut self, now: UtcNanos) -> bool {
        if self.next.nanos_since(now) > EVERY_NS {
            self.next = now.saturating_add_nanos(EVERY_NS);
        }
        if now.nanos_since(self.next) >= 0 {
            self.next = now.saturating_add_nanos(EVERY_NS);
            return true;
        }
        false
    }

    /// Whole seconds since the host started (0 if the clock went back).
    #[must_use]
    pub fn uptime_s(&self, now: UtcNanos) -> u64 {
        u64::try_from(now.nanos_since(self.started).max(0) / 1_000_000_000).unwrap_or(0)
    }
}

/// The `ev=metrics` line for one instrument. The driver counters are there
/// only when it has a driver (`driver` is `Some`).
#[must_use]
pub fn metrics_line(inst: &str, t: &PollTiming, driver: Option<&StatsSnapshot>) -> String {
    let n = |v: u64| v.to_string();
    let mut fields: Vec<(&'static str, String)> = vec![
        ("inst", inst.to_owned()),
        ("polls", n(t.count)),
        ("errors", n(t.errors)),
        ("poll_max_ms", n(t.max_ms)),
        ("b10", n(t.b10)),
        ("b100", n(t.b100)),
        ("b1000", n(t.b1000)),
        ("bslow", n(t.bslow)),
    ];
    if let Some(s) = driver {
        fields.extend([
            ("starts", n(s.starts)),
            ("restarts", n(s.restarts)),
            ("crashes", n(s.crashes)),
            ("refused_writes", n(s.refused_writes)),
            ("dropped_observations", n(s.dropped_observations)),
            ("log_lines_dropped", n(s.log_lines_dropped)),
        ]);
    }
    let mut event = Event::new(Level::Info, "sawd", "metrics");
    for (key, value) in &fields {
        event = event.field(*key, value.as_str());
    }
    event.line()
}

/// The `ev=metrics.sawd` line: the daemon's own uptime and instrument count.
#[must_use]
pub fn sawd_line(uptime_s: u64, instruments: usize) -> String {
    Event::new(Level::Info, "sawd", "metrics.sawd")
        .field("uptime_s", uptime_s)
        .field("instruments", instruments)
        .line()
}

#[cfg(test)]
mod tests {
    use super::*;

    const S: i64 = 1_000_000_000;

    fn at(secs: i64) -> UtcNanos {
        UtcNanos::from_unix_nanos(1_800_000_000 * S + secs * S)
    }

    #[test]
    fn buckets_split_at_10_100_and_1000_ms() {
        let mut t = PollTiming::default();
        for ms in [0, 9, 10, 99, 100, 999, 1000, 5000] {
            t.record(ms, false);
        }
        assert_eq!((t.b10, t.b100, t.b1000, t.bslow), (2, 2, 2, 2));
        assert_eq!((t.count, t.errors, t.max_ms), (8, 0, 5000));
    }

    #[test]
    fn errors_are_counted_and_max_only_goes_up() {
        let mut t = PollTiming::default();
        t.record(40, true);
        t.record(7, false);
        t.record(41, true);
        assert_eq!((t.count, t.errors, t.max_ms), (3, 2, 41));
    }

    #[test]
    fn counters_saturate() {
        let mut t = PollTiming {
            count: u64::MAX,
            b10: u64::MAX,
            ..PollTiming::default()
        };
        t.record(1, true);
        assert_eq!((t.count, t.b10), (u64::MAX, u64::MAX));
    }

    #[test]
    fn a_span_is_whole_milliseconds_and_a_clock_step_back_is_zero() {
        let mut t = PollTiming::default();
        t.record_span(at(0), at(0).saturating_add_nanos(12_900_000), false);
        t.record_span(at(5), at(4), false);
        assert_eq!((t.b10, t.b100, t.max_ms), (1, 1, 12));
    }

    #[test]
    fn the_diag_timing_text_names_every_figure() {
        let mut t = PollTiming::default();
        t.record(250, true);
        assert_eq!(
            timing_text(&t),
            "timing: polls=1 errors=1 max_ms=250 <10ms=0 <100ms=0 <1000ms=1 slow=0"
        );
    }

    #[test]
    fn the_lines_come_once_at_60_s_then_every_10_minutes() {
        let mut s = MetricsSchedule::new(at(0));
        let mut fired = Vec::new();
        for sec in 0..=1900 {
            if s.due(at(sec)) {
                fired.push(sec);
            }
        }
        assert_eq!(fired, vec![60, 660, 1260, 1860]);
    }

    #[test]
    fn a_late_look_fires_once_and_resets_the_gap() {
        let mut s = MetricsSchedule::new(at(0));
        assert!(!s.due(at(59)));
        assert!(s.due(at(5000)));
        assert!(!s.due(at(5599)));
        assert!(s.due(at(5600)));
    }

    #[test]
    fn a_clock_that_went_back_does_not_stop_the_lines() {
        let mut s = MetricsSchedule::new(at(0));
        assert!(s.due(at(60)));
        // Next was 660; the clock jumps back a day.
        assert!(!s.due(at(60 - 86_400)));
        assert!(s.due(at(60 - 86_400 + 600)));
        assert_eq!(s.uptime_s(at(-5)), 0);
        assert_eq!(s.uptime_s(at(125)), 125);
    }

    #[test]
    fn an_instrument_line_with_a_driver_carries_its_counters() {
        let mut t = PollTiming::default();
        t.record(3, false);
        t.record(2500, true);
        let stats = StatsSnapshot {
            starts: 3,
            restarts: 2,
            crashes: 1,
            refused_writes: 4,
            dropped_observations: 5,
            log_lines_dropped: 6,
            ..StatsSnapshot::default()
        };
        assert_eq!(
            metrics_line("meter-1", &t, Some(&stats)),
            "saw1 lvl=info comp=sawd ev=metrics inst=meter-1 polls=2 errors=1 poll_max_ms=2500 b10=1 b100=0 b1000=0 bslow=1 starts=3 restarts=2 crashes=1 refused_writes=4 dropped_observations=5 log_lines_dropped=6"
        );
    }

    #[test]
    fn an_instrument_line_without_a_driver_has_no_driver_counters() {
        let line = metrics_line("in-proc", &PollTiming::default(), None);
        assert_eq!(
            line,
            "saw1 lvl=info comp=sawd ev=metrics inst=in-proc polls=0 errors=0 poll_max_ms=0 b10=0 b100=0 b1000=0 bslow=0"
        );
    }

    #[test]
    fn an_odd_instrument_id_is_quoted_not_trusted() {
        let line = metrics_line("a b\nc", &PollTiming::default(), None);
        assert!(line.contains("inst=\"a b?c\" "));
        assert_eq!(line.lines().count(), 1);
    }

    #[test]
    fn the_daemon_line_has_uptime_and_count() {
        assert_eq!(
            sawd_line(660, 3),
            "saw1 lvl=info comp=sawd ev=metrics.sawd uptime_s=660 instruments=3"
        );
    }
}
