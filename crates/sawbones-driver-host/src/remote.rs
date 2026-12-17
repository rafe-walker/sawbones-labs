//! [`RemoteInstrument`]: a driver process behind `Instrument` and
//! `Configurable`, so the existing synchronous host loop uses it unchanged.
//!
//! The life of one process: spawn from the sealed copy through the launcher,
//! `hello`, the stage-2 check, `describe` (byte for byte), `probe`, `open`.
//! Any fault (a missed deadline, a malformed frame, a frame over the limit, a
//! reply to an unknown id, an exit, three refused writes) counts against
//! health, kills the process, and schedules a restart after the back-off
//! (1 s doubling to 30 s by default, as the host's reopen back-off does).
//! Counters carry over to the new process. A restarted driver must give the
//! identity pinned at first open, or the instrument is withheld.

use std::collections::{BTreeMap, VecDeque};
use std::sync::Arc;
use std::time::{Duration, Instant};

use sawbones_driver_protocol::{
    LinkRequest, LinkResult, LinkSpec, ProbeResult, Reply, Request, Version, WireError,
    PROTOCOL_MAJOR, SYSFS_ABSENT,
};
use sawbones_instrument::HealthState;
use sawbones_instrument::{
    Clock, ConfigChange, ConfigEffect, ConfigOutcome, Configurable, Health, HealthCounters,
    Identity, Instrument, InstrumentError, InstrumentKind, SystemClock,
};
use sawbones_reading::{Ident, Observation, WorldText};

use crate::admit::AdmittedDriver;
use crate::broker::{LinkSet, WriteCheck};
use crate::config::{Limits, SpawnSpec};
use crate::logline::{self, LinkCall, ProcId};
use crate::process::{CallError, DriverProcess, Inbound, LogRing, Stats, StatsSnapshot};

/// Everything a [`RemoteInstrument`] needs.
pub struct RemoteConfig {
    /// The daemon's name for the instrument.
    pub id: Ident,
    /// What kind of instrument it is.
    pub kind: InstrumentKind,
    /// The admitted driver.
    pub driver: Arc<AdmittedDriver>,
    /// How to start it.
    pub spawn: SpawnSpec,
    /// The links the host holds for it.
    pub links: LinkSet,
    /// Operator settings passed at `open`.
    pub settings: BTreeMap<String, String>,
    /// The bounds.
    pub limits: Limits,
    /// The safety table for writes.
    pub write_check: Box<dyn WriteCheck>,
    /// The time source for health.
    pub clock: Arc<dyn Clock>,
    /// Ask the driver to stream observations after `open` (the `subscribe`
    /// verb) instead of answering `read` for each poll: a listen-only stream
    /// such as the radar's (#534 step 5). `None`: the driver is polled.
    pub subscribe: Option<SubscribeSpec>,
}

/// What to ask a driver to stream (the `subscribe` verb).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SubscribeSpec {
    /// The channels to stream (the part of the source id after the
    /// instrument id).
    pub channels: Vec<Ident>,
    /// Most observations per second per channel.
    pub max_rate_hz: u32,
}

/// What the driver's own counters said at the last poll of a subscribed
/// instrument, to tell what changed since.
#[derive(Debug, Clone, Copy, Default)]
struct SubSeen {
    timeouts: u64,
    malformed: u64,
}

impl RemoteConfig {
    /// A configuration with default limits, no settings, no writes allowed
    /// and the system clock.
    pub fn new(
        id: Ident,
        kind: InstrumentKind,
        driver: Arc<AdmittedDriver>,
        spawn: SpawnSpec,
        links: LinkSet,
    ) -> Self {
        Self {
            id,
            kind,
            driver,
            spawn,
            links,
            settings: BTreeMap::new(),
            limits: Limits::default(),
            write_check: Box::new(crate::broker::DenyAllWrites),
            clock: Arc::new(SystemClock),
            subscribe: None,
        }
    }
}

/// Where the driver is in its life, for the inventory.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum RemoteState {
    /// Not started yet.
    Starting,
    /// Running and open.
    Serving,
    /// Down, to be restarted after the back-off.
    Restarting,
    /// Not restarted: a refusal that retrying cannot fix.
    Withheld(String),
    /// Closed by the host.
    Closed,
}

/// What a version swap needs: the new admitted driver, how to start it, and
/// the write table that goes with it.
pub struct SwapTo {
    /// The newly admitted driver (hash checked, sealed copy made).
    pub driver: Arc<AdmittedDriver>,
    /// How to start it.
    pub spawn: SpawnSpec,
    /// The safety table for its writes.
    pub write_check: Box<dyn WriteCheck>,
}

/// Why a version swap did not happen. The old driver is still the one
/// serving, with its link.
#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
pub enum SwapError {
    /// The instrument was closed.
    #[error("the instrument is closed")]
    Closed,
    /// The new executable is another driver, not another version.
    #[error("the new driver has another name than the one it replaces")]
    OtherDriver,
    /// The new driver did not get through start-up (`hello`, `describe`,
    /// `probe`, `open`).
    #[error("the new driver did not start: {0}")]
    Start(String),
    /// The new driver opened as another instrument than the pinned one.
    #[error("the new driver opened as another instrument than the pinned one")]
    IdentityDiffers,
}

/// Why a start failed.
#[derive(Debug)]
enum StartError {
    Spawn(std::io::Error),
    Call(CallError),
    /// The driver answered `hello` as another driver or version, or with a
    /// protocol major we do not speak.
    WrongDriver,
    /// `describe` was not the admitted manifest, byte for byte.
    ManifestDiffers,
    /// No second seccomp filter after `hello`.
    NoStage2,
    /// `probe` did not say present.
    Probe(ProbeResult, Option<String>),
    /// The driver answered with an error.
    Driver(WireError),
    /// A reply of the wrong kind.
    WrongReply,
    /// `open` gave another instrument id than the one asked for.
    WrongInstrument,
}

/// The start-up step in progress, for the log line of a failure.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum StartStep {
    Hello,
    Stage2,
    Describe,
    Probe,
    Open,
}

impl StartStep {
    /// The word the log line carries.
    fn word(self) -> &'static str {
        match self {
            StartStep::Hello => "hello",
            StartStep::Stage2 => "stage2",
            StartStep::Describe => "describe",
            StartStep::Probe => "probe",
            StartStep::Open => "open",
        }
    }
}

/// Where start-up is, and since when.
struct StartProgress {
    step: StartStep,
    began: Instant,
}

impl StartProgress {
    fn new() -> Self {
        Self {
            step: StartStep::Hello,
            began: Instant::now(),
        }
    }

    /// Enters `step`; its clock starts now.
    fn enter(&mut self, step: StartStep) {
        self.step = step;
        self.began = Instant::now();
    }

    /// Milliseconds in the current step.
    fn ms(&self) -> u64 {
        millis(self.began.elapsed())
    }
}

/// Whole milliseconds, saturating.
fn millis(d: Duration) -> u64 {
    u64::try_from(d.as_millis()).unwrap_or(u64::MAX)
}

/// The driver's own words for a failed start, if the error carries any
/// (outside text: it goes only in `drv_text`).
fn start_failure_text(e: &StartError) -> Option<&str> {
    match e {
        StartError::Probe(_, reason) => reason.as_deref(),
        _ => None,
    }
}

