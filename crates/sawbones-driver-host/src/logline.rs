//! The host's own log lines, in the `saw1` format (#666).
//!
//! One line on stderr, logfmt: the first token is `saw1`, then
//! `lvl=<error|warn|info|debug> comp=<component> ev=<dotted.event>`, then the
//! context fields that are known (`inst`, `drv`, `pid`, `gen`, `req`, `verb`,
//! `link`, `path`, `errno`, `decision`, `reason`, `ms`, `n`).
//!
//! Every function here is pure and returns the line; the caller prints it.
//! Values that contain a space, `=` or `"` are double-quoted with `"` and `\`
//! escaped with a backslash; anything that is not printable ASCII becomes
//! `?`; each value is cut to [`VALUE_MAX_BYTES`] at a character boundary.
//! Text that a driver or a device supplied goes only in a field named
//! `drv_text`, bounded the same way.

use std::fmt::Write as _;
use std::sync::Mutex;
use std::time::{Duration, Instant};

use crate::process::Stats;
use crate::remote::{bounded, emit};

/// The most bytes of one value in a line.
pub const VALUE_MAX_BYTES: usize = 160;

/// One value, cut, made printable and quoted if it needs it.
fn value(raw: &str) -> String {
    let clean = bounded(raw, VALUE_MAX_BYTES);
    if clean.is_empty() || clean.contains([' ', '=', '"']) {
        let mut out = String::with_capacity(clean.len() + 2);
        out.push('"');
        for c in clean.chars() {
            if c == '"' || c == '\\' {
                out.push('\\');
            }
            out.push(c);
        }
        out.push('"');
        out
    } else {
        clean
    }
}

/// Builds one `saw1` line. `lvl`, `comp`, `ev` and the field names are fixed
/// words chosen by the host; only the values are treated as text.
pub fn saw1_line(lvl: &str, comp: &str, ev: &str, fields: &[(&str, &str)]) -> String {
    let mut line = format!("saw1 lvl={lvl} comp={comp} ev={ev}");
    for (key, raw) in fields {
        let _ = write!(line, " {key}={}", value(raw));
    }
    line
}

/// The fields of a line, in the order they were added, with the optional and
/// numeric ones handled.
#[derive(Debug, Default)]
struct Fields(Vec<(&'static str, String)>);

impl Fields {
    fn text(mut self, key: &'static str, v: &str) -> Self {
        self.0.push((key, v.to_owned()));
        self
    }

    fn opt(self, key: &'static str, v: Option<&str>) -> Self {
        match v {
            Some(v) => self.text(key, v),
            None => self,
        }
    }

    fn num(self, key: &'static str, v: impl std::fmt::Display) -> Self {
        self.text(key, &v.to_string())
    }

    fn line(&self, lvl: &str, comp: &str, ev: &str) -> String {
        let refs: Vec<(&str, &str)> = self.0.iter().map(|(k, v)| (*k, v.as_str())).collect();
        saw1_line(lvl, comp, ev, &refs)
    }
}

/// Who a line is about: the instrument and its driver process.
#[derive(Debug, Clone, Copy)]
pub struct ProcId<'a> {
    /// The instrument id.
    pub inst: &'a str,
    /// The driver's name, from the admitted manifest.
    pub drv: &'a str,
    /// The process id.
    pub pid: u32,
    /// The generation of the process (one per start).
    pub generation: u64,
}

impl ProcId<'_> {
    fn fields(&self) -> Fields {
        Fields::default()
            .text("inst", self.inst)
            .text("drv", self.drv)
            .num("pid", self.pid)
            .num("gen", self.generation)
    }
}

/// One link call, as the driver asked for it.
#[derive(Debug, Clone, Copy)]
pub struct LinkCall<'a> {
    /// The link call id.
    pub req: u64,
    /// The link's name.
    pub link: &'a str,
    /// `write`, `read_sysfs` or `run_command`.
    pub verb: &'a str,
    /// The sysfs attribute, the frame name or the command name.
    pub path: &'a str,
}

