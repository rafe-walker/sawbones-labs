//! `sawd diag`: the plain-text dump the running daemon gives its own user.
//!
//! The daemon builds a [`Diag`] from what it already holds (no new state is
//! kept for it) and [`render`] turns it into text. The text carries versions,
//! counts, states and the host-written reasons, plus two kinds of outside text,
//! each made printable ASCII and bounded: an instrument's last error detail and
//! the last lines of its driver's stderr. It never carries keys, signatures,
//! tokens, configuration secrets, MCP payloads or reading values.

use std::fmt::Write as _;

use sawbones_driver_host::StatsSnapshot;

use crate::config_sig::ConfigSigned;
use crate::host::SinkStatus;
use crate::store::StoreStats;

/// The most driver stderr lines shown per instrument.
pub const MAX_LOG_LINES: usize = 20;
/// The most bytes of one outside-text value.
pub const MAX_VALUE_BYTES: usize = 160;

/// What a driver program's reader can say about its process, read-only.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct DriverDiag {
    /// Where the driver is in its life, in a closed word.
    pub run: &'static str,
    /// The running process id, if there is one.
    pub pid: Option<u32>,
    /// The counters that outlive any one process.
    pub stats: StatsSnapshot,
    /// The driver's stderr and log lines, oldest first (outside text).
    pub log: Vec<String>,
}

/// One instrument.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct InstrumentDiag {
    /// Its id.
    pub id: String,
    /// The driver the configuration names (name and version); `None` for a
    /// reader that runs inside the daemon.
    pub driver: Option<String>,
    /// Open, starting, withheld with its reason, or detached.
    pub state: String,
    /// The kind of the last error and its detail (outside text), if the last
    /// call failed.
    pub last_error: Option<(String, String)>,
    /// What the driver program says, if it is one with a reader open.
    pub process: Option<DriverDiag>,
    /// How its polls have gone since the daemon started.
    pub timing: crate::metrics::PollTiming,
}

/// Everything `sawd diag` prints.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Diag {
    /// The daemon's version.
    pub version: String,
    /// Seconds since the unit thread started.
    pub uptime_s: u64,
    /// The running configuration's serial.
    pub config_serial: u64,
    /// Whether the configuration is signed (see [`signed_word`]).
    pub config: String,
    /// The engine journal's orient line, when there is one.
    pub journal: Option<String>,
    /// The reading store's counters, when there is a store.
    pub store: Option<StoreStats>,
    /// The export outbox's counters, when there is one.
    pub outbox: Option<SinkStatus>,
    /// Every instrument, in the configuration's order.
    pub instruments: Vec<InstrumentDiag>,
}

/// `signed`, or `unsigned` with the closed reason. The signer's key is not
/// shown.
#[must_use]
pub fn signed_word(signed: &ConfigSigned) -> String {
    match signed {
        ConfigSigned::Signed { .. } => "signed".to_owned(),
        ConfigSigned::Unsigned { reason } => format!("unsigned ({reason:?})"),
    }
}

/// Outside text as one printable ASCII value: 0x20 to 0x7E kept, every other
/// character becomes `?`, cut to [`MAX_VALUE_BYTES`].
#[must_use]
pub fn clean(text: &str) -> String {
    text.chars()
        .map(|c| if (' '..='~').contains(&c) { c } else { '?' })
        .take(MAX_VALUE_BYTES)
        .collect()
}

/// The text `sawd diag` prints. Pure: the same [`Diag`] gives the same text.
#[must_use]
pub fn render(d: &Diag) -> String {
    let mut out = String::new();
    let _ = writeln!(out, "sawd {}", clean(&d.version));
    let _ = writeln!(out, "uptime: {}s", d.uptime_s);
    let _ = writeln!(out, "config serial: {}", d.config_serial);
    let _ = writeln!(out, "config: {}", clean(&d.config));
    match &d.journal {
        Some(line) => {
            let _ = writeln!(out, "{}", clean(line));
        }
        None => out.push_str("engine journal: none\n"),
    }
    match &d.store {
        Some(s) => {
            let _ = writeln!(
                out,
                "reading store: appended {}, recovered {}, segments {}, bytes {}, rolled {}, write failures {}, sync failures {}, refused appends {}, torn tails {}, damaged bytes {}",
                s.appended,
                s.recovered,
                s.segments,
                s.bytes,
                s.rolled_segments,
                s.write_failures,
                s.sync_failures,
                s.refused_appends,
                s.torn_tails,
                s.damaged_bytes
            );
        }
        None => out.push_str("reading store: none\n"),
    }
    match &d.outbox {
        Some(o) => {
            let seq = o
                .last_seq
                .map_or_else(|| "none".to_owned(), |n| n.to_string());
            let _ = writeln!(
                out,
                "outbox: {}, written {}, last seq {}, skipped {}, held {}, failures {}",
                if o.open { "open" } else { "closed" },
                o.written,
                seq,
                o.skipped,
                o.held,
                o.failures
            );
        }
        None => out.push_str("outbox: none\n"),
    }
    let _ = writeln!(out, "instruments: {}", d.instruments.len());
    for i in &d.instruments {
        render_instrument(&mut out, i);
    }
    out
}