impl StartError {
    /// A refusal that no retry will fix.
    fn permanent(&self) -> Option<String> {
        match self {
            StartError::WrongDriver => Some("the driver is not the admitted one".into()),
            StartError::ManifestDiffers => {
                Some("the driver's manifest is not the admitted one".into())
            }
            StartError::NoStage2 => Some("the driver did not install its second sandbox".into()),
            // Three refused writes between hello and open: the driver is
            // misbehaving, and a restart would only repeat it.
            StartError::Call(CallError::TooManyRefusals) => {
                Some("three writes were refused during start-up".into())
            }
            StartError::Probe(ProbeResult::Unsupported, _) => {
                Some("the driver does not support this instrument".into())
            }
            StartError::WrongInstrument => Some("the driver opened another instrument".into()),
            _ => None,
        }
    }

    fn into_error(self) -> InstrumentError {
        let refused = |why: &str| InstrumentError::Rejected(WorldText::new(why, 160));
        match self {
            StartError::Spawn(e) => {
                // The error is ours or the spawner's fixed refusal text,
                // never the driver's; still bounded.
                InstrumentError::Io(format!(
                    "cannot start the driver: {}",
                    bounded(&e.to_string(), 160)
                ))
            }
            StartError::Call(c) => call_error(&c),
            StartError::Probe(ProbeResult::Absent, reason) => InstrumentError::Absent(bounded(
                reason.as_deref().unwrap_or("probe found nothing"),
                160,
            )),
            StartError::Driver(e) => e.into(),
            other => match other.permanent() {
                Some(why) => refused(&why),
                None => InstrumentError::Malformed(WorldText::new("unexpected reply", 64)),
            },
        }
    }
}

impl From<CallError> for StartError {
    fn from(e: CallError) -> Self {
        StartError::Call(e)
    }
}

/// `text` cut to at most `max` bytes at a character boundary. Outside text:
/// it stays data, and is only ever put in an error message.
///
/// Control and non-printable characters become `?`, as in the daemon's
/// `bounded_line` (#634).
pub(crate) fn bounded(text: &str, max: usize) -> String {
    let mut end = text.len().min(max);
    while !text.is_char_boundary(end) {
        end -= 1;
    }
    text[..end]
        .chars()
        .map(|c| {
            if c.is_ascii_graphic() || c == ' ' {
                c
            } else {
                '?'
            }
        })
        .collect()
}

/// The most the host tick waits for a dead driver's last stderr line.
const EXIT_DETAIL_WAIT_MS: u64 = 50;

fn call_error(e: &CallError) -> InstrumentError {
    match e {
        CallError::Timeout { waited_ms } => InstrumentError::Timeout {
            waited_ms: *waited_ms,
        },
        CallError::Exited => InstrumentError::Io("the driver exited".into()),
        CallError::QueueFull => InstrumentError::Io("the queue to the driver is full".into()),
        CallError::Fault(why) => InstrumentError::Malformed(WorldText::new(why, 160)),
        CallError::TooManyRefusals => InstrumentError::Rejected(WorldText::new(
            "three writes were refused: the instrument is withheld",
            160,
        )),
    }
}

/// Why a start failed, in the host's own words (never the driver's), for the
/// log line of the kill that follows.
fn start_failure(e: &StartError) -> &'static str {
    match e {
        StartError::Spawn(_) => "the process could not be spawned",
        StartError::Call(CallError::Timeout { .. }) => "a start-up call missed its deadline",
        StartError::Call(CallError::Exited) => "the driver exited during start-up",
        StartError::Call(CallError::TooManyRefusals) => "three writes were refused",
        StartError::Call(_) => "a start-up call failed",
        StartError::WrongDriver => "the driver is not the admitted one",
        StartError::ManifestDiffers => "the manifest is not the admitted one",
        StartError::NoStage2 => "no second sandbox",
        StartError::Probe(result, _) => logline::probe_failed_reason(result),
        StartError::Driver(_) => "the driver answered with an error",
        StartError::WrongReply => "a reply of the wrong kind",
        StartError::WrongInstrument => "the driver opened another instrument",
    }
}

/// The word for a driver state, as logged.
fn state_word(state: &RemoteState) -> &'static str {
    match state {
        RemoteState::Starting => "starting",
        RemoteState::Serving => "serving",
        RemoteState::Restarting => "restarting",
        RemoteState::Withheld(_) => "withheld",
        RemoteState::Closed => "closed",
    }
}

/// What the log lines of link calls remember between calls.
#[derive(Debug, Default)]
struct LinkNotes {
    /// The reason of the last refused link call, for the withhold text.
    last_refusal: Option<String>,
    /// The link failures already logged for this process (capped).
    failed: logline::FailSeen,
}

/// Prints one line (the caller built it with [`logline`]) for instrument
/// `inst`.
///
/// The single choke point of every driver-host line. The level filter
/// (`SAW_LOG`, read once) is asked first, so a line that is filtered out does
/// not spend the instrument's budget; then the instrument-wide budget
/// ([`logline::InstBudget`]) is asked, so a driver that crash loops cannot
/// flood the journal. The budget lock is not held while writing. The write is
/// the telemetry crate's: one write per line, with the journal priority prefix
/// when stderr is the journal, and no panic if stderr is closed.
pub(crate) fn emit(inst: &str, line: &str) {
    if !sawbones_telemetry::line_enabled(sawbones_telemetry::global_filter(), line) {
        return;
    }
    for out in logline::budgeted_lines(inst, line, Instant::now()) {
        sawbones_telemetry::write_line(&out);
    }
}

/// Logs that `proc` is about to be killed, and why.
fn log_kill(
    inst: &Ident,
    drv: &str,
    proc: &DriverProcess,
    reason: &str,
    ms: Option<u64>,
    drv_text: Option<&str>,
) {
    let who = ProcId {
        inst: inst.as_str(),
        drv,
        pid: proc.pid(),
        generation: proc.log_generation(),
    };
    emit(
        who.inst,
        &logline::driver_killed(&who, reason, ms, drv_text),
    );
}

/// Everything an exchange needs besides the process.
struct Parts<'a> {
    links: &'a mut LinkSet,
    driver: &'a AdmittedDriver,
    check: &'a dyn WriteCheck,
    stats: &'a Stats,
    pending: &'a mut VecDeque<Observation>,
    refusals: &'a mut u32,
    limits: &'a Limits,
    id: &'a Ident,
    notes: &'a mut LinkNotes,
}

/// Whether an observation passes the admitted manifest: the channel is
/// declared (as `<instrument>/<channel>`), the quantity and unit are the
/// declared ones, the value is inside the declared range and the text is
/// bounded.
fn observation_ok(driver: &AdmittedDriver, id: &Ident, o: &Observation) -> bool {
    let Some(channel) = o
        .source_id
        .as_str()
        .strip_prefix(id.as_str())
        .and_then(|r| r.strip_prefix('/'))
    else {
        return false;
    };
    let Some(decl) = driver.manifest.channel(channel) else {
        return false;
    };
    if !decl.accepts(&o.quantity, o.unit.as_ref(), o.value.as_f64()) {
        return false;
    }
    o.provenance.broker.len() <= sawbones_instrument::RAW_TEXT_MAX_BYTES
}

