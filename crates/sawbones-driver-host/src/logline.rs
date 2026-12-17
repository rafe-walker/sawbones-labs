//! The host's own log lines, in the `saw1` format (#666).
//!
//! One line on stderr, logfmt: the first token is `saw1`, then
//! `lvl=<error|warn|info|debug> comp=<component> ev=<dotted.event>`, then the
//! context fields that are known (`inst`, `drv`, `pid`, `gen`, `req`, `verb`,
//! `link`, `path`, `errno`, `decision`, `reason`, `ms`, `n`).
//!
//! Every function here is pure and returns the line; the caller prints it.
//! The line is made by `sawbones-telemetry` (`Event`), which owns the quoting,
//! the printable-ASCII rule and the 160-byte bound; this module only chooses
//! what goes in it. Text that a driver or a device supplied goes only in the
//! field `drv_text`, which the crate writes last.

use std::collections::BTreeMap;
use std::sync::atomic::{AtomicU8, Ordering};
use std::sync::Mutex;
use std::time::{Duration, Instant};

use sawbones_driver_protocol::ProbeResult;
use sawbones_instrument::HealthState;

use crate::process::Stats;
use sawbones_telemetry::{Event, Level};

use crate::remote::{bounded, emit};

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

    /// The line, made by the shared formatter. A field named `drv_text` is
    /// the outside text: the crate writes it last, as the one place
    /// driver-supplied words go.
    fn line(&self, level: Level, comp: &str, ev: &str) -> String {
        let mut event = Event::new(level, comp, ev);
        for (key, value) in &self.0 {
            event = if *key == "drv_text" {
                event.outside(value)
            } else {
                event.field(key, value.as_str())
            };
        }
        event.line()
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
        .line(Level::Warn, "broker", "link.refused")
}

/// A link call that failed without being a refusal (`lvl=info
/// ev=link.failed`): the host tried and the link said no.
pub fn link_failed(who: &ProcId<'_>, call: &LinkCall<'_>, reason: &str) -> String {
    call.fields(who)
        .text("reason", reason)
        .line(Level::Info, "broker", "link.failed")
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
        .line(Level::Error, "broker", "instrument.withheld")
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
        .line(Level::Info, "broker", "link.failed.suppressed")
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
        .line(Level::Warn, "driver_host", "driver.killed")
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
        .line(Level::Info, "driver", ev)
}

/// The line that says `n` driver text lines were not written (`ev=
/// driver.log.suppressed`).
pub fn driver_log_suppressed(who: &ProcId<'_>, n: u64) -> String {
    who.fields()
        .num("n", n)
        .line(Level::Info, "driver", "driver.log.suppressed")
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
    /// The writer threads (reader, stderr) that have not finished yet.
    writers: AtomicU8,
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
            writers: AtomicU8::new(DRIVER_LOG_WRITERS),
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
            emit(&self.inst, &line);
        }
    }

    /// One writer thread is done. The last of the [`DRIVER_LOG_WRITERS`]
    /// gets the suppressed line for any drops not yet reported; the others
    /// get `None`, so a frame handled after the stderr end still counts.
    pub fn finish_line(&self) -> Option<String> {
        let was = self
            .writers
            .fetch_update(Ordering::AcqRel, Ordering::Acquire, |n| n.checked_sub(1))
            .ok()?;
        if was != 1 {
            return None;
        }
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
            emit(&self.inst, &line);
        }
    }
}

/// The threads that write one process's driver text: the reader (`log`
/// frames) and the stderr reader.
pub const DRIVER_LOG_WRITERS: u8 = 2;

/// The most driver-host lines one instrument writes in one window, across
/// all its driver generations.
pub const INST_LINES_PER_WINDOW: u32 = 600;

/// The length of the instrument-wide window.
pub const INST_WINDOW: Duration = Duration::from_secs(600);

/// What the instrument budget says about one line.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum BudgetVerdict {
    /// Write it. `reopened` is the number of lines dropped in the window
    /// that just ended, when there were any (write the suppressed line
    /// first).
    Allow {
        /// Lines dropped before the window reopened.
        reopened: Option<u64>,
    },
    /// The window is spent: drop it (it is counted).
    Drop,
}