fn render_instrument(out: &mut String, i: &InstrumentDiag) {
    let _ = writeln!(out, "instrument {}", clean(&i.id));
    let _ = writeln!(
        out,
        "  driver: {}",
        i.driver
            .as_deref()
            .map_or_else(|| "in process".to_owned(), clean)
    );
    let _ = writeln!(out, "  state: {}", clean(&i.state));
    match &i.last_error {
        Some((kind, detail)) if detail.is_empty() => {
            let _ = writeln!(out, "  last error: {}", clean(kind));
        }
        Some((kind, detail)) => {
            let _ = writeln!(out, "  last error: {}: {}", clean(kind), clean(detail));
        }
        None => out.push_str("  last error: none\n"),
    }
    let _ = writeln!(out, "  {}", crate::metrics::timing_text(&i.timing));
    let Some(p) = &i.process else {
        out.push_str("  driver process: none\n");
        return;
    };
    let pid = p.pid.map_or_else(|| "none".to_owned(), |n| n.to_string());
    let _ = writeln!(out, "  driver process: {}, pid {pid}", p.run);
    let s = &p.stats;
    let _ = writeln!(
        out,
        "  counters: starts={} restarts={} crashes={} refused_writes={} protocol_faults={} link_errors={} log_lines={} dropped_rate_limited={} dropped_queue_full={} dropped_link_data={} dropped_observations={}",
        s.starts,
        s.restarts,
        s.crashes,
        s.refused_writes,
        s.protocol_faults,
        s.link_errors,
        s.log_lines,
        s.dropped_rate_limited,
        s.dropped_queue_full,
        s.dropped_link_data,
        s.dropped_observations
    );
    let skip = p.log.len().saturating_sub(MAX_LOG_LINES);
    let shown = &p.log[skip..];
    let _ = writeln!(
        out,
        "  driver stderr (last {} of {}):",
        shown.len(),
        p.log.len()
    );
    for line in shown {
        let _ = writeln!(out, "    | {}", clean(line));
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::config_sig::UnsignedReason;

    fn instrument(id: &str) -> InstrumentDiag {
        InstrumentDiag {
            id: id.to_owned(),
            driver: Some("acme.meter 1.2.0".to_owned()),
            state: "open".to_owned(),
            last_error: None,
            process: Some(DriverDiag {
                run: "serving",
                pid: Some(4242),
                stats: StatsSnapshot {
                    starts: 3,
                    restarts: 2,
                    crashes: 1,
                    refused_writes: 4,
                    ..StatsSnapshot::default()
                },
                log: vec!["hello".to_owned()],
            }),
            timing: crate::metrics::PollTiming::default(),
        }
    }

    fn diag(instruments: Vec<InstrumentDiag>) -> Diag {
        Diag {
            version: "0.0.0-test".to_owned(),
            uptime_s: 90,
            config_serial: 7,
            config: "signed".to_owned(),
            journal: Some("engine journal: ready (0 entries)".to_owned()),
            store: None,
            outbox: None,
            instruments,
        }
    }

    #[test]
    fn the_header_names_version_uptime_serial_signature_and_journal() {
        let text = render(&diag(Vec::new()));
        assert!(
            text.starts_with("sawd 0.0.0-test\nuptime: 90s\nconfig serial: 7\nconfig: signed\n")
        );
        assert!(text.contains("engine journal: ready (0 entries)\n"));
        assert!(text.contains("reading store: none\noutbox: none\ninstruments: 0\n"));
    }

    #[test]
    fn an_unsigned_configuration_gives_its_closed_reason_and_a_signed_one_no_key() {
        let signed = ConfigSigned::Signed {
            key: "SHA256:abcdefg".to_owned(),
        };
        assert_eq!(signed_word(&signed), "signed");
        let w = signed_word(&ConfigSigned::unsigned(UnsignedReason::NoAllowedSigners));
        assert_eq!(w, "unsigned (NoAllowedSigners)");
    }

    #[test]
    fn store_and_outbox_counters_are_shown_when_there_are_some() {
        let mut d = diag(Vec::new());
        d.store = Some(StoreStats {
            appended: 5,
            segments: 2,
            write_failures: 1,
            ..StoreStats::default()
        });
        d.outbox = Some(SinkStatus {
            open: true,
            written: 9,
            last_seq: Some(9),
            ..SinkStatus::default()
        });
        let text = render(&d);
        assert!(text.contains("reading store: appended 5, recovered 0, segments 2"));
        assert!(text.contains("write failures 1"));
        assert!(
            text.contains("outbox: open, written 9, last seq 9, skipped 0, held 0, failures 0\n")
        );
    }

    #[test]
    fn an_instrument_shows_its_driver_process_and_every_counter() {
        let text = render(&diag(vec![instrument("meter-1")]));
        assert!(text.contains("instrument meter-1\n  driver: acme.meter 1.2.0\n  state: open\n"));
        assert!(text.contains("  last error: none\n"));
        assert!(text.contains("  driver process: serving, pid 4242\n"));
        assert!(text.contains(
            "  counters: starts=3 restarts=2 crashes=1 refused_writes=4 protocol_faults=0 link_errors=0 log_lines=0 dropped_rate_limited=0 dropped_queue_full=0 dropped_link_data=0 dropped_observations=0\n"
        ));
        assert!(text.contains("  driver stderr (last 1 of 1):\n    | hello\n"));
    }

    #[test]
    fn a_withheld_instrument_with_an_error_and_no_process_says_so() {
        let mut i = instrument("meter-2");
        i.driver = None;
        i.state = "withheld (faulted: its reader faulted)".to_owned();
        i.last_error = Some(("timeout".to_owned(), "250".to_owned()));
        i.process = None;
        let text = render(&diag(vec![i]));
        assert!(text.contains("  driver: in process\n"));
        assert!(text.contains("  state: withheld (faulted: its reader faulted)\n"));
        assert!(text.contains("  last error: timeout: 250\n"));
        assert!(text.contains("  driver process: none\n"));
    }

    #[test]
    fn an_instrument_shows_its_poll_timing_on_one_line() {
        let mut i = instrument("m");
        i.timing.record(250, true);
        i.timing.record(4, false);
        let text = render(&diag(vec![i]));
        assert!(text
            .contains("  timing: polls=2 errors=1 max_ms=250 <10ms=1 <100ms=0 <1000ms=1 slow=0\n"));
        assert_eq!(text.matches("timing:").count(), 1);
    }

    #[test]
    fn an_instrument_with_no_process_still_shows_its_timing() {
        let mut i = instrument("m");
        i.process = None;
        let text = render(&diag(vec![i]));
        assert!(text.contains("  timing: polls=0 errors=0 max_ms=0 "));
        assert!(text.contains("  driver process: none\n"));
    }

    #[test]
    fn an_error_with_no_detail_prints_its_kind_alone() {
        let mut i = instrument("m");
        i.last_error = Some(("absent".to_owned(), String::new()));
        assert!(render(&diag(vec![i])).contains("  last error: absent\n"));
    }

    #[test]
    fn only_the_last_twenty_driver_lines_are_shown() {
        let mut i = instrument("m");
        if let Some(p) = i.process.as_mut() {
            p.log = (0..25).map(|n| format!("line {n}")).collect();
        }
        let text = render(&diag(vec![i]));
        assert!(text.contains("driver stderr (last 20 of 25):"));
        assert!(!text.contains("| line 4\n"));
        assert!(text.contains("| line 5\n"));
        assert!(text.contains("| line 24\n"));
    }

    #[test]
    fn outside_text_is_printable_ascii_one_line_and_bounded() {
        let mut i = instrument("m");
        i.last_error = Some((
            "io".to_owned(),
            format!("bad\nbyte\u{1b}[31m dot\u{e9} {}", "x".repeat(500)),
        ));
        if let Some(p) = i.process.as_mut() {
            p.log = vec![format!("evil\r\nsawd 9.9.9\t\u{0}{}", "y".repeat(500))];
        }
        let text = render(&diag(vec![i]));
        assert!(text.is_ascii());
        assert!(text.chars().all(|c| c == '\n' || (' '..='~').contains(&c)));
        assert!(text.contains("  last error: io: bad?byte?[31m dot? xxx"));
        assert!(text.contains("    | evil??sawd 9.9.9??yyy"));
        for line in text.lines() {
            assert!(line.len() <= MAX_VALUE_BYTES + 40, "{line}");
        }
    }

    #[test]
    fn a_driver_line_cannot_pose_as_a_header_line() {
        let mut i = instrument("m");
        if let Some(p) = i.process.as_mut() {
            p.log = vec!["config: signed".to_owned()];
        }
        let text = render(&diag(vec![i]));
        // Every driver line is behind its own prefix.
        assert!(text.contains("    | config: signed\n"));
        assert_eq!(text.matches("\nconfig: ").count(), 1);
    }
}