enum Step {
    Idle,
    Reply(u64, Reply),
}

/// Files one inbound item: observations and link calls are handled here.
fn service_one(
    proc: &mut DriverProcess,
    p: &mut Parts<'_>,
    wait: Duration,
    running_invoke: Option<u64>,
) -> Result<Step, CallError> {
    use sawbones_driver_protocol::DriverFrame as F;
    let Some(item) = proc.recv(wait) else {
        return Ok(Step::Idle);
    };
    match item {
        Inbound::Eof => Err(CallError::Exited),
        Inbound::Fault(why) => Err(CallError::Fault(why)),
        Inbound::Frame(frame) => match *frame {
            F::Reply { id, body } => Ok(Step::Reply(id, body)),
            F::Bye { .. } => Err(CallError::Exited),
            F::Log { .. } => Ok(Step::Idle),
            F::Observations { observations } => {
                for o in observations {
                    if observation_ok(p.driver, p.id, &o)
                        && p.pending.len() < p.limits.pending_observations
                    {
                        p.pending.push_back(o);
                    } else {
                        Stats::bump(&p.stats.dropped_observations);
                    }
                }
                Ok(Step::Idle)
            }
            F::LinkCall {
                call,
                link,
                invoke,
                request,
            } => {
                let (result, refused) = p.links.handle_call(
                    &p.driver.manifest,
                    p.check,
                    running_invoke,
                    &link,
                    invoke,
                    &request,
                );
                let errno = p.links.take_errno();
                let (verb, path) = match &request {
                    LinkRequest::Write { frame, .. } => ("write", frame.as_str()),
                    LinkRequest::ReadSysfs { attribute } => ("read_sysfs", attribute.as_str()),
                    LinkRequest::RunCommand { command, .. } => ("run_command", command.as_str()),
                };
                let who = ProcId {
                    inst: p.id.as_str(),
                    drv: &p.driver.name,
                    pid: proc.pid(),
                    generation: proc.log_generation(),
                };
                let what = LinkCall {
                    req: call,
                    link: &link,
                    verb,
                    path,
                };
                if refused {
                    Stats::bump(&p.stats.refused_writes);
                    *p.refusals += 1;
                }
                match &result {
                    LinkResult::Refused { reason } => {
                        emit(
                            who.inst,
                            &logline::link_refused(&who, &what, errno, reason, *p.refusals),
                        );
                        if *p.refusals >= 3 {
                            emit(
                                who.inst,
                                &logline::instrument_withheld(
                                    &who,
                                    &what,
                                    errno,
                                    reason,
                                    *p.refusals,
                                ),
                            );
                        }
                        p.notes.last_refusal = Some(reason.clone());
                    }
                    // A missing attribute is an answer, not a problem.
                    LinkResult::Failed { reason } if reason != SYSFS_ABSENT => {
                        // Each distinct failure is logged once per process, up to
                        // a cap, so a driver polling a failing link cannot
                        // write a line per poll.
                        let key = format!("{link}|{verb}|{path}|{reason}");
                        match p.notes.failed.admit(who.generation, &key) {
                            logline::FailVerdict::Log => {
                                emit(who.inst, &logline::link_failed(&who, &what, reason));
                            }
                            logline::FailVerdict::LogCapReached => {
                                emit(who.inst, &logline::link_failed(&who, &what, reason));
                                emit(who.inst, &logline::link_failed_suppressed(&who));
                            }
                            logline::FailVerdict::Quiet => {}
                        }
                    }
                    _ => {}
                }

                // A full queue means the driver is not reading; it will miss
                // its own deadline.
                let _ = proc.send_link_result(call, result);
                if *p.refusals >= 3 {
                    Err(CallError::TooManyRefusals)
                } else {
                    Ok(Step::Idle)
                }
            }
        },
    }
}

/// Sends a request and waits for its reply, forwarding link bytes and
/// serving link calls meanwhile.
fn exchange(
    proc: &mut DriverProcess,
    p: &mut Parts<'_>,
    body: Request,
    deadline: Duration,
    bind_invoke: bool,
) -> Result<Reply, CallError> {
    let id = proc.send_request(body, deadline)?;
    let running = bind_invoke.then_some(id);
    let end = Instant::now() + deadline;
    loop {
        let pumped = p.links.pump();
        Stats::bump_by(&p.stats.link_errors, pumped.errors);
        for (name, data) in pumped.data {
            proc.send_link_data(&name, &data);
        }
        let now = Instant::now();
        if now >= end {
            return Err(CallError::Timeout {
                waited_ms: u64::try_from(deadline.as_millis()).unwrap_or(u64::MAX),
            });
        }
        let slice = (end - now).min(Duration::from_millis(2));
        if let Step::Reply(rid, body) = service_one(proc, p, slice, running)? {
            return if rid == id {
                Ok(body)
            } else {
                Err(CallError::Fault("reply to an unknown request id".into()))
            };
        }
    }
}

/// Closes a process that has been replaced, with no links: it gets the close
/// deadline, then is killed. Whatever it asks for meanwhile is refused (it has
/// no link), so it never shares one with its successor.
fn retire(
    mut proc: DriverProcess,
    driver: &AdmittedDriver,
    check: &dyn WriteCheck,
    limits: &Limits,
    stats: &Stats,
    id: &Ident,
) {
    let mut links = LinkSet::new();
    let mut pending = VecDeque::new();
    let mut refusals = 0u32;
    let mut notes = LinkNotes::default();
    let mut parts = Parts {
        links: &mut links,
        driver,
        check,
        stats,
        pending: &mut pending,
        refusals: &mut refusals,
        limits,
        id,
        notes: &mut notes,
    };
    let began = Instant::now();
    let answered = exchange(
        &mut proc,
        &mut parts,
        Request::Close {},
        limits.close_deadline,
        false,
    )
    .is_ok();
    if answered {
        proc.note_closed_by_host();
    }
    let who = ProcId {
        inst: id.as_str(),
        drv: &driver.name,
        pid: proc.pid(),
        generation: proc.log_generation(),
    };
    emit(
        who.inst,
        &logline::driver_close(&who, millis(began.elapsed())),
    );
    log_kill(
        id,
        &driver.name,
        &proc,
        "replaced by a new version",
        None,
        None,
    );
    proc.kill();
}

/// A driver as an [`Instrument`] and [`Configurable`].
pub struct RemoteInstrument {
    id: Ident,
    kind: InstrumentKind,
    driver: Arc<AdmittedDriver>,
    spawn: SpawnSpec,
    links: LinkSet,
    settings: BTreeMap<String, String>,
    limits: Limits,
    check: Box<dyn WriteCheck>,
    clock: Arc<dyn Clock>,
    counters: HealthCounters,
    stats: Arc<Stats>,
    log: Arc<LogRing>,
    proc: Option<DriverProcess>,
    identity: Option<Identity>,
    pinned: Option<Identity>,
    refused: Option<Identity>,
    pending: VecDeque<Observation>,
    dial: Option<ConfigEffect>,
    /// Whether the dial is on a current function, known only when `dial` is.
    dial_current: Option<bool>,
    refusals: u32,
    notes: LinkNotes,
    withheld: Option<String>,
    closed: bool,
    backoff: Duration,
    not_before: Option<Instant>,
    subscribe: Option<SubscribeSpec>,
    sub_seen: SubSeen,
    /// When the last observation of a subscribed instrument arrived (or it
    /// was started), for the wait a timeout reports.
    last_heard: Instant,
    /// The health state last logged, for `instrument.health` on change only.
    last_health: HealthState,
    /// When the instrument was opened, until `driver.ready` is logged.
    ready_since: Option<Instant>,
}