impl LinkCall<'_> {
    fn fields(&self, who: &ProcId<'_>) -> Fields {
        who.fields()
            .num("req", self.req)
            .text("link", self.link)
            .text("verb", self.verb)
            .text("path", self.path)
    }
}

/// A link call the broker refused (`lvl=warn ev=link.refused`). `n` is the
/// refusal count of this instrument, out of the three that withhold it.
pub fn link_refused(
    who: &ProcId<'_>,
    call: &LinkCall<'_>,
    errno: Option<&str>,
    reason: &str,
    n: u32,
) -> String {
    call.fields(who)
        .opt("errno", errno)
        .text("decision", "refuse")
        .text("reason", reason)
        .text("n", &format!("{n}/3"))
        .line("warn", "broker", "link.refused")
}

/// A link call that failed without being a refusal (`lvl=info
/// ev=link.failed`): the host tried and the link said no.
pub fn link_failed(who: &ProcId<'_>, call: &LinkCall<'_>, reason: &str) -> String {
    call.fields(who)
        .text("reason", reason)
        .line("info", "broker", "link.failed")
}

/// The instrument is withheld after its third refusal (`lvl=error
/// ev=instrument.withheld`), with the last refusal's cause in the line.
pub fn instrument_withheld(
    who: &ProcId<'_>,
    call: &LinkCall<'_>,
    errno: Option<&str>,
    reason: &str,
    n: u32,
) -> String {
    call.fields(who)
        .opt("errno", errno)
        .text("decision", "withhold")
        .text("reason", reason)
        .text("n", &format!("{n}/3"))
        .line("error", "broker", "instrument.withheld")
}

/// Most distinct link failures logged per driver process.
pub const FAILED_LOGGED_MAX: usize = 16;

/// What to do with one failed link call.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum FailVerdict {
    /// A new failure: log it.
    Log,
    /// A new failure that fills the set: log it, then say the rest are
    /// suppressed.
    LogCapReached,
    /// Already logged, or the set is full: say nothing.
    Quiet,
}

/// The link failures logged for the current driver process: a capped set of
/// keys, cleared when a new process (generation) starts, never on a success.
#[derive(Debug, Default)]
pub struct FailSeen {
    generation: u64,
    seen: Vec<String>,
}

impl FailSeen {
    /// Judges one failure of process `generation` with this `key`.
    pub fn admit(&mut self, generation: u64, key: &str) -> FailVerdict {
        if generation != self.generation {
            *self = Self {
                generation,
                seen: Vec::new(),
            };
        }
        if self.seen.iter().any(|k| k == key) || self.seen.len() >= FAILED_LOGGED_MAX {
            return FailVerdict::Quiet;
        }
        self.seen.push(key.to_owned());
        if self.seen.len() == FAILED_LOGGED_MAX {
            FailVerdict::LogCapReached
        } else {
            FailVerdict::Log
        }
    }
}

/// The one line that says further link failures of this process are no
/// longer logged.
pub fn link_failed_suppressed(who: &ProcId<'_>) -> String {
    who.fields()
        .num("max", FAILED_LOGGED_MAX)
        .text("reason", "further distinct link failures are not logged")
        .line("info", "broker", "link.failed.suppressed")
}

/// The host killed a driver process (`lvl=warn ev=driver.killed`). `reason`
/// is the host's word for why; `ms` is the deadline that was missed, if that
/// was it; `drv_text` is text the driver supplied, if any.
pub fn driver_killed(
    who: &ProcId<'_>,
    reason: &str,
    ms: Option<u64>,
    drv_text: Option<&str>,
) -> String {
    let mut f = who.fields().text("decision", "kill").text("reason", reason);
    if let Some(ms) = ms {
        f = f.num("ms", ms);
    }
    f.opt("drv_text", drv_text)
        .line("warn", "driver-host", "driver.killed")
}

/// Most driver text lines (stderr and `log` frames) written per second, per
/// driver process.
pub const DRIVER_LINES_PER_SEC: u32 = 20;

/// Most driver text lines written per minute, per driver process.
pub const DRIVER_LINES_PER_MIN: u32 = 200;