/// An instrument-wide line budget: [`INST_LINES_PER_WINDOW`] lines in one
/// fixed [`INST_WINDOW`]. Error lines are always written but are counted.
/// It lives per instrument, so a driver restart does not reset it.
#[derive(Debug)]
pub struct InstBudget {
    start: Instant,
    n: u32,
    dropped: u64,
}

impl InstBudget {
    /// A budget whose window starts at `now`.
    pub fn new(now: Instant) -> Self {
        Self {
            start: now,
            n: 0,
            dropped: 0,
        }
    }

    /// Judges one line at `now`; `error` lines are never dropped.
    pub fn admit(&mut self, now: Instant, error: bool) -> BudgetVerdict {
        let mut reopened = None;
        if now.saturating_duration_since(self.start) >= INST_WINDOW {
            self.start = now;
            self.n = 0;
            reopened = match std::mem::take(&mut self.dropped) {
                0 => None,
                n => Some(n),
            };
        }
        if error || self.n < INST_LINES_PER_WINDOW {
            self.n = self.n.saturating_add(1);
            BudgetVerdict::Allow { reopened }
        } else {
            self.dropped += 1;
            BudgetVerdict::Drop
        }
    }

    /// Whether the window has ended at `now`: nothing is owed to the
    /// instrument's budget any more except the count of dropped lines.
    pub fn is_idle(&self, now: Instant) -> bool {
        now.saturating_duration_since(self.start) >= INST_WINDOW
    }

    /// Takes the count of lines dropped in the window, if there were any.
    pub fn take_dropped(&mut self) -> Option<u64> {
        match std::mem::take(&mut self.dropped) {
            0 => None,
            n => Some(n),
        }
    }
}

/// Ends every budget whose window is over at `now`: removes it from `map`
/// (a new line starts a fresh one, so the map holds only instruments that
/// wrote in the last window) and returns one `ev=instrument.log.suppressed`
/// line for each that dropped lines, so a flood that went quiet is reported.
fn sweep_idle(map: &mut BTreeMap<String, InstBudget>, now: Instant) -> Vec<String> {
    let mut out = Vec::new();
    map.retain(|inst, budget| {
        if !budget.is_idle(now) {
            return true;
        }
        if let Some(n) = budget.take_dropped() {
            out.push(instrument_log_suppressed(inst, n));
        }
        false
    });
    out
}

/// The line that says `n` driver-host lines of the instrument were not
/// written (`ev=instrument.log.suppressed`).
pub fn instrument_log_suppressed(inst: &str, n: u64) -> String {
    Fields::default().text("inst", inst).num("n", n).line(
        Level::Info,
        "host",
        "instrument.log.suppressed",
    )
}

/// Whether a built line is an error line.
fn is_error_line(line: &str) -> bool {
    line.starts_with("saw1 lvl=error ")
}

/// The budgets of the instruments, by id. A process lives as long as the
/// host, so a restarted driver finds its instrument's budget here.
static BUDGETS: Mutex<BTreeMap<String, InstBudget>> = Mutex::new(BTreeMap::new());

/// The suppressed lines of instruments whose window is over at `now`, and
/// their budgets dropped from the map. Called from [`budgeted_lines`] and by
/// the host's loop, so a flood that went quiet is still reported and the map
/// holds only instruments that wrote in the last window.
pub fn idle_budget_lines(now: Instant) -> Vec<String> {
    let mut map = BUDGETS.lock().unwrap_or_else(|p| p.into_inner());
    sweep_idle(&mut map, now)
}