impl RemoteInstrument {
    /// Builds the instrument. Nothing is started until the host calls
    /// `identify`, as with any reader.
    pub fn new(config: RemoteConfig) -> Result<Self, InstrumentError> {
        sawbones_instrument::vocab::check_instrument_id(&config.id)?;
        let backoff = config.limits.restart_floor;
        Ok(Self {
            id: config.id,
            kind: config.kind,
            driver: config.driver,
            spawn: config.spawn,
            links: config.links,
            settings: config.settings,
            limits: config.limits,
            check: config.write_check,
            clock: config.clock,
            counters: HealthCounters::new(),
            stats: Arc::new(Stats::default()),
            log: Arc::new(LogRing::default()),
            proc: None,
            identity: None,
            pinned: None,
            refused: None,
            pending: VecDeque::new(),
            dial: None,
            dial_current: None,
            refusals: 0,
            notes: LinkNotes::default(),
            withheld: None,
            closed: false,
            backoff,
            not_before: None,
            subscribe: config.subscribe,
            sub_seen: SubSeen::default(),
            last_heard: Instant::now(),
            last_health: HealthState::Absent,
            ready_since: None,
        })
    }

    /// The counters that outlive any one process.
    pub fn stats(&self) -> StatsSnapshot {
        self.stats.snapshot()
    }

    /// Where the driver is in its life.
    pub fn state(&self) -> RemoteState {
        if self.closed {
            RemoteState::Closed
        } else if let Some(why) = &self.withheld {
            RemoteState::Withheld(why.clone())
        } else if self.proc.is_some() {
            RemoteState::Serving
        } else if self.not_before.is_some() {
            RemoteState::Restarting
        } else {
            RemoteState::Starting
        }
    }

    /// The effect class of the function the dial was on at the last
    /// successful read (#586). With a dial table for the family (the SCPI
    /// meters), the function is the daemon's own parse of the raw reply it
    /// forwarded on the link, and the driver's reported function must agree
    /// with it. `None` when the driver did not report one, the last read
    /// failed, the daemon saw no readable reply, the two disagree, or the
    /// name is not a value of the manifest's `function` setting: unknown,
    /// which the host treats as the most restricted case. A family with no
    /// dial table has only the driver's word, classed by the admitted
    /// manifest (never by the driver's own word for a class).
    pub fn dial_effect(&self) -> Option<ConfigEffect> {
        self.dial
    }

    /// Whether the dial was on a current function (`curr_dc`, `curr_ac`) at
    /// the last successful read, on the same terms as [`Self::dial_effect`]:
    /// `None` whenever that is unknown.
    pub fn on_current_function(&self) -> Option<bool> {
        self.dial_current
    }

    /// The running process id, if any.
    pub fn pid(&self) -> Option<u32> {
        self.proc.as_ref().map(DriverProcess::pid)
    }

    /// The driver's stderr and log lines: outside text, data and never
    /// instructions.
    pub fn log_lines(&self) -> Vec<String> {
        self.log.lines()
    }

    /// Asks the driver to stop within the close deadline, then kills it.
    /// The instrument serves nothing afterwards.
    pub fn close(&mut self) {
        if self.closed {
            return;
        }
        if self.proc.is_some() {
            let deadline = self.limits.close_deadline;
            let began = Instant::now();
            let answered = self.rpc(Request::Close {}, deadline, false).is_ok();
            if let Some(proc) = self.proc.as_mut() {
                if answered {
                    proc.note_closed_by_host();
                }
                let who = ProcId {
                    inst: self.id.as_str(),
                    drv: &self.driver.name,
                    pid: proc.pid(),
                    generation: proc.log_generation(),
                };
                emit(
                    who.inst,
                    &logline::driver_close(&who, millis(began.elapsed())),
                );
            }
        }
        self.ready_since = None;
        if let Some(mut proc) = self.proc.take() {
            self.log_kill(&proc, "closed by the host", None, None);
            proc.kill();
        }
        self.closed = true;
    }

    /// Detaches the instrument: close, then drop.
    pub fn detach(mut self) {
        self.close();
    }

    /// The admitted driver this instrument runs: its name, version and the
    /// hashes the signed configuration named.
    pub fn driver(&self) -> &AdmittedDriver {
        &self.driver
    }

    /// Swaps in a new version of the same driver, without two processes ever
    /// sharing the link (`docs/driver-contract.md`, section 5).
    ///
    /// The old process stops getting link data and link calls at once (it is
    /// not served from here on); the new one is started, goes through
    /// `hello`, `describe`, `probe` and `open` with the one link set, and
    /// must give the identity pinned at the first open. Only then is the old
    /// process closed with the close deadline and killed. If the new one
    /// fails at any step, it is killed and the old one is put back exactly as
    /// it was: it is given the link again and the error says why.
    ///
    /// # Errors
    ///
    /// [`SwapError`]; nothing has changed then.
    pub fn swap(&mut self, to: SwapTo) -> Result<(), SwapError> {
        if self.closed {
            return Err(SwapError::Closed);
        }
        if to.driver.name != self.driver.name {
            return Err(SwapError::OtherDriver);
        }
        // From here the old process is out of the loop: nothing reads its
        // frames, and no link data or link call reaches it.
        let old_proc = self.proc.take();
        let old_driver = std::mem::replace(&mut self.driver, to.driver);
        let old_spawn = std::mem::replace(&mut self.spawn, to.spawn);
        let old_check = std::mem::replace(&mut self.check, to.write_check);
        let old_pending = std::mem::take(&mut self.pending);
        let old_refusals = std::mem::take(&mut self.refusals);
        let old_notes = std::mem::take(&mut self.notes);
        let old_withheld = self.withheld.take();
        let old_not_before = self.not_before.take();
        let old_identity = self.identity.take();
        let outcome = match self.start() {
            Ok((proc, identity)) => match &self.pinned {
                Some(first) if !first.same_instrument(&identity) => {
                    let mut proc = proc;
                    self.log_kill(
                        &proc,
                        "swap: the new version opened as another instrument",
                        None,
                        None,
                    );
                    proc.kill();
                    Err(SwapError::IdentityDiffers)
                }
                _ => Ok((proc, identity)),
            },
            Err(e) => Err(SwapError::Start(e.into_error().to_string())),
        };
        match outcome {
            Ok((proc, identity)) => {
                if self.pinned.is_none() {
                    self.pinned = Some(identity.clone());
                }
                self.proc = Some(proc);
                self.identity = Some(identity);
                self.ready_since = Some(Instant::now());
                self.backoff = self.limits.restart_floor;
                if let Some(old) = old_proc {
                    retire(
                        old,
                        &old_driver,
                        old_check.as_ref(),
                        &self.limits,
                        &self.stats,
                        &self.id,
                    );
                }
                Ok(())
            }
            Err(e) => {
                // Put the old one back as it was.
                self.driver = old_driver;
                self.spawn = old_spawn;
                self.check = old_check;
                self.pending = old_pending;
                self.refusals = old_refusals;
                self.notes = old_notes;
                self.withheld = old_withheld;
                self.not_before = old_not_before;
                self.identity = old_identity;
                self.proc = old_proc;
                Err(e)
            }
        }
    }