/// One line of driver text (`lvl=info comp=driver`): `ev` is `driver.stderr`
/// or `driver.log`. The driver's words go only in `drv_text`.
pub fn driver_text(who: &ProcId<'_>, ev: &str, text: &str) -> String {
    who.fields()
        .text("drv_text", text)
        .line("info", "driver", ev)
}

/// The line that says `n` driver text lines were not written (`ev=
/// driver.log.suppressed`).
pub fn driver_log_suppressed(who: &ProcId<'_>, n: u64) -> String {
    who.fields()
        .num("n", n)
        .line("info", "driver", "driver.log.suppressed")
}

/// What the limiter says about one driver text line.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum LogVerdict {
    /// Write it. `reopened` is the number of lines dropped since the last
    /// one written, when there were any (write the suppressed line first).
    Allow {
        /// Lines dropped before the window reopened.
        reopened: Option<u64>,
    },
    /// Over the limit: drop it (it is counted).
    Drop,
}

/// At most [`DRIVER_LINES_PER_SEC`] a second and [`DRIVER_LINES_PER_MIN`] a
/// minute: two fixed windows that start at the first line after the last
/// one ended. Time is passed in, so tests need no clock.
#[derive(Debug)]
pub struct LogLimiter {
    sec_start: Instant,
    sec_n: u32,
    min_start: Instant,
    min_n: u32,
    dropped: u64,
}

impl LogLimiter {
    /// A limiter whose windows start at `now`.
    pub fn new(now: Instant) -> Self {
        Self {
            sec_start: now,
            sec_n: 0,
            min_start: now,
            min_n: 0,
            dropped: 0,
        }
    }

    /// Judges one line arriving at `now`.
    pub fn admit(&mut self, now: Instant) -> LogVerdict {
        if now.saturating_duration_since(self.sec_start) >= Duration::from_secs(1) {
            self.sec_start = now;
            self.sec_n = 0;
        }
        if now.saturating_duration_since(self.min_start) >= Duration::from_secs(60) {
            self.min_start = now;
            self.min_n = 0;
        }
        if self.sec_n < DRIVER_LINES_PER_SEC && self.min_n < DRIVER_LINES_PER_MIN {
            self.sec_n += 1;
            self.min_n += 1;
            LogVerdict::Allow {
                reopened: self.take_dropped(),
            }
        } else {
            self.dropped += 1;
            LogVerdict::Drop
        }
    }

    /// The lines dropped and not yet reported, if any, and forgets them.
    pub fn take_dropped(&mut self) -> Option<u64> {
        match std::mem::take(&mut self.dropped) {
            0 => None,
            n => Some(n),
        }
    }
}

/// Writes one driver process's stderr lines and `log` frames as `saw1`
/// lines, rate limited. Shared by the reader and stderr threads.
#[derive(Debug)]
pub struct DriverLog {
    inst: String,
    drv: String,
    pid: u32,
    generation: u64,
    limiter: Mutex<LogLimiter>,
}

impl DriverLog {
    /// For the process `pid` of generation `generation`.
    pub fn new(inst: &str, drv: &str, pid: u32, generation: u64) -> Self {
        Self {
            inst: inst.to_owned(),
            drv: drv.to_owned(),
            pid,
            generation,
            limiter: Mutex::new(LogLimiter::new(Instant::now())),
        }
    }