/// The lines to write for `line` of instrument `inst` at `now`: the
/// suppressed lines of idle instruments (see [`idle_budget_lines`]) and of
/// this one when its window just reopened after drops, then the line;
/// nothing when the window is spent. The lock is released before the caller
/// writes anything.
pub fn budgeted_lines(inst: &str, line: &str, now: Instant) -> Vec<String> {
    let (mut out, verdict) = {
        let mut map = BUDGETS.lock().unwrap_or_else(|p| p.into_inner());
        let out = sweep_idle(&mut map, now);
        let verdict = map
            .entry(inst.to_owned())
            .or_insert_with(|| InstBudget::new(now))
            .admit(now, is_error_line(line));
        (out, verdict)
    };
    if let BudgetVerdict::Allow { reopened } = verdict {
        if let Some(n) = reopened {
            out.push(instrument_log_suppressed(inst, n));
        }
        out.push(line.to_owned());
    }
    out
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

/// The instrument and driver, and the process when there is one.
fn ids(inst: &str, drv: &str, proc: Option<(u32, u64)>) -> Fields {
    let f = Fields::default().text("inst", inst).text("drv", drv);
    match proc {
        Some((pid, generation)) => f.num("pid", pid).num("gen", generation),
        None => f,
    }
}

/// The driver process was spawned (`lvl=info ev=driver.start`). `ms` is how
/// long the spawn took.
pub fn driver_start(who: &ProcId<'_>, ms: u64) -> String {
    who.fields()
        .num("ms", ms)
        .line(Level::Info, "driver_host", "driver.start")
}

/// The driver answered `hello` as the admitted driver (`ev=driver.hello`).
/// `version` is the admitted version (it matched), `proto` the protocol major.
pub fn driver_hello(who: &ProcId<'_>, version: &str, proto: u16, ms: u64) -> String {
    who.fields()
        .text("version", version)
        .num("proto", proto)
        .num("ms", ms)
        .line(Level::Info, "driver_host", "driver.hello")
}

/// The driver's manifest matched the admitted one (`ev=driver.describe`).
pub fn driver_describe(who: &ProcId<'_>, ms: u64) -> String {
    who.fields()
        .num("ms", ms)
        .line(Level::Info, "driver_host", "driver.describe")
}

/// The word for a probe result, as logged.
pub fn probe_word(result: &ProbeResult) -> &'static str {
    match result {
        ProbeResult::Present => "present",
        ProbeResult::Absent => "absent",
        ProbeResult::Unsupported => "unsupported",
    }
}

/// The host's reason for a probe result that is not `present`, as logged.
pub fn probe_failed_reason(result: &ProbeResult) -> &'static str {
    match result {
        ProbeResult::Present => "the probe said present",
        ProbeResult::Absent => "the probe found nothing",
        ProbeResult::Unsupported => "the driver does not support this instrument",
    }
}

/// The probe answered (`ev=driver.probe`): `result` is `present`, `absent` or
/// `unsupported`; anything but `present` is `lvl=warn` with a `reason`, and
/// the driver's own words, if it gave any, in `drv_text`. The start-up path
/// writes this line only for `present`: a failed probe is the one
/// `driver.start.failed` line (`step=probe`, with the same reason and text).
pub fn driver_probe(
    who: &ProcId<'_>,
    result: &ProbeResult,
    drv_text: Option<&str>,
    ms: u64,
) -> String {
    let f = who
        .fields()
        .text("result", probe_word(result))
        .num("ms", ms);
    match result {
        ProbeResult::Present => f.line(Level::Info, "driver_host", "driver.probe"),
        ProbeResult::Absent => f
            .text("reason", probe_failed_reason(result))
            .opt("drv_text", drv_text)
            .line(Level::Warn, "driver_host", "driver.probe"),
        ProbeResult::Unsupported => f
            .text("reason", probe_failed_reason(result))
            .opt("drv_text", drv_text)
            .line(Level::Warn, "driver_host", "driver.probe"),
    }
}

/// The instrument was opened and is the one asked for (`ev=driver.open`).
pub fn driver_open(who: &ProcId<'_>, ms: u64) -> String {
    who.fields()
        .num("ms", ms)
        .line(Level::Info, "driver_host", "driver.open")
}

/// The first successful poll after an open (`ev=driver.ready`); `ms` is the
/// time since the open.
pub fn driver_ready(who: &ProcId<'_>, ms: u64) -> String {
    who.fields()
        .num("ms", ms)
        .line(Level::Info, "driver_host", "driver.ready")
}

/// The host asked the driver to close (`ev=driver.close`); `ms` is how long
/// the close took.
pub fn driver_close(who: &ProcId<'_>, ms: u64) -> String {
    who.fields()
        .num("ms", ms)
        .line(Level::Info, "driver_host", "driver.close")
}