    /// Asks the driver to stream these channels at most `max_rate_hz` times a
    /// second. The observations are checked against the manifest and arrive
    /// with the next polls.
    pub fn subscribe(
        &mut self,
        channels: Vec<Ident>,
        max_rate_hz: u32,
    ) -> Result<(), InstrumentError> {
        self.ensure_running()?;
        let deadline = self.limits.request_deadline;
        match self.rpc(
            Request::Subscribe {
                channels,
                max_rate_hz,
            },
            deadline,
            false,
        ) {
            Ok(Reply::Subscribe {}) => Ok(()),
            Ok(Reply::Error { error }) => Err(error.into()),
            Ok(_) => Err(self.fail(CallError::Fault("wrong reply to subscribe".into()))),
            Err(e) => Err(self.fail(e)),
        }
    }

    /// One poll of a streaming driver (`subscribe`, #534 step 5). The driver
    /// sends `observations` events as it decodes the bytes the daemon reads
    /// from the link, and each one has been checked against the manifest when
    /// it arrived. What a poll returns is the newest observation of each
    /// channel since the last poll.
    ///
    /// With none, the poll says what a listen-only reader says. The driver's
    /// own counters (`health`) tell whether its decoder timed out (silence
    /// after frames) or only rejected frames (noise), and the daemon's own
    /// read of the link tells whether the port is gone; nothing at all is a
    /// quiet poll. These are errors of the line, never of the process: they
    /// are counted and returned, and the driver is not killed for them (a
    /// silent radar keeps its reader and serves again when frames do).
    fn poll_subscribed(&mut self) -> Result<Vec<Observation>, InstrumentError> {
        self.ensure_running()?;
        if let Err(e) = self.drain_events() {
            return Err(self.fail(e));
        }
        let deadline = self.limits.request_deadline;
        let health = match self.rpc(Request::Health {}, deadline, false) {
            Ok(Reply::Health { health }) => health,
            Ok(Reply::Error { error }) => return Err(self.driver_error(error.into())),
            Ok(_) => return Err(self.fail(CallError::Fault("wrong reply to health".into()))),
            Err(e) => return Err(self.fail(e)),
        };
        let failure = self.links.take_link_failure();
        // The newest observation of each channel: a stream is served at the
        // poll's rate, as a polled reader serves its latest report.
        let mut kept: Vec<Observation> = Vec::new();
        for o in self.pending.drain(..) {
            match kept.iter_mut().find(|k| k.source_id == o.source_id) {
                Some(slot) => *slot = o,
                None => kept.push(o),
            }
        }
        let timeouts = health.timeouts.saturating_sub(self.sub_seen.timeouts);
        let malformed = health.malformed.saturating_sub(self.sub_seen.malformed);
        self.sub_seen = SubSeen {
            timeouts: health.timeouts,
            malformed: health.malformed,
        };
        if !kept.is_empty() {
            // The time of receipt is the host's, never the driver's.
            let received = self.clock.now();
            for o in &mut kept {
                o.received_at = received;
            }
            self.last_heard = Instant::now();
            self.counters.record_ok(self.clock.now());
            self.backoff = self.limits.restart_floor;
            return Ok(kept);
        }
        let err = if let Some(absent) = failure {
            if absent {
                InstrumentError::Absent("the port went away".into())
            } else {
                InstrumentError::Io("a link read failed".into())
            }
        } else if malformed > 0 {
            InstrumentError::Malformed(WorldText::new(
                "the driver's decoder rejected frames and decoded none",
                96,
            ))
        } else if timeouts > 0 {
            InstrumentError::Timeout {
                waited_ms: u64::try_from(self.last_heard.elapsed().as_millis()).unwrap_or(u64::MAX),
            }
        } else {
            // Nothing heard and nothing wrong: a quiet line.
            self.counters.record_quiet();
            return Ok(Vec::new());
        };
        self.counters.record_error(&err);
        Err(err)
    }

    /// The process id and generation, when a process is running.
    fn proc_ids(&self) -> Option<(u32, u64)> {
        self.proc.as_ref().map(|p| (p.pid(), p.log_generation()))
    }

    /// Logs `driver.ready` at the first successful poll after an open, and
    /// any change of health.
    fn note_poll(&mut self, result: &Result<Vec<Observation>, InstrumentError>) {
        if matches!(result, Ok(kept) if !kept.is_empty()) {
            if let (Some(since), Some(proc)) = (self.ready_since.take(), self.proc.as_ref()) {
                let who = ProcId {
                    inst: self.id.as_str(),
                    drv: &self.driver.name,
                    pid: proc.pid(),
                    generation: proc.log_generation(),
                };
                emit(
                    who.inst,
                    &logline::driver_ready(&who, millis(since.elapsed())),
                );
            }
        }
        self.note_health();
    }

    /// Logs `instrument.health` when the health state differs from the one
    /// last logged; never per poll.
    fn note_health(&mut self) {
        let health = self.counters.health();
        if health.state == self.last_health {
            return;
        }
        emit(
            self.id.as_str(),
            &logline::instrument_health(
                self.id.as_str(),
                &self.driver.name,
                self.proc_ids(),
                self.last_health,
                health.state,
                health.consecutive_failures,
                state_word(&self.state()),
            ),
        );
        self.last_health = health.state;
    }

    fn poll_once(&mut self) -> Result<Vec<Observation>, InstrumentError> {
        // Unknown until a read succeeds: a failed poll never leaves an old
        // dial position standing.
        self.dial = None;
        self.dial_current = None;
        if self.subscribe.is_some() {
            return self.poll_subscribed();
        }
        self.ensure_running()?;
        // Only a FUNC? exchange that starts after this point counts (#586).
        // The reset comes before the drain, so a FUNC? the drain lets the
        // driver write is still this poll's, and an old reply is not.
        self.links.reset_dial();
        if let Err(e) = self.drain_events() {
            return Err(self.fail(e));
        }
        let deadline = self.limits.request_deadline;
        let reply = match self.rpc(Request::Read {}, deadline, false) {
            Ok(r) => r,
            Err(e) => return Err(self.fail(e)),
        };
        match reply {
            Reply::Read { observations, dial } => {
                let disagreed = self.judge_dial(dial.as_deref());
                let mut kept = Vec::with_capacity(observations.len());
                let mut dropped = 0u64;
                for o in observations {
                    if observation_ok(&self.driver, &self.id, &o) {
                        kept.push(o);
                    } else {
                        dropped += 1;
                    }
                }
                kept.extend(self.pending.drain(..));
                // The time of receipt is the host's, never the driver's.
                let received = self.clock.now();
                for o in &mut kept {
                    o.received_at = received;
                }
                if dropped > 0 {
                    self.stats
                        .dropped_observations
                        .fetch_add(dropped, std::sync::atomic::Ordering::Relaxed);
                    let why = InstrumentError::Malformed(WorldText::new(
                        "an observation failed the manifest check and was dropped",
                        96,
                    ));
                    if kept.is_empty() {
                        if disagreed {
                            self.record_dial_disagreement();
                        }
                        return Err(self.driver_error(why));
                    }
                    self.counters.record_partial(self.clock.now(), &why);
                } else {
                    self.counters.record_ok(self.clock.now());
                    self.backoff = self.limits.restart_floor;
                }
                if disagreed {
                    self.record_dial_disagreement();
                }
                Ok(kept)
            }
            Reply::Error { error } => Err(self.driver_error(error.into())),
            _ => Err(self.fail(CallError::Fault("wrong reply to read".into()))),
        }
    }