    fn who(&self) -> ProcId<'_> {
        ProcId {
            inst: &self.inst,
            drv: &self.drv,
            pid: self.pid,
            generation: self.generation,
        }
    }

    /// The lines to write for one driver text line at `now`: the suppressed
    /// line (when a window has just reopened after drops), then the text.
    /// A dropped line is counted in `stats` and gives no lines.
    pub fn lines(&self, ev: &str, text: &str, now: Instant, stats: &Stats) -> Vec<String> {
        let verdict = self
            .limiter
            .lock()
            .unwrap_or_else(|p| p.into_inner())
            .admit(now);
        match verdict {
            LogVerdict::Drop => {
                Stats::bump(&stats.log_lines_dropped);
                Vec::new()
            }
            LogVerdict::Allow { reopened } => {
                let mut out = Vec::with_capacity(2);
                if let Some(n) = reopened {
                    out.push(driver_log_suppressed(&self.who(), n));
                }
                out.push(driver_text(&self.who(), ev, text));
                out
            }
        }
    }

    /// Writes one driver text line (`driver.stderr` or `driver.log`).
    pub fn write(&self, ev: &str, text: &str, stats: &Stats) {
        for line in self.lines(ev, text, Instant::now(), stats) {
            emit(&line);
        }
    }

    /// The process is done writing: the suppressed line for any drops not
    /// yet reported.
    pub fn finish_line(&self) -> Option<String> {
        let n = self
            .limiter
            .lock()
            .unwrap_or_else(|p| p.into_inner())
            .take_dropped()?;
        Some(driver_log_suppressed(&self.who(), n))
    }

    /// Writes [`DriverLog::finish_line`].
    pub fn finish(&self) {
        if let Some(line) = self.finish_line() {
            emit(&line);
        }
    }
}