/// Whether a process end was a clean close: the host asked it to close, and
/// it then exited with code 0 or was ended by the host's own kill (signal 9).
pub fn exit_is_clean(closed_by_host: bool, code: Option<i32>, signal: Option<i32>) -> bool {
    closed_by_host && (code == Some(0) || signal == Some(9))
}

/// The driver process ended (`ev=driver.exit`): its `code` or `signal`, and
/// the last line it wrote to stderr in `drv_text`. `lvl=warn` unless `clean`
/// (see [`exit_is_clean`]).
pub fn driver_exit(
    who: &ProcId<'_>,
    code: Option<i32>,
    signal: Option<i32>,
    clean: bool,
    drv_text: Option<&str>,
) -> String {
    let mut f = who.fields();
    if let Some(c) = code {
        f = f.num("code", c);
    }
    if let Some(s) = signal {
        f = f.num("signal", s);
    }
    let reason = if clean {
        "closed by the host"
    } else {
        "not a clean close"
    };
    f.text("reason", reason).opt("drv_text", drv_text).line(
        if clean { Level::Info } else { Level::Warn },
        "driver_host",
        "driver.exit",
    )
}

/// A start-up step failed (`lvl=warn ev=driver.start.failed`). `step` is
/// `spawn`, `hello`, `describe`, `stage2`, `probe` or `open`; `reason` is the
/// host's word; the driver's own words, if any, go in `drv_text`.
pub fn driver_start_failed(
    inst: &str,
    drv: &str,
    proc: Option<(u32, u64)>,
    step: &str,
    reason: &str,
    ms: u64,
    drv_text: Option<&str>,
) -> String {
    ids(inst, drv, proc)
        .text("step", step)
        .text("reason", reason)
        .num("ms", ms)
        .opt("drv_text", drv_text)
        .line(Level::Warn, "driver_host", "driver.start.failed")
}

/// The word for a health state, as logged.
pub fn health_word(state: HealthState) -> &'static str {
    match state {
        HealthState::Ok => "ok",
        HealthState::Degraded => "degraded",
        HealthState::Faulted => "faulted",
        HealthState::Absent => "absent",
    }
}