    fn schedule_restart(&mut self) {
        self.not_before = Some(Instant::now() + self.backoff);
        self.backoff = (self.backoff * 2).min(self.limits.restart_cap);
    }

    /// One exchange with the running process.
    fn rpc(
        &mut self,
        body: Request,
        deadline: Duration,
        bind_invoke: bool,
    ) -> Result<Reply, CallError> {
        let Some(proc) = self.proc.as_mut() else {
            return Err(CallError::Exited);
        };
        let mut parts = Parts {
            links: &mut self.links,
            driver: &self.driver,
            check: self.check.as_ref(),
            stats: &self.stats,
            pending: &mut self.pending,
            refusals: &mut self.refusals,
            limits: &self.limits,
            id: &self.id,
            notes: &mut self.notes,
        };
        exchange(proc, &mut parts, body, deadline, bind_invoke)
    }

    /// Serves what the driver sent between calls: events, link calls.
    fn drain_events(&mut self) -> Result<(), CallError> {
        let Some(proc) = self.proc.as_mut() else {
            return Err(CallError::Exited);
        };
        let mut parts = Parts {
            links: &mut self.links,
            driver: &self.driver,
            check: self.check.as_ref(),
            stats: &self.stats,
            pending: &mut self.pending,
            refusals: &mut self.refusals,
            limits: &self.limits,
            id: &self.id,
            notes: &mut self.notes,
        };
        for _ in 0..64 {
            let pumped = parts.links.pump();
            for (name, data) in pumped.data {
                proc.send_link_data(&name, &data);
            }
            match service_one(proc, &mut parts, Duration::ZERO, None)? {
                Step::Idle => {}
                Step::Reply(..) => {
                    return Err(CallError::Fault("reply with no request".into()));
                }
            }
        }
        Ok(())
    }

    /// A process-level fault: count it, kill the process, schedule the
    /// restart. A driver that earned three refusals stays withheld.
    fn fail(&mut self, e: CallError) -> InstrumentError {
        Stats::bump(&self.stats.crashes);
        let generation = self.proc.as_ref().map(DriverProcess::log_generation);
        if let Some(mut proc) = self.proc.take() {
            let (reason, ms, drv_text) = match &e {
                CallError::TooManyRefusals => ("withheld after three refusals", None, None),
                CallError::Timeout { waited_ms } => ("deadline missed", Some(*waited_ms), None),
                CallError::Exited => ("the driver exited", None, None),
                CallError::QueueFull => ("the queue to the driver is full", None, None),
                CallError::Fault(why) => ("protocol fault", None, Some(why.as_str())),
            };
            self.log_kill(&proc, reason, ms, drv_text);
            proc.kill();
        }
        self.identity = None;
        self.pending.clear();
        if e == CallError::TooManyRefusals {
            self.withheld = Some(match self.notes.last_refusal.as_deref() {
                Some(r) => format!("three writes were refused (last: {})", bounded(r, 80)),
                None => "three writes were refused".into(),
            });
        } else {
            self.schedule_restart();
        }
        let err = match &e {
            // Say what the driver last wrote to stderr: outside text, bounded.
            CallError::Exited => InstrumentError::Io(self.exit_detail(generation)),
            // For a streaming driver a timeout means silence on the line (the
            // host holds the radar as silent, and keeps its reader). A driver
            // that missed its deadline is something else: a fault.
            CallError::Timeout { .. } if self.subscribe.is_some() => {
                InstrumentError::Io("the driver did not answer in time".into())
            }
            CallError::TooManyRefusals => InstrumentError::Rejected(WorldText::new(
                &logline::withheld_text(self.notes.last_refusal.as_deref()),
                160,
            )),
            other => call_error(other),
        };
        self.counters.record_error(&err);
        err
    }

    /// Logs that `proc` is about to be killed, and why.
    fn log_kill(
        &self,
        proc: &DriverProcess,
        reason: &str,
        ms: Option<u64>,
        drv_text: Option<&str>,
    ) {
        log_kill(&self.id, &self.driver.name, proc, reason, ms, drv_text);
    }

    /// "the driver exited", with the last line that process wrote to stderr.
    /// This runs inside the host tick, which serves every instrument on one
    /// thread, so it waits at most 50 ms, and only until that process's
    /// stderr reaches end of file. A line of an earlier process never counts.
    fn exit_detail(&self, generation: Option<u64>) -> String {
        let wait = Duration::from_millis(EXIT_DETAIL_WAIT_MS);
        match generation.and_then(|g| self.log.last_line_of(g, wait)) {
            Some(line) => format!("the driver exited: {}", bounded(&line, 120)),
            None => "the driver exited".to_owned(),
        }
    }

    /// A refusal that no retry will fix: kill the process and keep the
    /// instrument withheld.
    fn withhold(&mut self, why: String) -> InstrumentError {
        if let Some(mut proc) = self.proc.take() {
            self.log_kill(&proc, &format!("withheld: {why}"), None, None);
            proc.kill();
        }
        self.identity = None;
        self.withheld = Some(why.clone());
        let err = InstrumentError::Rejected(WorldText::new(&why, 160));
        self.counters.record_error(&err);
        err
    }