/// What the instrument tells the driver and the host when it is withheld:
/// the fixed text, with the last refusal's reason after it, bounded.
pub fn withheld_text(last_reason: Option<&str>) -> String {
    match last_reason {
        Some(r) => {
            let clean = bounded(r, 80);
            format!("three writes were refused: the instrument is withheld (last: {clean})")
        }
        None => "three writes were refused: the instrument is withheld".to_owned(),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn who() -> ProcId<'static> {
        ProcId {
            inst: "brain0",
            drv: "brain",
            pid: 4242,
            generation: 3,
        }
    }

    #[test]
    fn regression_666_a_refused_link_read_logs_its_reason_and_errno() {
        let call = LinkCall {
            req: 7,
            link: "proc",
            verb: "read_sysfs",
            path: "device-tree/model",
        };
        let line = link_refused(
            &who(),
            &call,
            Some("EXDEV"),
            "attribute resolves outside the directory",
            1,
        );
        assert!(line.starts_with("saw1 lvl=warn comp=broker ev=link.refused "));
        for part in [
            "inst=brain0",
            "drv=brain",
            "pid=4242",
            "gen=3",
            "req=7",
            "link=proc",
            "verb=read_sysfs",
            "path=device-tree/model",
            "errno=EXDEV",
            "decision=refuse",
            "reason=\"attribute resolves outside the directory\"",
            "n=1/3",
        ] {
            assert!(line.contains(part), "{part} missing in {line}");
        }
    }

    #[test]
    fn a_refusal_without_an_errno_has_no_errno_field() {
        let call = LinkCall {
            req: 1,
            link: "port",
            verb: "write",
            path: "idn",
        };
        let line = link_refused(&who(), &call, None, "frame is not on the list", 2);
        assert!(!line.contains("errno"), "{line}");
        assert!(line.contains("n=2/3"), "{line}");
    }

    #[test]
    fn the_withhold_line_is_an_error_with_the_last_cause() {
        let call = LinkCall {
            req: 9,
            link: "proc",
            verb: "read_sysfs",
            path: "device-tree/model",
        };
        let line = instrument_withheld(&who(), &call, Some("EXDEV"), "outside", 3);
        assert!(line.starts_with("saw1 lvl=error comp=broker ev=instrument.withheld "));
        for part in [
            "decision=withhold",
            "reason=outside",
            "errno=EXDEV",
            "link=proc",
            "path=device-tree/model",
            "n=3/3",
        ] {
            assert!(line.contains(part), "{part} missing in {line}");
        }
    }

    #[test]
    fn a_failed_link_call_is_info_and_not_a_decision() {
        let call = LinkCall {
            req: 2,
            link: "dev",
            verb: "read_sysfs",
            path: "temp1_input",
        };
        let line = link_failed(&who(), &call, "open: PermissionDenied");
        assert!(line.starts_with("saw1 lvl=info comp=broker ev=link.failed "));
        assert!(line.contains("reason=\"open: PermissionDenied\""), "{line}");
        assert!(!line.contains("decision"), "{line}");
    }

    #[test]
    fn a_kill_line_names_the_process_and_why() {
        let line = driver_killed(&who(), "deadline missed", Some(2000), None);
        assert_eq!(
            line,
            "saw1 lvl=warn comp=driver-host ev=driver.killed inst=brain0 drv=brain pid=4242 \
             gen=3 decision=kill reason=\"deadline missed\" ms=2000"
        );
        let fault = driver_killed(&who(), "protocol fault", None, Some("bad frame"));
        assert!(fault.ends_with("drv_text=\"bad frame\""), "{fault}");
        assert!(!fault.contains(" ms="), "{fault}");
    }

    #[test]
    fn alternating_failures_are_each_logged_once_and_the_set_is_capped() {
        let mut seen = FailSeen::default();
        assert_eq!(seen.admit(1, "a"), FailVerdict::Log);
        assert_eq!(seen.admit(1, "b"), FailVerdict::Log);
        // Alternating between the two never logs again.
        for _ in 0..50 {
            assert_eq!(seen.admit(1, "a"), FailVerdict::Quiet);
            assert_eq!(seen.admit(1, "b"), FailVerdict::Quiet);
        }
        for i in 2..FAILED_LOGGED_MAX - 1 {
            assert_eq!(seen.admit(1, &format!("k{i}")), FailVerdict::Log);
        }
        assert_eq!(seen.admit(1, "last"), FailVerdict::LogCapReached);
        assert_eq!(seen.admit(1, "more"), FailVerdict::Quiet);
        assert_eq!(seen.admit(1, "a"), FailVerdict::Quiet);
        // A new process starts over.
        assert_eq!(seen.admit(2, "more"), FailVerdict::Log);
        let line = link_failed_suppressed(&who());
        assert!(line.contains("ev=link.failed.suppressed"), "{line}");
        assert!(line.contains("max=16"), "{line}");
    }

    #[test]
    fn values_with_space_equals_or_quote_are_quoted_and_escaped() {
        assert_eq!(value("plain"), "plain");
        assert_eq!(value("a b"), "\"a b\"");
        assert_eq!(value("a=b"), "\"a=b\"");
        assert_eq!(value("say \"hi\""), "\"say \\\"hi\\\"\"");
        // A backslash alone does not force quotes; inside quotes it is escaped.
        assert_eq!(value("a\\b"), "a\\b");
        assert_eq!(value("a\\b c"), "\"a\\\\b c\"");
        assert_eq!(value(""), "\"\"");
    }

    #[test]
    fn control_and_non_ascii_characters_become_question_marks() {
        assert_eq!(value("a\nb\tc\u{7}"), "a?b?c?");
        assert_eq!(value("dot\u{e9}\u{2028}x"), "dot??x");
        // A newline cannot start a second line.
        let line = saw1_line("warn", "broker", "x", &[("reason", "one\nsaw1 lvl=error")]);
        assert!(!line.contains('\n'), "{line:?}");
    }

    #[test]
    fn a_value_is_cut_at_160_bytes_at_a_character_boundary() {
        let long = "a".repeat(500);
        assert_eq!(value(&long).len(), VALUE_MAX_BYTES);
        // 159 ASCII bytes then a two-byte character straddling the limit.
        let straddle = format!("{}\u{e9}", "b".repeat(159));
        assert_eq!(value(&straddle), "b".repeat(159));
        let spaced = format!("x {}", "c".repeat(300));
        assert_eq!(value(&spaced).len(), VALUE_MAX_BYTES + 2);
    }

    #[test]
    fn the_withheld_text_carries_the_last_reason_bounded() {
        assert_eq!(
            withheld_text(None),
            "three writes were refused: the instrument is withheld"
        );
        assert_eq!(
            withheld_text(Some("outside the directory")),
            "three writes were refused: the instrument is withheld (last: outside the directory)"
        );
        let long = withheld_text(Some(&"z".repeat(400)));
        assert!(long.len() < 160, "{}", long.len());
        assert!(withheld_text(Some("a\nb")).contains("(last: a?b)"));
    }

    #[test]
    fn a_stderr_line_with_control_and_non_ascii_text_is_one_clean_line() {
        let line = driver_text(
            &who(),
            "driver.stderr",
            "boom\x1b[31m caf\u{e9}\r\nsaw1 lvl=error x=y",
        );
        assert!(!line.contains(['\n', '\r', '\x1b']), "{line:?}");
        assert!(line.is_ascii(), "{line:?}");
        assert_eq!(
            line,
            "saw1 lvl=info comp=driver ev=driver.stderr inst=brain0 drv=brain pid=4242 gen=3 \
             drv_text=\"boom?[31m caf???saw1 lvl=error x=y\""
        );
        let long = driver_text(&who(), "driver.log", &"q".repeat(1000));
        assert!(long.ends_with(&format!("drv_text={}", "q".repeat(VALUE_MAX_BYTES))));
        assert!(long.contains("ev=driver.log "), "{long}");
    }

    #[test]
    fn the_limiter_allows_20_a_second_then_drops_and_reports_when_it_reopens() {
        let t0 = Instant::now();
        let mut l = LogLimiter::new(t0);
        for _ in 0..DRIVER_LINES_PER_SEC {
            assert_eq!(l.admit(t0), LogVerdict::Allow { reopened: None });
        }
        for _ in 0..5 {
            assert_eq!(l.admit(t0 + Duration::from_millis(900)), LogVerdict::Drop);
        }
        assert_eq!(
            l.admit(t0 + Duration::from_secs(1)),
            LogVerdict::Allow { reopened: Some(5) }
        );
        // Reported once.
        assert_eq!(
            l.admit(t0 + Duration::from_secs(1)),
            LogVerdict::Allow { reopened: None }
        );
    }

    #[test]
    fn the_limiter_allows_200_a_minute_across_seconds() {
        let t0 = Instant::now();
        let mut l = LogLimiter::new(t0);
        let mut allowed = 0u32;
        // 15 lines a second for 20 seconds: 300 offered, 200 allowed.
        for s in 0..20u64 {
            for _ in 0..15 {
                if matches!(
                    l.admit(t0 + Duration::from_secs(s)),
                    LogVerdict::Allow { .. }
                ) {
                    allowed += 1;
                }
            }
        }
        assert_eq!(allowed, DRIVER_LINES_PER_MIN);
        assert_eq!(l.admit(t0 + Duration::from_secs(30)), LogVerdict::Drop);
        assert_eq!(
            l.admit(t0 + Duration::from_secs(60)),
            LogVerdict::Allow {
                reopened: Some(101)
            }
        );
    }

    #[test]
    fn drops_are_counted_and_the_suppressed_line_comes_first_and_at_the_end() {
        let stats = Stats::default();
        let log = DriverLog::new("brain0", "brain", 4242, 3);
        let t0 = Instant::now();
        let mut written = 0;
        for _ in 0..25 {
            written += log.lines("driver.stderr", "x", t0, &stats).len();
        }
        assert_eq!(written, 20);
        assert_eq!(stats.snapshot().log_lines_dropped, 5);
        let later = log.lines("driver.log", "y", t0 + Duration::from_secs(2), &stats);
        assert_eq!(later.len(), 2);
        assert_eq!(
            later[0],
            "saw1 lvl=info comp=driver ev=driver.log.suppressed inst=brain0 drv=brain \
             pid=4242 gen=3 n=5"
        );
        assert!(later[1].contains("ev=driver.log "), "{}", later[1]);
        assert_eq!(log.finish_line(), None);
        // Drops with no later line are reported at the end.
        for _ in 0..22 {
            log.lines("driver.stderr", "z", t0 + Duration::from_secs(5), &stats);
        }
        let end = log.finish_line().unwrap_or_default();
        assert!(end.ends_with("n=2"), "{end}");
        assert_eq!(log.finish_line(), None);
    }
}