/// An instrument's health changed from `from` to `to`
/// (`ev=instrument.health`). `lvl=warn` when it is now faulted or absent.
/// `n` is the errors in a row; `state` is the driver's own state word.
pub fn instrument_health(
    inst: &str,
    drv: &str,
    proc: Option<(u32, u64)>,
    from: HealthState,
    to: HealthState,
    n: u32,
    state: &str,
) -> String {
    let lvl = match to {
        HealthState::Faulted | HealthState::Absent => Level::Warn,
        HealthState::Ok | HealthState::Degraded => Level::Info,
    };
    ids(inst, drv, proc)
        .text("from", health_word(from))
        .text("to", health_word(to))
        .num("n", n)
        .text("state", state)
        .line(lvl, "driver_host", "instrument.health")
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
            "saw1 lvl=warn comp=driver_host ev=driver.killed inst=brain0 drv=brain pid=4242 \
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
    fn a_line_has_the_shared_crates_format() {
        // The crate owns quoting, the printable rule and the bound; here we
        // only check that this module's lines come out in its format.
        let call = LinkCall {
            req: 9,
            link: "proc",
            verb: "read_sysfs",
            path: "a b\nsaw1 lvl=error",
        };
        let line = link_refused(&who(), &call, None, "x", 2);
        assert_eq!(
            line,
            "saw1 lvl=warn comp=broker ev=link.refused inst=brain0 drv=brain pid=4242 gen=3 \
             req=9 link=proc verb=read_sysfs path=\"a b?saw1 lvl=error\" decision=refuse \
             reason=x n=2/3"
        );
        assert_eq!(
            sawbones_telemetry::line_head(&line),
            Some((Level::Warn, "broker"))
        );
        // Outside text is the last field, however it was added.
        let killed = driver_killed(&who(), "deadline", Some(5), Some("bye"));
        assert!(killed.ends_with(" drv_text=bye"), "{killed}");
        assert!(killed.starts_with("saw1 lvl=warn comp=driver_host ev=driver.killed "));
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
            "boom\x1b[31m dot\u{e9}\r\nsaw1 lvl=error x=y",
        );
        assert!(!line.contains(['\n', '\r', '\x1b']), "{line:?}");
        assert!(line.is_ascii(), "{line:?}");
        assert_eq!(
            line,
            "saw1 lvl=info comp=driver ev=driver.stderr inst=brain0 drv=brain pid=4242 gen=3 \
             drv_text=\"boom?[31m dot???saw1 lvl=error x=y\""
        );
        let long = driver_text(&who(), "driver.log", &"q".repeat(1000));
        assert!(long.ends_with(&format!(
            "drv_text={}",
            "q".repeat(sawbones_telemetry::MAX_VALUE_BYTES)
        )));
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
        // Drops with no later line are reported at the end.
        for _ in 0..22 {
            log.lines("driver.stderr", "z", t0 + Duration::from_secs(5), &stats);
        }
        // The first writer to finish reports nothing; the last one does.
        assert_eq!(log.finish_line(), None);
        let end = log.finish_line().unwrap_or_default();
        assert!(end.ends_with("n=2"), "{end}");
        assert_eq!(log.finish_line(), None);
    }

    #[test]
    fn frames_after_the_stderr_end_still_get_their_suppressed_count() {
        let stats = Stats::default();
        let log = DriverLog::new("brain1", "brain", 4243, 1);
        let t0 = Instant::now();
        // The stderr thread ends first.
        assert_eq!(log.finish_line(), None);
        // The reader thread still handles log frames, and some are dropped.
        for _ in 0..24 {
            log.lines("driver.log", "late", t0, &stats);
        }
        let end = log.finish_line().unwrap_or_default();
        assert!(end.ends_with("n=4"), "{end}");
    }

    fn error_line() -> String {
        Event::new(Level::Error, "broker", "instrument.withheld")
            .field("inst", "x")
            .line()
    }

    #[test]
    fn the_budget_spends_then_drops_then_reports_when_it_reopens() {
        let t0 = Instant::now();
        let mut b = InstBudget::new(t0);
        for _ in 0..INST_LINES_PER_WINDOW {
            assert_eq!(b.admit(t0, false), BudgetVerdict::Allow { reopened: None });
        }
        assert_eq!(b.admit(t0, false), BudgetVerdict::Drop);
        assert_eq!(b.admit(t0, false), BudgetVerdict::Drop);
        // An error line is always written, even when the window is spent.
        assert_eq!(b.admit(t0, true), BudgetVerdict::Allow { reopened: None });
        let later = t0 + INST_WINDOW;
        assert_eq!(
            b.admit(later, false),
            BudgetVerdict::Allow { reopened: Some(2) }
        );
        assert_eq!(
            b.admit(later, false),
            BudgetVerdict::Allow { reopened: None }
        );
    }

    #[test]
    fn an_idle_budget_is_pruned_and_a_flood_that_went_quiet_is_reported() {
        let t0 = Instant::now();
        let mut map: BTreeMap<String, InstBudget> = BTreeMap::new();
        let mut flooded = InstBudget::new(t0);
        for _ in 0..(INST_LINES_PER_WINDOW + 7) {
            flooded.admit(t0, false);
        }
        map.insert("flooded".to_owned(), flooded);
        let mut calm = InstBudget::new(t0);
        calm.admit(t0, false);
        map.insert("calm".to_owned(), calm);
        let busy = InstBudget::new(t0 + INST_WINDOW);
        map.insert("busy".to_owned(), busy);
        // Inside the window nothing is swept and nothing is reported.
        assert!(sweep_idle(&mut map, t0).is_empty());
        assert_eq!(map.len(), 3);
        // When the window ends the flooded one is reported once with n=7,
        // and both idle ones leave the map; the one with a newer window stays.
        let out = sweep_idle(&mut map, t0 + INST_WINDOW);
        assert_eq!(out.len(), 1, "{out:?}");
        assert_eq!(
            out[0],
            "saw1 lvl=info comp=host ev=instrument.log.suppressed inst=flooded n=7"
        );
        assert_eq!(map.keys().map(String::as_str).collect::<Vec<_>>(), ["busy"]);
        // A second sweep has nothing more to say.
        assert!(sweep_idle(&mut map, t0 + INST_WINDOW).is_empty());
    }

    #[test]
    fn the_global_map_does_not_keep_an_instrument_that_went_idle() {
        let inst = "idle-prune-test";
        let t0 = Instant::now();
        for _ in 0..(INST_LINES_PER_WINDOW + 3) {
            budgeted_lines(inst, &driver_start(&who(), 1), t0);
        }
        let held = |name: &str| {
            BUDGETS
                .lock()
                .unwrap_or_else(|p| p.into_inner())
                .contains_key(name)
        };
        assert!(held(inst));
        let out: Vec<String> = idle_budget_lines(t0 + INST_WINDOW)
            .into_iter()
            .filter(|l| l.contains("inst=idle-prune-test"))
            .collect();
        assert_eq!(out.len(), 1, "{out:?}");
        assert!(out[0].ends_with(" n=3"), "{}", out[0]);
        assert!(!held(inst));
    }

    #[test]
    fn a_crash_looping_driver_stays_under_the_instrument_cap() {
        let inst = "crashloop-test";
        let t0 = Instant::now();
        let mut written = 0usize;
        // 300 generations, each with a fresh per-process limiter and about
        // eight lifecycle lines, all inside one window.
        for generation in 1..=300u64 {
            let who = ProcId {
                inst,
                drv: "brain",
                pid: 1000 + generation as u32,
                generation,
            };
            let stats = Stats::default();
            let dlog = DriverLog::new(inst, "brain", who.pid, generation);
            let mut lines = vec![
                driver_start(&who, 1),
                driver_open(&who, 2),
                driver_close(&who, 3),
                link_failed_suppressed(&who),
            ];
            for _ in 0..4 {
                lines.extend(dlog.lines("driver.stderr", "boom", t0, &stats));
            }
            for line in lines {
                written += budgeted_lines(inst, &line, t0).len();
            }
        }
        assert_eq!(written, INST_LINES_PER_WINDOW as usize);
        // After the window the one suppressed line comes first.
        let out = budgeted_lines(inst, &driver_start(&who(), 1), t0 + INST_WINDOW);
        let first = out.first().cloned().unwrap_or_default();
        assert!(first.contains("ev=instrument.log.suppressed"), "{first}");
        assert!(first.contains("inst=crashloop-test"), "{first}");
        assert_eq!(out.len(), 2);
        // Error lines pass in a spent window.
        let spent = "errors-test";
        for _ in 0..(INST_LINES_PER_WINDOW + 5) {
            budgeted_lines(spent, &driver_start(&who(), 1), t0);
        }
        assert_eq!(budgeted_lines(spent, &error_line(), t0).len(), 1);
    }
    #[test]
    fn lifecycle_lines_have_the_fixed_head_and_the_process_fields() {
        let w = who();
        let cases = [
            (driver_start(&w, 12), "driver.start", "ms=12"),
            (driver_describe(&w, 3), "driver.describe", "ms=3"),
            (driver_open(&w, 9), "driver.open", "ms=9"),
            (driver_ready(&w, 40), "driver.ready", "ms=40"),
            (driver_close(&w, 5), "driver.close", "ms=5"),
        ];
        for (line, ev, ms) in cases {
            assert!(
                line.starts_with(&format!("saw1 lvl=info comp=driver_host ev={ev} ")),
                "{line}"
            );
            for part in ["inst=brain0", "drv=brain", "pid=4242", "gen=3", ms] {
                assert!(line.contains(part), "{line}");
            }
        }
    }

    #[test]
    fn driver_hello_names_the_version_and_protocol_major() {
        let line = driver_hello(&who(), "1.2.0", 1, 7);
        assert!(line.starts_with("saw1 lvl=info comp=driver_host ev=driver.hello "));
        assert!(line.contains("version=1.2.0 proto=1 ms=7"), "{line}");
    }

    #[test]
    fn driver_probe_is_info_when_present_and_warn_with_a_reason_otherwise() {
        let ok = driver_probe(&who(), &ProbeResult::Present, None, 4);
        assert!(ok.starts_with("saw1 lvl=info comp=driver_host ev=driver.probe "));
        assert!(
            ok.contains("result=present") && !ok.contains("reason="),
            "{ok}"
        );
        let absent = driver_probe(&who(), &ProbeResult::Absent, Some("no device at port"), 4);
        assert!(absent.starts_with("saw1 lvl=warn "), "{absent}");
        assert!(absent.contains("result=absent"), "{absent}");
        assert!(
            absent.contains("reason=\"the probe found nothing\""),
            "{absent}"
        );
        assert!(
            absent.contains("drv_text=\"no device at port\""),
            "{absent}"
        );
        assert!(
            probe_failed_reason(&ProbeResult::Absent)
                != probe_failed_reason(&ProbeResult::Unsupported)
        );
        let unsupported = driver_probe(&who(), &ProbeResult::Unsupported, None, 4);
        assert!(unsupported.starts_with("saw1 lvl=warn "), "{unsupported}");
        assert!(unsupported.contains("result=unsupported"), "{unsupported}");
        assert!(!unsupported.contains("drv_text="), "{unsupported}");
    }

    #[test]
    fn exit_is_clean_only_after_a_host_close_with_code_zero_or_the_host_kill() {
        assert!(exit_is_clean(true, Some(0), None));
        assert!(exit_is_clean(true, None, Some(9)));
        assert!(!exit_is_clean(true, Some(1), None));
        assert!(!exit_is_clean(true, None, Some(11)));
        assert!(!exit_is_clean(false, Some(0), None));
        assert!(!exit_is_clean(false, None, Some(9)));
    }

    #[test]
    fn driver_exit_is_warn_with_code_signal_and_the_last_stderr_line_unless_clean() {
        let bad = driver_exit(
            &who(),
            None,
            Some(11),
            false,
            Some("panic: index out of range"),
        );
        assert!(
            bad.starts_with("saw1 lvl=warn comp=driver_host ev=driver.exit "),
            "{bad}"
        );
        assert!(bad.contains("signal=11") && !bad.contains("code="), "{bad}");
        assert!(
            bad.contains("drv_text=\"panic: index out of range\""),
            "{bad}"
        );
        let clean = driver_exit(&who(), Some(0), None, true, None);
        assert!(clean.starts_with("saw1 lvl=info "), "{clean}");
        assert!(
            clean.contains("code=0") && !clean.contains("drv_text="),
            "{clean}"
        );
    }

    #[test]
    fn driver_exit_text_is_bounded_and_made_printable() {
        let long = format!("{}\u{1b}[31m", "x".repeat(400));
        let line = driver_exit(&who(), Some(1), None, false, Some(&long));
        let text = line.split("drv_text=").nth(1).unwrap_or_default();
        assert!(
            text.len() <= sawbones_telemetry::MAX_VALUE_BYTES + 2,
            "{}",
            text.len()
        );
        assert!(!line.contains('\u{1b}'));
    }

    #[test]
    fn driver_start_failed_names_the_step_and_works_without_a_process() {
        let line = driver_start_failed(
            "brain0",
            "brain",
            Some((4242, 3)),
            "describe",
            "the manifest is not the admitted one",
            8,
            None,
        );
        assert!(
            line.starts_with("saw1 lvl=warn comp=driver_host ev=driver.start.failed "),
            "{line}"
        );
        for part in ["pid=4242", "gen=3", "step=describe", "ms=8"] {
            assert!(line.contains(part), "{line}");
        }
        let spawn = driver_start_failed("brain0", "brain", None, "spawn", "no launcher", 1, None);
        assert!(
            spawn.contains("step=spawn") && !spawn.contains("pid="),
            "{spawn}"
        );
    }

    #[test]
    fn instrument_health_shows_the_change_and_warns_on_faulted() {
        let down = instrument_health(
            "brain0",
            "brain",
            Some((4242, 3)),
            HealthState::Ok,
            HealthState::Faulted,
            3,
            "serving",
        );
        assert!(
            down.starts_with("saw1 lvl=warn comp=driver_host ev=instrument.health "),
            "{down}"
        );
        assert!(
            down.contains("from=ok to=faulted n=3 state=serving"),
            "{down}"
        );
        let up = instrument_health(
            "brain0",
            "brain",
            None,
            HealthState::Faulted,
            HealthState::Ok,
            0,
            "serving",
        );
        assert!(up.starts_with("saw1 lvl=info "), "{up}");
        assert!(
            up.contains("from=faulted to=ok") && !up.contains("pid="),
            "{up}"
        );
    }
}