    fn ensure_running(&mut self) -> Result<(), InstrumentError> {
        if self.closed {
            return Err(InstrumentError::Io("the instrument is detached".into()));
        }
        if let Some(why) = &self.withheld {
            let err = InstrumentError::Rejected(WorldText::new(&format!("withheld: {why}"), 160));
            self.counters.record_error(&err);
            return Err(err);
        }
        if let Some(proc) = self.proc.as_mut() {
            if proc.exited() {
                return Err(self.fail(CallError::Exited));
            }
            return Ok(());
        }
        if self.not_before.is_some_and(|t| Instant::now() < t) {
            return Err(InstrumentError::Io("the driver is restarting".into()));
        }
        let restart = self.stats.starts.load(std::sync::atomic::Ordering::Relaxed) > 0;
        match self.start() {
            Ok((proc, identity)) => {
                if restart {
                    Stats::bump(&self.stats.restarts);
                }
                match &self.pinned {
                    None => self.pinned = Some(identity.clone()),
                    Some(first) if !first.same_instrument(&identity) => {
                        // The restarted driver is another instrument, or the
                        // same one reflashed: withhold, show what it gave.
                        let mut proc = proc;
                        self.log_kill(
                            &proc,
                            "the identity changed since the first open",
                            None,
                            None,
                        );
                        proc.kill();
                        self.refused = Some(identity);
                        self.withheld = Some("the identity changed since the first open".into());
                        let err = InstrumentError::IdentityChanged;
                        self.counters.record_error(&err);
                        return Err(err);
                    }
                    Some(_) => {}
                }
                self.proc = Some(proc);
                self.identity = Some(identity);
                self.not_before = None;
                self.ready_since = Some(Instant::now());
                Ok(())
            }
            Err(e) => {
                if let Some(mut why) = e.permanent() {
                    if let (StartError::Call(CallError::TooManyRefusals), Some(r)) =
                        (&e, self.notes.last_refusal.as_deref())
                    {
                        why = format!("{why} (last: {})", bounded(r, 80));
                    }
                    return Err(self.withhold(why));
                }
                self.schedule_restart();
                let err = e.into_error();
                self.counters.record_error(&err);
                Err(err)
            }
        }
    }

    /// Spawns and runs the start-up sequence. The process is killed on any
    /// failure (dropped).
    fn start(&mut self) -> Result<(DriverProcess, Identity), StartError> {
        let began = Instant::now();
        let spawned = DriverProcess::spawn(
            &self.spawn,
            self.id.as_str(),
            &self.driver.name,
            &self.driver.sealed,
            &self.limits,
            Arc::clone(&self.stats),
            Arc::clone(&self.log),
        );
        let mut proc = match spawned {
            Ok(p) => p,
            Err(e) => {
                emit(
                    self.id.as_str(),
                    &logline::driver_start_failed(
                        self.id.as_str(),
                        &self.driver.name,
                        None,
                        "spawn",
                        "the process could not be spawned",
                        millis(began.elapsed()),
                        None,
                    ),
                );
                return Err(StartError::Spawn(e));
            }
        };
        let who = ProcId {
            inst: self.id.as_str(),
            drv: &self.driver.name,
            pid: proc.pid(),
            generation: proc.log_generation(),
        };
        emit(
            who.inst,
            &logline::driver_start(&who, millis(began.elapsed())),
        );
        let mut progress = StartProgress::new();
        match self.start_up(&mut proc, &mut progress) {
            Ok(identity) => Ok((proc, identity)),
            Err(e) => {
                emit(
                    self.id.as_str(),
                    &logline::driver_start_failed(
                        self.id.as_str(),
                        &self.driver.name,
                        Some((proc.pid(), proc.log_generation())),
                        progress.step.word(),
                        start_failure(&e),
                        progress.ms(),
                        start_failure_text(&e),
                    ),
                );
                self.log_kill(
                    &proc,
                    &format!("start-up failed: {}", start_failure(&e)),
                    None,
                    None,
                );
                Err(e)
            }
        }
    }

    /// The start-up sequence on a spawned process; the caller kills the
    /// process if it fails.
    fn start_up(
        &mut self,
        proc: &mut DriverProcess,
        progress: &mut StartProgress,
    ) -> Result<Identity, StartError> {
        let deadline = self.limits.startup_deadline;
        let inst = self.id.clone();
        let drv_name = self.driver.name.clone();
        let who = ProcId {
            inst: inst.as_str(),
            drv: &drv_name,
            pid: proc.pid(),
            generation: proc.log_generation(),
        };
        let mut parts = Parts {
            links: &mut self.links,
            driver: &self.driver,
            check: self.check.as_ref(),
            stats: &self.stats,
            pending: &mut self.pending,
            refusals: &mut self.refusals,
            limits: &self.limits,
            id: &self.id,
            notes: &mut self.notes,
        };
        // hello
        progress.enter(StartStep::Hello);
        match exchange(
            proc,
            &mut parts,
            Request::Hello {
                versions: vec![Version::CURRENT],
            },
            deadline,
            false,
        )? {
            Reply::Hello {
                version,
                driver_name,
                driver_version,
                ..
            } => {
                if version.major != PROTOCOL_MAJOR
                    || driver_name != parts.driver.name
                    || driver_version != parts.driver.version
                {
                    return Err(StartError::WrongDriver);
                }
                emit(
                    who.inst,
                    &logline::driver_hello(
                        &who,
                        &parts.driver.version,
                        version.major,
                        progress.ms(),
                    ),
                );
            }
            Reply::Error { error } => return Err(StartError::Driver(error)),
            _ => return Err(StartError::WrongReply),
        }
        progress.enter(StartStep::Stage2);
        if parts.limits.require_stage2 && !proc.stage2_active() {
            return Err(StartError::NoStage2);
        }
        // describe: byte for byte the admitted manifest
        progress.enter(StartStep::Describe);
        match exchange(proc, &mut parts, Request::Describe {}, deadline, false)? {
            Reply::Describe { manifest } => {
                if manifest.as_bytes() != parts.driver.manifest_bytes.as_slice() {
                    return Err(StartError::ManifestDiffers);
                }
                emit(who.inst, &logline::driver_describe(&who, progress.ms()));
            }
            Reply::Error { error } => return Err(StartError::Driver(error)),
            _ => return Err(StartError::WrongReply),
        }
        let specs: Vec<LinkSpec> = parts.links.specs();
        // probe
        progress.enter(StartStep::Probe);
        match exchange(
            proc,
            &mut parts,
            Request::Probe {
                links: specs.clone(),
            },
            deadline,
            false,
        )? {
            Reply::Probe {
                result: ProbeResult::Present,
                ..
            } => emit(
                who.inst,
                &logline::driver_probe(&who, &ProbeResult::Present, None, progress.ms()),
            ),
            // A failed probe is logged once, by the caller's
            // `driver.start.failed` line (step, reason, the driver's text).
            Reply::Probe { result, reason } => return Err(StartError::Probe(result, reason)),
            Reply::Error { error } => return Err(StartError::Driver(error)),
            _ => return Err(StartError::WrongReply),
        }
        // open
        progress.enter(StartStep::Open);
        let instrument_id = parts.id.clone();
        match exchange(
            proc,
            &mut parts,
            Request::Open {
                instrument_id,
                links: specs,
                settings: self.settings.clone(),
            },
            deadline,
            false,
        )? {
            Reply::Open { identity } => {
                if identity.instrument_id != *parts.id {
                    return Err(StartError::WrongInstrument);
                }
                emit(who.inst, &logline::driver_open(&who, progress.ms()));
                // A streaming driver is asked to stream before it serves.
                if let Some(sub) = &self.subscribe {
                    match exchange(
                        proc,
                        &mut parts,
                        Request::Subscribe {
                            channels: sub.channels.clone(),
                            max_rate_hz: sub.max_rate_hz,
                        },
                        deadline,
                        false,
                    )? {
                        Reply::Subscribe {} => {}
                        Reply::Error { error } => return Err(StartError::Driver(error)),
                        _ => return Err(StartError::WrongReply),
                    }
                    // The new process counts from zero.
                    self.sub_seen = SubSeen::default();
                    self.last_heard = Instant::now();
                }
                Ok(identity)
            }
            Reply::Error { error } => Err(StartError::Driver(error)),
            _ => Err(StartError::WrongReply),
        }
    }

    /// Sets the dial class for this poll from the driver's reported function
    /// and the raw replies the daemon saw (#586). True if the driver named a
    /// dial that the daemon's own reading does not support.
    fn judge_dial(&mut self, reported: Option<&str>) -> bool {
        let manifest = &self.driver.manifest;
        let manifest_effect = |f: &str| manifest.setting_effect("function", f);
        let Some(table) = self.check.dial_table() else {
            self.dial = reported.and_then(manifest_effect);
            self.dial_current = self.dial.and(reported).map(is_current_function);
            return false;
        };
        let seen = self.links.take_dial();
        let verdict =
            crate::dial::judge(table, reported, &seen.replies, seen.clean, manifest_effect);
        self.dial = verdict.effect;
        self.dial_current = verdict.effect.and(reported).map(is_current_function);
        verdict.disagreed
    }

    /// A refusal-class health event: the driver's dial is not what the
    /// meter's own reply says. The dial stays unknown for this poll.
    fn record_dial_disagreement(&mut self) {
        let err = InstrumentError::Rejected(WorldText::new(
            "the driver's dial does not match the meter's own reply: the dial is unknown",
            96,
        ));
        self.counters.record_error(&err);
    }

    /// A driver-reported error: the process stays unless health says faulted.
    fn driver_error(&mut self, e: InstrumentError) -> InstrumentError {
        self.counters.record_error(&e);
        if self.counters.health().state == sawbones_instrument::HealthState::Faulted
            && !self.counters.health().identity_changed
        {
            Stats::bump(&self.stats.crashes);
            if let Some(mut proc) = self.proc.take() {
                self.log_kill(&proc, "the driver's errors made it faulted", None, None);
                proc.kill();
            }
            self.identity = None;
            self.pending.clear();
            self.schedule_restart();
        }
        e
    }
}

impl Instrument for RemoteInstrument {
    fn id(&self) -> &Ident {
        &self.id
    }

    fn kind(&self) -> InstrumentKind {
        self.kind
    }

    fn identify(&mut self) -> Result<Identity, InstrumentError> {
        let running = self.ensure_running();
        self.note_health();
        running?;
        self.counters.record_quiet();
        self.identity
            .clone()
            .ok_or_else(|| InstrumentError::Io("the driver is not open".into()))
    }

    fn poll(&mut self) -> Result<Vec<Observation>, InstrumentError> {
        let result = self.poll_once();
        self.note_poll(&result);
        result
    }

    fn health(&self) -> Health {
        self.counters.health()
    }

    fn refused_identity(&self) -> Option<Identity> {
        self.refused.clone()
    }
}

impl Configurable for RemoteInstrument {
    /// The class comes from the admitted manifest, never from the driver.
    fn effect_of(&self, change: &ConfigChange) -> Result<ConfigEffect, InstrumentError> {
        self.driver
            .manifest
            .setting_effect(change.setting.as_str(), change.value.as_str())
            .ok_or(InstrumentError::Unsupported(
                "the setting or value is not in the driver's manifest",
            ))
    }

    fn configure(&mut self, change: &ConfigChange) -> Result<ConfigOutcome, InstrumentError> {
        let effect = self.effect_of(change)?;
        self.ensure_running()?;
        if let Err(e) = self.drain_events() {
            return Err(self.fail(e));
        }
        let deadline = self.limits.request_deadline;
        let reply = match self.rpc(
            Request::Invoke {
                change: change.clone(),
            },
            deadline,
            true,
        ) {
            Ok(r) => r,
            Err(e) => return Err(self.fail(e)),
        };
        match reply {
            Reply::Invoke { outcome } => {
                // The driver cannot lower the class or change the request.
                if outcome.change != *change || outcome.effect != effect {
                    return Err(self.driver_error(InstrumentError::Malformed(WorldText::new(
                        "the driver's outcome does not match the request and the manifest",
                        96,
                    ))));
                }
                self.counters.record_ok(self.clock.now());
                Ok(outcome)
            }
            Reply::Error { error } => Err(self.driver_error(error.into())),
            _ => Err(self.fail(CallError::Fault("wrong reply to invoke".into()))),
        }
    }
}

impl Drop for RemoteInstrument {
    fn drop(&mut self) {
        self.close();
    }
}

/// Whether a function name of the manifest is a current function.
fn is_current_function(name: &str) -> bool {
    matches!(name, "curr_dc" | "curr_ac")
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn regression_634_bounded_maps_control_and_non_printable_characters_to_a_question_mark() {
        assert_eq!(bounded("ok line", 120), "ok line");
        assert_eq!(
            bounded("a\u{1b}[31mb\nc\td\u{7}e\u{0}f", 120),
            "a?[31mb?c?d?e?f"
        );
        assert_eq!(bounded("tab\u{e9} \u{202e}x", 120), "tab? ?x");
        assert_eq!(bounded("abcdef", 3), "abc");
        // Cut at a character boundary, then mapped.
        assert_eq!(bounded("ab\u{e9}", 3), "ab");
    }

    #[test]
    fn state_words_are_fixed_and_never_carry_the_withhold_text() {
        assert_eq!(state_word(&RemoteState::Starting), "starting");
        assert_eq!(state_word(&RemoteState::Serving), "serving");
        assert_eq!(state_word(&RemoteState::Restarting), "restarting");
        assert_eq!(state_word(&RemoteState::Closed), "closed");
        assert_eq!(
            state_word(&RemoteState::Withheld("some reason".into())),
            "withheld"
        );
    }

    #[test]
    fn start_steps_have_the_words_the_failure_line_uses() {
        let words: Vec<&str> = [
            StartStep::Hello,
            StartStep::Stage2,
            StartStep::Describe,
            StartStep::Probe,
            StartStep::Open,
        ]
        .into_iter()
        .map(StartStep::word)
        .collect();
        assert_eq!(words, ["hello", "stage2", "describe", "probe", "open"]);
    }

    #[test]
    fn a_probe_failure_passes_the_drivers_words_as_text_only() {
        let e = StartError::Probe(ProbeResult::Absent, Some("no device".into()));
        assert_eq!(start_failure_text(&e), Some("no device"));
        assert_eq!(start_failure_text(&StartError::WrongReply), None);
        // One line carries a failed probe: the step, the host's reason that
        // names the result, and the driver's own words as `drv_text`.
        let line = logline::driver_start_failed(
            "brain0",
            "brain",
            Some((7, 1)),
            StartStep::Probe.word(),
            start_failure(&e),
            5,
            start_failure_text(&e),
        );
        assert!(line.contains("ev=driver.start.failed"), "{line}");
        assert!(line.contains("step=probe"), "{line}");
        assert!(
            line.contains("reason=\"the probe found nothing\""),
            "{line}"
        );
        assert!(line.contains("drv_text=\"no device\""), "{line}");
        let unsupported = StartError::Probe(ProbeResult::Unsupported, None);
        assert_eq!(
            start_failure(&unsupported),
            "the driver does not support this instrument"
        );
        assert_eq!(millis(Duration::from_millis(250)), 250);
    }
}
