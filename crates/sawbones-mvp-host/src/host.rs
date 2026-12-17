//! The host: owns the instruments, polls them on the injected clock,
//! re-identifies them after any trouble, cross-checks the operator's pairs
//! and is the one place a [`Reading`] is made.
//!
//! The loop is pure: [`Host::tick`] reads the clock at the top to find the
//! instruments that are due, services them, reads it once more for the pair
//! checks and the release of held readings (readings are stamped as they
//! arrive, after the first read, #346) and returns. Nothing here sleeps or reads the
//! system clock, so a test drives it with a `ManualClock`.
//!
//! ## Health and withholding
//!
//! The host follows each reader's own health (readers identify themselves
//! on their first poll and after a link error, latch an identity change and
//! return partial polls). An instrument is withheld only when its health is
//! `Faulted` or `Absent`, or a poll returned `IdentityChanged`; one link
//! error or a partial poll does not withhold it. A withheld instrument's
//! reader is dropped, and a fresh one must identify as the identity the host
//! pinned at start before it serves again. Its last values stay visible,
//! marked stale, and are never compared.
//!
//! ## Reopening a port
//!
//! Opening a serial port can toggle its control lines (some boards reset),
//! so the host does not reopen a port faster than it has to. A reader that
//! was dropped is replaced no sooner than [`REOPEN_FLOOR_MS`] after the drop,
//! and every further drop before the replacement has served an ok poll
//! doubles that wait, up to [`REOPEN_CAP_MS`]. An open that fails because
//! the port is not there (`Absent`) opens nothing and is retried every poll.
//! The counters of a dropped reader are kept and added to those of its
//! replacement, so a replacement never erases fault history.
//!
//! A listen-only radar that only went quiet is not a lost link and is not
//! reopened: the radar reader's own documentation says silence is a timeout
//! (a poll error), not an absence, and nothing a reopen could change; the same holds for a radar sending only bytes that are not frames ([`Withheld::Noise`]). The
//! host withholds it as [`Withheld::Silent`], keeps the one reader open and
//! polling, keeps its timeout count, and serves it again as soon as a frame
//! arrives. A radar that has never sent a frame is held the same way.
//!
//! ## Holding readings for their pair
//!
//! A reading whose source belongs to a configured pair is held until each
//! of its pairs has been checked, or until the longest skew of its pairs has
//! passed. It is then released with the tier the checks earn: `Measured`
//! only if at least one pair agreed and none disagreed. A disagreement
//! leaves every reading linked to it through agreeing pairs `Unverified`.

use std::collections::{BTreeMap, VecDeque};
use std::sync::Arc;

use sawbones_driver_host::{SwapTo, Widening};
use sawbones_driver_protocol::manifest::Capability;
use sawbones_instrument::{
    corroborate_fresh, Agreement, Clock, ConfigChange, ConfigEffect, ConfigOutcome, Configurable,
    Health, HealthCounters, HealthState, Identity, Instrument, InstrumentError, NotComparable,
    Tolerance,
};
use sawbones_joint::{JointReport, JointThresholds, JointWatch};
use sawbones_reading::{Ident, Observation, Reading, Trust, UtcNanos, WorldText};
use sawbones_telemetry::{Event, Level};

use crate::config::{Config, DriverEntry, InstrumentConfig, Kind, PairConfig};
use crate::energy::{EnergyIntegrator, EnergyTotals, IntegratorError, Sample};
use crate::readers::{CHANNEL_IBUS, CHANNEL_VBUS, UNIT_AMP, UNIT_VOLT};
use crate::taps::{CaptureState, RefusalReason};

/// The least time between dropping a reader and opening its replacement,
/// milliseconds. A floor, not a poll rate: an instrument polled faster than
/// this still waits this long before its port is opened again.
pub const REOPEN_FLOOR_MS: u64 = 1_000;
/// The longest wait before a replacement is opened, milliseconds. Each drop
/// before the replacement has served an ok poll doubles the wait up to this.
pub const REOPEN_CAP_MS: u64 = 30_000;

/// A channel of a serving instrument is stale once it has had no new reading
/// for this many of the instrument's poll periods (and for at least
/// [`STALE_CHANNEL_MIN_MS`]).
pub const STALE_CHANNEL_POLLS: u64 = 5;
/// The least time without a new reading before a channel is stale,
/// milliseconds. It keeps a loaded machine's late poll from reading as a
/// missing channel.
pub const STALE_CHANNEL_MIN_MS: u64 = 3_000;

/// The most entries the configuration-change log keeps.
pub const CONFIG_LOG_MAX: usize = 256;
/// The most readings held for their pairs at once. Past it the oldest is
/// released unverified.
pub const MAX_HELD: usize = 4096;
/// The most detected joints kept.
pub const JOINTS_MAX: usize = 64;

/// What the host knows of a reader beyond the [`Instrument`] contract, and
/// asks for through [`Driver::Facts`]: its settings (the meter's), the dial
/// the person has turned, where its driver program is in its life, and how a
/// serial tap is capturing. Every method has the answer of a plain reader, so
/// a reader overrides only what it has. Nothing here names a kind of
/// instrument (#534).
///
/// The class of a range or rate change depends on where the person has
/// turned the dial: on resistance or capacitance the range sets the test
/// current, and in a current function it changes the shunt (#332). The
/// reader's per-setting answer cannot know that, so the host asks here.
pub trait DriverFacts: Instrument {
    /// What the reader's driver declares it can do (its admitted manifest's
    /// capabilities; an in-process reader returns the same list its manifest
    /// declares). The host keys a behaviour on these, not on the configured
    /// kind. Empty by default: a reader that declares nothing gets no
    /// capability-keyed behaviour.
    fn capabilities(&self) -> &[Capability] {
        &[]
    }

    /// The reader's settings, for a reader whose own settings can be changed;
    /// `None` for a read-only reader (the host then refuses a configure).
    fn configurable(&mut self) -> Option<&mut dyn Configurable> {
        None
    }

    /// The effect class of the function the meter reported at its last
    /// successful poll: [`ConfigEffect::AppliesStimulus`] when the dial is
    /// on a function that drives a test current or drops the input
    /// resistance. `None` when that is not known (no poll has succeeded
    /// yet, the last poll failed, or the dial moved during it). Unknown is
    /// treated as the most restricted case. A reader with no dial is
    /// [`ConfigEffect::InstrumentOnly`]. Deliberately has no default: a new
    /// implementor must say what its dial applies, so a configurable reader
    /// cannot be taken as dial-free by omission (#332).
    fn dial_effect(&self) -> Option<ConfigEffect>;

    /// Whether the function the meter reported at its last successful poll
    /// is a current function (design 9.8: the lead may still sit in a
    /// current jack afterwards). `None` when that is not known, on the same
    /// terms as [`DriverFacts::dial_effect`], or when the reader has no dial.
    fn on_current_function(&self) -> Option<bool> {
        None
    }

    /// Where the capture is now, for a listen-only serial tap; `None` for a
    /// reader that is not a tap. Never derived from what the line said.
    fn capture_state(&self) -> Option<CaptureState> {
        None
    }

    /// Where the driver program behind this reader is in its life; `None`
    /// for a reader that is not a driver program (#534).
    fn driver_run(&self) -> Option<DriverRun> {
        None
    }

    /// How many times the driver process crashed (exited, faulted or missed a
    /// deadline) since this reader was built; 0 for a reader that is not a
    /// driver program.
    fn driver_crashes(&self) -> u64 {
        0
    }

    /// What `sawd diag` shows of the driver process: its state, pid,
    /// counters and stderr lines. Read-only; `None` for a reader that is not a
    /// driver program.
    fn driver_diag(&self) -> Option<crate::diag::DriverDiag> {
        None
    }

    /// What a swap to `to` would ask for beyond the running version (a
    /// "widening": a write list, command list, sysfs list or link set that
    /// grew); empty for a reader that is not a driver program.
    fn swap_widening(&self, _to: &SwapTo) -> Widening {
        Widening::default()
    }

    /// Swaps in a new version of the same driver program, with the link going
    /// to the new one only after it has opened as the pinned instrument; on
    /// an error the running one is untouched. A reader that is not a driver
    /// program refuses.
    ///
    /// # Errors
    ///
    /// [`SwapFailure`].
    fn swap_driver(&mut self, _to: SwapTo) -> Result<(), SwapFailure> {
        Err(SwapFailure::NotADriver)
    }
}

/// Why a driver version swap did not happen. The running version keeps the
/// instrument.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum SwapFailure {
    /// The new version was not admitted (a file is missing, a hash is not the
    /// signed one, the manifest is invalid). The text is host-written, with
    /// anything from the file system bounded.
    NotAdmitted(String),
    /// The new version did not get through start-up.
    StartFailed(String),
    /// The new version opened as another instrument than the pinned one.
    IdentityDiffers,
    /// The new executable is another driver, not another version.
    OtherDriver,
    /// The instrument does not run as a driver program.
    NotADriver,
    /// The instrument was closed.
    Closed,
}

impl SwapFailure {
    /// The closed word, for the journal.
    #[must_use]
    pub const fn code(&self) -> &'static str {
        match self {
            SwapFailure::NotAdmitted(_) => "not_admitted",
            SwapFailure::StartFailed(_) => "start_failed",
            SwapFailure::IdentityDiffers => "identity_differs",
            SwapFailure::OtherDriver => "other_driver",
            SwapFailure::NotADriver => "not_a_driver",
            SwapFailure::Closed => "closed",
        }
    }
}

/// `text` as one bounded line of printable ASCII: what may be shown of a
/// message that came from outside the host.
fn bounded_line(text: &str) -> String {
    text.chars()
        .map(|c| {
            if c.is_ascii_graphic() || c == ' ' {
                c
            } else {
                '?'
            }
        })
        .take(160)
        .collect()
}

impl std::fmt::Display for SwapFailure {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            SwapFailure::NotAdmitted(why) => {
                write!(f, "the new driver was not admitted: {}", bounded_line(why))
            }
            SwapFailure::StartFailed(why) => {
                write!(f, "the new driver did not start: {}", bounded_line(why))
            }
            SwapFailure::IdentityDiffers => {
                f.write_str("the new driver opened as another instrument than the pinned one")
            }
            SwapFailure::OtherDriver => {
                f.write_str("the new driver has another name than the one it replaces")
            }
            SwapFailure::NotADriver => {
                f.write_str("this instrument does not run as a driver program")
            }
            SwapFailure::Closed => f.write_str("the instrument is closed"),
        }
    }
}

/// Where a driver program is in its life, as the inventory shows it.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum DriverRun {
    /// Not started yet.
    Starting,
    /// Running and open.
    Serving,
    /// Down, to be started again after a back-off.
    Restarting,
    /// Not restarted: a refusal that retrying cannot fix.
    Withheld,
    /// Closed by the host.
    Closed,
}

/// A reader the host owns.
pub enum Driver {
    /// A read-only reader with no further facts.
    Plain(Box<dyn Instrument>),
    /// A reader that also answers [`DriverFacts`].
    Facts(Box<dyn DriverFacts>),
}

impl std::fmt::Debug for Driver {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        let (what, id) = match self {
            Driver::Plain(i) => ("Plain", i.id().clone()),
            Driver::Facts(i) => ("Facts", i.id().clone()),
        };
        f.debug_tuple(what).field(&id).finish()
    }
}

impl Driver {
    fn instrument(&mut self) -> &mut dyn Instrument {
        match self {
            Driver::Plain(i) => i.as_mut(),
            Driver::Facts(i) => i.as_mut(),
        }
    }

    fn run_state(&self) -> Option<DriverRun> {
        match self {
            Driver::Facts(f) => f.driver_run(),
            Driver::Plain(_) => None,
        }
    }

    fn diag(&self) -> Option<crate::diag::DriverDiag> {
        match self {
            Driver::Facts(f) => f.driver_diag(),
            Driver::Plain(_) => None,
        }
    }

    fn health(&self) -> Health {
        match self {
            Driver::Plain(i) => i.health(),
            Driver::Facts(i) => i.health(),
        }
    }
}

/// Opens (or re-opens) an instrument's reader. Called at start, and again
/// after the host dropped a reader that faulted or lost its link, so a
/// replugged port or a renumbered sysfs directory is found afresh.
pub type Opener = Box<dyn FnMut() -> Result<Driver, InstrumentError>>;

mod reload;
pub use reload::{LifecycleEvent, LifecycleKind, ReloadPlan, ReloadRefusal, ReloadReport};

/// How the host makes what a reload needs: the opener of an instrument that is
/// new, and the admitted new version of the driver of one that is swapped
/// (#534). The daemon's is `readers::RealAttacher`; the tests bring their own.
pub trait Attacher {
    /// The opener for `config`, as [`Host::new`]'s closure makes one.
    fn opener(&mut self, config: &InstrumentConfig) -> Opener;

    /// Admits the driver `config` names (reads and hashes the executable and
    /// the manifest, makes the sealed copy) and says how to start it.
    ///
    /// # Errors
    ///
    /// A host-written reason: a file is missing, a hash is not the signed one,
    /// the manifest is not valid.
    fn admit(&mut self, config: &InstrumentConfig) -> Result<SwapTo, String>;
}

/// What a sink reports about itself, for `orient`.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub struct SinkStatus {
    /// Whether the sink is open and writing.
    pub open: bool,
    /// Entries written.
    pub written: u64,
    /// The last sequence number written.
    pub last_seq: Option<u64>,
    /// Entries whose receive time was held at the previous one because the
    /// clock went back.
    pub held: u64,
    /// Readings the change filter skipped (unchanged, before the heartbeat).
    pub skipped: u64,
    /// Writes that failed. A failure never stops readings being served.
    pub failures: u64,
}

/// Where every reading goes once the host has stamped it (the export
/// outbox, in `crate::outbox`).
pub trait ReadingSink {
    /// Takes one reading, in the order the host made them. Must not fail
    /// the host: a sink counts its own failures.
    fn on_reading(&mut self, reading: &Reading);

    /// What the sink reports about itself. `None` for a sink with nothing
    /// to say.
    fn status(&self) -> Option<SinkStatus> {
        None
    }
}

/// Where a reading came from, as the host knows it at the moment it releases
/// the reading.
#[derive(Debug, Clone, Copy)]
pub struct ReadingOrigin<'a> {
    /// The instrument's id in the configuration.
    pub instrument: &'a Ident,
    /// The identity the instrument was pinned to at its first identify.
    pub identity: Option<&'a Identity>,
    /// The host clock now.
    pub now: UtcNanos,
    /// The instrument's stale bound, milliseconds ([`Slot::stale_after_ms`]).
    pub stale_after_ms: u64,
}

/// Where every released reading is also recorded for later reads (the
/// persistent store, in `crate::store`). Like a sink it must not fail the
/// host: it counts its own failures.
pub trait ReadingRecorder {
    /// Takes one reading, in the order the host released them.
    fn record(&mut self, origin: &ReadingOrigin<'_>, reading: &Reading);

    /// Called at the end of every host tick, so housekeeping (a due sync, an
    /// age budget) happens even when no reading arrives.
    fn on_tick(&mut self, _now: UtcNanos) {}

    /// What the recorder reports about itself.
    fn status(&self) -> Option<crate::store::StoreStats> {
        None
    }

    /// The reading store behind the recorder, if it is one (#417: handles
    /// are resolved from it).
    fn reading_store(&self) -> Option<&crate::store::ReadingStore> {
        None
    }
}

/// A sink that keeps nothing.
#[derive(Debug, Clone, Copy, Default)]
pub struct NoSink;

impl ReadingSink for NoSink {
    fn on_reading(&mut self, _reading: &Reading) {}
}

/// Why an instrument's readings are withheld.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum Withheld {
    /// Its reader could not be opened (no port, no sysfs directory).
    OpenFailed,
    /// It did not identify.
    IdentifyFailed,
    /// It identified as a different instrument (model, serial or firmware)
    /// from the one the host pinned at start.
    IdentityChanged,
    /// Its reader faulted (repeated failures in a row).
    Faulted,
    /// Its link went away; it must identify again before it is trusted.
    LinkLost,
    /// A listen-only radar whose port is present and open but which has
    /// sent no frame: silent, not lost. Its reader is kept, not reopened.
    Silent,
    /// A listen-only radar whose port is present and open and which sends
    /// only bytes that are not frames. Kept and not reopened, like `Silent`.
    Noise,
    /// A check refused to open it (a serial tap), for a stated reason.
    /// Latched: it is not retried until the host restarts.
    Refused(RefusalReason),
}

impl Withheld {
    /// A closed word for the journal and `sawd diag`.
    #[must_use]
    pub const fn word(self) -> &'static str {
        match self {
            Withheld::OpenFailed => "absent",
            Withheld::IdentifyFailed => "identify_failed",
            Withheld::IdentityChanged => "identity_changed",
            Withheld::Faulted => "faulted",
            Withheld::LinkLost => "link_lost",
            Withheld::Silent => "silent",
            Withheld::Noise => "noise",
            Withheld::Refused(_) => "refused",
        }
    }

    /// A host-written sentence for the tools.
    #[must_use]
    pub const fn reason(self) -> &'static str {
        match self {
            Withheld::OpenFailed => "its reader could not be opened (no port or no sysfs directory)",
            Withheld::IdentifyFailed => "it did not identify",
            Withheld::IdentityChanged => {
                "it identified as a different instrument from the one pinned at start (model, serial or firmware differ); readings stay withheld until it identifies as the pinned instrument again, or the operator checks it and restarts sawd"
            }
            Withheld::Faulted => "its reader faulted after repeated failures in a row",
            Withheld::LinkLost => "its link went away",
            Withheld::Silent => "it is silent: no frame is arriving although the port is present and open (a radar that has never sent a frame, or one that has stopped); this is not a lost link, the reader stays open and is not reopened, and readings resume when frames do",
            Withheld::Noise => "it is sending bytes that are not frames (a wrong baud rate or line noise?) although the port is present and open; this is not a lost link, the reader stays open and is not reopened, and readings resume when frames do",
            Withheld::Refused(why) => match why {
                RefusalReason::FileCap => "the tap had reached its limit on capture files, so its port was not opened; it is not retried until sawd restarts",
                RefusalReason::CapturesDirectory => "the captures directory failed a check (a symlink or not a directory, writable by group or others, or not owned by the user sawd runs as), so its port was not opened; it is not retried until sawd restarts",
                RefusalReason::GitWorkTree => "the state or captures directory is inside a git work tree, or the check for that could not be completed, so its port was not opened; it is not retried until sawd restarts",
                RefusalReason::Other => "a safety or configuration check refused to open it, so its port was not opened; it is not retried until sawd restarts",
            },
        }
    }
}

/// Where an instrument is in the host's life cycle.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum SlotState {
    /// Not identified yet. Nothing is served.
    Starting,
    /// Identified as the pinned instrument. Readings are served.
    Serving,
    /// Readings are withheld until the host re-identifies it.
    Withheld(Withheld),
    /// Taken off by a newly signed configuration (#534): never polled again,
    /// its id and its last values stay visible, marked stale. The place in
    /// the host's list stays, so nothing keyed by position moves.
    Detached,
}

impl SlotState {
    /// A host-written word or phrase for the tools.
    #[must_use]
    pub fn describe(self) -> String {
        match self {
            SlotState::Starting => "starting, not identified yet".to_owned(),
            SlotState::Serving => "serving".to_owned(),
            SlotState::Withheld(w) => format!("withheld: {}", w.reason()),
            SlotState::Detached => "detached: the owner's newer signed configuration no longer lists it; its last values stay, stale".to_owned(),
        }
    }
}

/// The kind of an instrument error, with no outside text.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum ErrorKind {
    /// Not there.
    Absent,
    /// No answer in time.
    Timeout,
    /// Refused.
    Rejected,
    /// An answer that could not be parsed.
    Malformed,
    /// A different instrument.
    IdentityChanged,
    /// A link or operating-system error.
    Io,
    /// A request the reader does not support.
    Unsupported,
}

impl ErrorKind {
    /// The kind's name in the journal.
    const fn name(self) -> &'static str {
        match self {
            ErrorKind::Absent => "absent",
            ErrorKind::Timeout => "timeout",
            ErrorKind::Rejected => "rejected",
            ErrorKind::Malformed => "malformed",
            ErrorKind::IdentityChanged => "identity_changed",
            ErrorKind::Io => "io",
            ErrorKind::Unsupported => "unsupported",
        }
    }

    fn of(e: &InstrumentError) -> Self {
        match e {
            InstrumentError::Absent(_) => ErrorKind::Absent,
            InstrumentError::Timeout { .. } => ErrorKind::Timeout,
            InstrumentError::Rejected(_) => ErrorKind::Rejected,
            InstrumentError::Malformed(_) => ErrorKind::Malformed,
            InstrumentError::IdentityChanged => ErrorKind::IdentityChanged,
            InstrumentError::Unsupported(_) => ErrorKind::Unsupported,
            // `InstrumentError` is non-exhaustive: anything new is a link
            // problem until the host learns otherwise.
            _ => ErrorKind::Io,
        }
    }

    /// A host-written phrase.
    #[must_use]
    pub const fn describe(self) -> &'static str {
        match self {
            ErrorKind::Absent => "not present",
            ErrorKind::Timeout => "no answer in time",
            ErrorKind::Rejected => "refused the request",
            ErrorKind::Malformed => "an answer that could not be parsed",
            ErrorKind::IdentityChanged => "identity changed",
            ErrorKind::Io => "a link error",
            ErrorKind::Unsupported => "a request the reader does not support",
        }
    }
}

/// One channel's readings: the latest observation (for cross-checks) and
/// the readings the host made from it, oldest first.
#[derive(Debug, Clone)]
pub struct Channel {
    latest: Observation,
    history: VecDeque<Reading>,
}

impl Channel {
    /// The latest observation.
    #[must_use]
    pub const fn latest_observation(&self) -> &Observation {
        &self.latest
    }

    /// The readings kept, oldest first.
    #[must_use]
    pub const fn history(&self) -> &VecDeque<Reading> {
        &self.history
    }

    /// The newest reading.
    #[must_use]
    pub fn latest(&self) -> Option<&Reading> {
        self.history.back()
    }
}

/// One instrument and everything the host knows about it.
pub struct Slot {
    config: InstrumentConfig,
    opener: Opener,
    driver: Option<Driver>,
    pinned: Option<Identity>,
    latest_identity: Option<Identity>,
    state: SlotState,
    next_due: UtcNanos,
    health: Health,
    last_error: Option<ErrorKind>,
    /// The detail of the last error as `sawd diag` shows it (outside text,
    /// printable ASCII, bounded); empty when there is none.
    last_error_detail: String,
    /// What of the last error was logged, to keep a changing detail from
    /// flooding the journal.
    error_log: ErrorLog,
    withheld_since: Option<UtcNanos>,
    opens: u64,
    reidentified: u64,
    foreign: u64,
    channels: BTreeMap<String, Channel>,
    capture: Option<CaptureState>,
    refused: bool,
    /// Counters of the readers dropped so far, added to the current
    /// reader's in [`Slot::health`].
    carried: Health,
    /// Drops since a reader last served an ok poll (the reopen backoff).
    reopen_streak: u32,
    /// Driver crashes already counted in the journal, for the current reader.
    crashes_seen: u64,
    /// Crashes seen by the last poll and not yet turned into an event.
    crash_new: u64,
    /// When a reload detached it.
    detached_at: Option<UtcNanos>,
    /// What the last attached driver declared (before any driver has
    /// attached: what the configured kind's first-party family declares).
    caps: Vec<Capability>,
    /// The last time the meter was seen on a current function.
    last_current: Option<UtcNanos>,
    /// How its polls have gone since the daemon started (bounded).
    poll_timing: crate::metrics::PollTiming,
}

/// The capabilities the first-party driver of a configured kind declares in
/// its manifest, for a slot that has no driver yet. The one place the host
/// reads the kind to answer a capability question, so that a check made
/// before the first open is never more permissive than one made after.
/// Energy is not here: the power meter's driver is shared with other sensors
/// and declares it per instrument, so energy stays keyed on the kind.
fn kind_capabilities(kind: Kind) -> Vec<Capability> {
    match kind {
        Kind::Xdm1241 => vec![Capability::Dial {}],
        Kind::Ld2410 => vec![Capability::ListenQuiet {}],
        Kind::SerialTap => vec![Capability::Capture {}],
        Kind::Pinecil => vec![joint_capability()],
        _ => Vec::new(),
    }
}

/// The joint capability of the first-party iron driver and the in-process
/// iron: the channel names the iron's manifest declares.
#[must_use]
pub fn joint_capability() -> Capability {
    Capability::Joint {
        tip: crate::joints::TIP_CHANNEL.to_owned(),
        setpoint: crate::joints::SETPOINT_CHANNEL.to_owned(),
        heater: crate::joints::POWER_CHANNEL.to_owned(),
    }
}

/// `carried` plus `current`'s counters, with `current`'s state.
fn merged_health(carried: &Health, current: Health) -> Health {
    Health {
        ok: carried.ok.saturating_add(current.ok),
        partial: carried.partial.saturating_add(current.partial),
        quiet: carried.quiet.saturating_add(current.quiet),
        timeouts: carried.timeouts.saturating_add(current.timeouts),
        rejected: carried.rejected.saturating_add(current.rejected),
        malformed: carried.malformed.saturating_add(current.malformed),
        link_errors: carried.link_errors.saturating_add(current.link_errors),
        discarded_bytes: carried
            .discarded_bytes
            .saturating_add(current.discarded_bytes),
        ..current
    }
}

impl std::fmt::Debug for Slot {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("Slot")
            .field("id", &self.config.id)
            .field("state", &self.state)
            .finish_non_exhaustive()
    }
}

impl Slot {
    fn fresh(config: InstrumentConfig, opener: Opener, now: UtcNanos) -> Slot {
        let caps = kind_capabilities(config.kind);
        Slot {
            config,
            opener,
            driver: None,
            pinned: None,
            latest_identity: None,
            state: SlotState::Starting,
            next_due: now,
            health: HealthCounters::new().health(),
            carried: HealthCounters::new().health(),
            reopen_streak: 0,
            last_error: None,
            last_error_detail: String::new(),
            error_log: ErrorLog::default(),
            withheld_since: None,
            opens: 0,
            reidentified: 0,
            foreign: 0,
            channels: BTreeMap::new(),
            capture: None,
            refused: false,
            last_current: None,
            crashes_seen: 0,
            crash_new: 0,
            detached_at: None,
            caps,
            poll_timing: crate::metrics::PollTiming::default(),
        }
    }

    /// Starts the poll clock over for a slot a reload rebuilt around a new
    /// driver: it is due now, and its poll counts begin at zero, so the new
    /// driver is not judged by the old one's timing or held to its schedule.
    fn restart_polling(&mut self, now: UtcNanos) {
        self.next_due = now;
        self.poll_timing = crate::metrics::PollTiming::default();
    }

    /// What this instrument's driver declares it can do. While a driver is
    /// attached and answers [`DriverFacts`] this is that driver's own list;
    /// otherwise it is the list the last such driver declared, and before one
    /// has attached (or for a reader that answers no facts) the list the
    /// configured kind's first-party family declares, so a check made before
    /// the first open (a wait or a capture plan) is never more permissive
    /// than one made after.
    #[must_use]
    pub fn capabilities(&self) -> &[Capability] {
        match &self.driver {
            Some(Driver::Facts(f)) => f.capabilities(),
            _ => &self.caps,
        }
    }

    /// Whether the driver declares `want` (by its name, ignoring channel
    /// names).
    #[must_use]
    pub fn has_capability(&self, name: &str) -> bool {
        self.capabilities().iter().any(|c| c.name() == name)
    }

    /// The tip, setpoint and heater channel names a joint-capable driver
    /// declares.
    #[must_use]
    pub fn joint_channels(&self) -> Option<crate::joints::JointChannels<'_>> {
        self.capabilities().iter().find_map(|c| match c {
            Capability::Joint {
                tip,
                setpoint,
                heater,
            } => Some(crate::joints::JointChannels {
                tip,
                setpoint,
                heater,
            }),
            _ => None,
        })
    }

    /// Where its driver program is in its life: `None` when it is not a
    /// driver program or has no reader open now.
    #[must_use]
    pub fn driver_run(&self) -> Option<DriverRun> {
        self.driver.as_ref().and_then(Driver::run_state)
    }

    /// The driver the signed configuration names for it, if it runs as a
    /// driver program.
    #[must_use]
    pub const fn driver_entry(&self) -> Option<&DriverEntry> {
        self.config.driver.as_ref()
    }

    /// Whether a reload detached it.
    #[must_use]
    pub fn is_detached(&self) -> bool {
        self.state == SlotState::Detached
    }

    /// When a reload detached it, while it is.
    #[must_use]
    pub const fn detached_at(&self) -> Option<UtcNanos> {
        self.detached_at
    }

    /// Whether the meter reported a current function at its last poll
    /// ([`DriverFacts::on_current_function`]); `None` when not known or the
    /// reader has no dial.
    #[must_use]
    pub fn on_current_function(&self) -> Option<bool> {
        match &self.driver {
            Some(Driver::Facts(f)) => f.on_current_function(),
            _ => None,
        }
    }

    /// What the dial of this slot's reader applies at its last poll
    /// ([`DriverFacts::dial_effect`]): `None` when a meter's function is not
    /// known, and [`ConfigEffect::InstrumentOnly`] for a reader that has no
    /// dial. `operator.request` is refused unless this is `InstrumentOnly`
    /// (design 9.8).
    #[must_use]
    pub fn dial_effect(&self) -> Option<ConfigEffect> {
        match &self.driver {
            Some(Driver::Facts(f)) => f.dial_effect(),
            _ => Some(ConfigEffect::InstrumentOnly),
        }
    }

    /// When this slot's meter was last seen on a current function, by the
    /// host's clock (design 9.8). Kept in memory only: a restart forgets it.
    #[must_use]
    pub const fn last_on_current(&self) -> Option<UtcNanos> {
        self.last_current
    }

    /// The operator's configuration for it.
    #[must_use]
    pub const fn config(&self) -> &InstrumentConfig {
        &self.config
    }

    /// Its id.
    #[must_use]
    pub const fn id(&self) -> &Ident {
        &self.config.id
    }

    /// Its state.
    #[must_use]
    pub const fn state(&self) -> SlotState {
        self.state
    }

    /// The identity pinned at its first successful identify.
    #[must_use]
    pub const fn pinned(&self) -> Option<&Identity> {
        self.pinned.as_ref()
    }

    /// The identity it gave most recently. When the state is
    /// [`Withheld::IdentityChanged`] this is the identity that was refused
    /// (taken from the reader as it is dropped, #347), so it differs from the
    /// pinned one; if the reader could not say what it saw (a sysfs reader),
    /// it is the last identity that matched, and
    /// [`Slot::refused_identity_known`] is false until the replacement
    /// reader has identified.
    #[must_use]
    pub const fn latest_identity(&self) -> Option<&Identity> {
        self.latest_identity.as_ref()
    }

    /// Its reader's health after the last call (kept when a reader is
    /// dropped).
    #[must_use]
    pub const fn health(&self) -> Health {
        self.health
    }

    /// The kind of the last error, if the last call failed.
    #[must_use]
    pub const fn last_error(&self) -> Option<ErrorKind> {
        self.last_error
    }

    /// What `sawd diag` shows of this instrument. Read-only; every piece of
    /// outside text in it is bounded again when it is printed.
    #[must_use]
    pub fn diag(&self) -> crate::diag::InstrumentDiag {
        let state = match self.state {
            SlotState::Starting => "starting, not identified yet".to_owned(),
            SlotState::Serving => "open".to_owned(),
            SlotState::Withheld(w) => format!("withheld ({}: {})", w.word(), w.reason()),
            SlotState::Detached => "detached".to_owned(),
        };
        crate::diag::InstrumentDiag {
            id: self.config.id.as_str().to_owned(),
            driver: self
                .config
                .driver
                .as_ref()
                .map(|d| format!("{} {}", d.name, d.version)),
            state,
            last_error: self
                .last_error
                .map(|k| (k.name().to_owned(), self.last_error_detail.clone())),
            process: self.driver.as_ref().and_then(Driver::diag),
            timing: self.poll_timing,
        }
    }

    /// How this instrument's polls have gone since the daemon started.
    #[must_use]
    pub const fn poll_timing(&self) -> &crate::metrics::PollTiming {
        &self.poll_timing
    }

    /// Whether [`Slot::latest_identity`] is an identity the host knows was
    /// refused, rather than the last one that matched. Only meaningful while
    /// the state is [`Withheld::IdentityChanged`].
    #[must_use]
    pub fn refused_identity_known(&self) -> bool {
        match (&self.pinned, &self.latest_identity) {
            (Some(p), Some(l)) => !p.same_instrument(l),
            _ => false,
        }
    }

    /// How many times its reader was opened.
    #[must_use]
    pub const fn opens(&self) -> u64 {
        self.opens
    }

    /// How many times it was re-identified as the pinned instrument after
    /// being withheld.
    #[must_use]
    pub const fn reidentified(&self) -> u64 {
        self.reidentified
    }

    /// Observations dropped because their `source_id` did not start with
    /// this instrument's id (a reader bug; never served).
    #[must_use]
    pub const fn foreign(&self) -> u64 {
        self.foreign
    }

    /// Its channels, by `source_id`. While it is withheld they hold its
    /// last values, which are stale: never compared, and shown as stale.
    #[must_use]
    pub fn channels(&self) -> &BTreeMap<String, Channel> {
        &self.channels
    }

    /// When it was withheld, while it is.
    #[must_use]
    pub const fn withheld_since(&self) -> Option<UtcNanos> {
        self.withheld_since
    }

    /// How long a channel of this instrument may go without a new reading
    /// while the instrument is serving, before `read` marks it stale:
    /// [`STALE_CHANNEL_POLLS`] poll periods, and at least
    /// [`STALE_CHANNEL_MIN_MS`] (#348).
    #[must_use]
    pub fn stale_after_ms(&self) -> u64 {
        self.config
            .poll_ms
            .saturating_mul(STALE_CHANNEL_POLLS)
            .max(STALE_CHANNEL_MIN_MS)
    }

    /// The channels of a serving instrument that have had no new reading for
    /// longer than [`Slot::stale_after_ms`], with how long (milliseconds), by
    /// `source_id`. Empty while the instrument is withheld (every channel is
    /// then stale and says so) and for a channel that has no reading yet.
    #[must_use]
    pub fn stale_channels(&self, now: UtcNanos) -> Vec<(String, u64)> {
        if !self.is_serving() {
            return Vec::new();
        }
        let bound = self.stale_after_ms();
        self.channels
            .iter()
            .filter_map(|(source, c)| {
                let age_ns = now.nanos_since(c.latest.received_at).max(0);
                let age_ms = u64::try_from(age_ns / 1_000_000).unwrap_or(u64::MAX);
                (age_ms > bound).then(|| (source.clone(), age_ms))
            })
            .collect()
    }

    /// Whether readings from it are served now.
    #[must_use]
    pub fn is_serving(&self) -> bool {
        self.state == SlotState::Serving
    }

    fn withhold(&mut self, why: Withheld, now: UtcNanos) {
        if !matches!(self.state, SlotState::Withheld(_)) {
            self.withheld_since = Some(now);
        }
        self.state = SlotState::Withheld(why);
    }

    /// Takes the identity a latched reader refused, so what the device gave
    /// is known before the reader is dropped.
    fn note_refused_identity(&mut self) {
        if let Some(d) = self.driver.as_mut() {
            if let Some(identity) = d.instrument().refused_identity() {
                self.latest_identity = Some(identity);
            }
        }
    }

    /// Drops the reader, keeps its counters and schedules the earliest time
    /// a replacement may be opened.
    fn drop_driver(&mut self, now: UtcNanos) {
        // Keep what the driver that ran last declared, so a check made while
        // the slot waits to reopen follows it, not an older list.
        if let Some(Driver::Facts(f)) = &self.driver {
            self.caps = f.capabilities().to_vec();
        }
        self.driver = None;
        self.carried = self.health;
        self.schedule_reopen(now);
        if let Some(c) = &mut self.capture {
            if c.is_live() {
                *c = CaptureState::StoppedAtFault;
            }
        }
    }

    /// No replacement before `now` + the floor, doubled per drop in the
    /// streak, up to the cap.
    fn schedule_reopen(&mut self, now: UtcNanos) {
        let wait_ms = REOPEN_FLOOR_MS
            .saturating_mul(1u64 << self.reopen_streak.min(10))
            .min(REOPEN_CAP_MS);
        self.reopen_streak = self.reopen_streak.saturating_add(1);
        let not_before = now.saturating_add_nanos(ns_i64(ms_to_ns(wait_ms)));
        if not_before.as_unix_nanos() > self.next_due.as_unix_nanos() {
            self.next_due = not_before;
        }
    }

    /// For a listen-only radar whose port is present and whose last call
    /// heard nothing (a timeout after frames, or a quiet poll before any) or
    /// only bytes that were not frames: the state that says so, with the
    /// reader kept. The radar reader's documented health (`Ld2410::poll`): a
    /// module that has never sent a frame stays `Absent` through quiet polls
    /// and through its first two errors of any kind, silence after frames is
    /// a `Timeout`, and only rejected frames are `Malformed`; none of these
    /// says the link went away (that is an `Absent` error from the link).
    fn radar_hold(&self) -> Option<Withheld> {
        if !self.has_capability("listen_quiet")
            || self.driver.is_none()
            || self.health.identity_changed
        {
            return None;
        }
        match self.last_error {
            None | Some(ErrorKind::Timeout) => Some(Withheld::Silent),
            Some(ErrorKind::Malformed) => Some(Withheld::Noise),
            _ => None,
        }
    }

    /// Where a serial tap's capture is, in the host's words; `None` for
    /// every other kind.
    #[must_use]
    pub const fn capture_state(&self) -> Option<CaptureState> {
        self.capture
    }

    fn record_call(&mut self, outcome: Result<(), &InstrumentError>, now: UtcNanos) {
        if let Some(d) = &self.driver {
            self.health = merged_health(&self.carried, d.health());
        }
        match outcome.err() {
            Some(e) => self.note_error(e, now),
            None => {
                self.last_error = None;
                self.last_error_detail.clear();
                self.error_log.reset_detail();
            }
        }
    }

    /// Logs `e` when its kind changed, or when its detail changed and the
    /// last such line is a minute old, and remembers it.
    fn note_error(&mut self, e: &InstrumentError, now: UtcNanos) {
        let kind = Some(ErrorKind::of(e));
        let detail = error_detail(e);
        let key = outside_key(&detail);
        self.last_error_detail = sanitize_outside(&detail);
        let kind_changed = kind != self.last_error;
        if let Some(suppressed) = self.error_log.note(kind_changed, key, now) {
            log_instrument_error(self.config.id.as_str(), e, suppressed);
        }
        self.last_error = kind;
    }
}

/// The least time between two lines that differ only in their detail.
const DETAIL_LOG_INTERVAL_NS: i64 = 60_000_000_000;

/// The most `instrument.error` lines one instrument writes in one window,
/// whatever the reason (a kind that flips every poll, error and ok taking
/// turns).
const ERROR_LINES_PER_WINDOW: u32 = 10;

/// How long one window of [`ERROR_LINES_PER_WINDOW`] is, on the host clock.
const ERROR_WINDOW_NS: i64 = 60_000_000_000;

/// What an instrument's error log remembers: a digest of the last detail
/// (never the text), when a line was last written, how many lines were left
/// out since, and the window the per-minute cap counts in.
#[derive(Debug, Default)]
struct ErrorLog {
    key: Option<u64>,
    last_logged: Option<UtcNanos>,
    suppressed: u64,
    window_start: Option<UtcNanos>,
    window_lines: u32,
}

impl ErrorLog {
    /// Forgets the last detail after a good poll, so the next error is new.
    /// The cap's window and the count of lines left out are kept: an
    /// instrument that alternates error and ok is still capped.
    fn reset_detail(&mut self) {
        self.key = None;
        self.last_logged = None;
    }

    /// Whether to write a line for an error now. `Some(n)` says write one,
    /// with `n` lines left out before it. A change of kind is written; a
    /// change of detail at most once per minute; and never more than
    /// [`ERROR_LINES_PER_WINDOW`] lines per minute, for any reason.
    fn note(&mut self, kind_changed: bool, key: u64, now: UtcNanos) -> Option<u64> {
        let detail_changed = self.key != Some(key);
        self.key = Some(key);
        if !kind_changed && !detail_changed {
            return None;
        }
        let due = self
            .last_logged
            .is_none_or(|t| now.nanos_since(t) >= DETAIL_LOG_INTERVAL_NS);
        if !(kind_changed || due) {
            self.suppressed = self.suppressed.saturating_add(1);
            return None;
        }
        if self
            .window_start
            .is_none_or(|t| now.nanos_since(t) >= ERROR_WINDOW_NS)
        {
            self.window_start = Some(now);
            self.window_lines = 0;
        }
        if self.window_lines >= ERROR_LINES_PER_WINDOW {
            self.suppressed = self.suppressed.saturating_add(1);
            return None;
        }
        self.window_lines += 1;
        self.last_logged = Some(now);
        Some(std::mem::take(&mut self.suppressed))
    }
}

/// A digest of outside text as it would be logged (printable ASCII, bounded),
/// so a change can be seen without keeping the text.
fn outside_key(text: &str) -> u64 {
    use std::hash::{Hash as _, Hasher as _};
    let mut h = std::collections::hash_map::DefaultHasher::new();
    sanitize_outside(text).hash(&mut h);
    h.finish()
}

/// Puts an instrument's error in the daemon's own log (the journal), for the
/// operator: the agent sees only the kind. Driver text in it is outside text,
/// so the telemetry crate bounds it and writes it only as `drv_text`.
fn log_instrument_error(id: &str, e: &InstrumentError, suppressed: u64) {
    sawbones_telemetry::emit_line(
        sawbones_telemetry::global_filter(),
        &instrument_error_line(id, e, suppressed),
    );
}

/// The `saw1` line for an instrument error; `suppressed` is how many
/// detail-only changes were left out before it. The detail, if any, is the
/// last field (`drv_text`); `suppressed` is left out when it is 0.
fn instrument_error_line(id: &str, e: &InstrumentError, suppressed: u64) -> String {
    let mut event = Event::new(Level::Warn, "sawd", "instrument.error")
        .field("inst", id)
        .field("kind", ErrorKind::of(e).name())
        .field("reason", e.to_string());
    if suppressed != 0 {
        event = event.field("suppressed", suppressed);
    }
    let detail = error_detail(e);
    if !detail.is_empty() {
        event = event.outside(&detail);
    }
    event.line()
}

/// The escaped text of a `WorldText` on one line: its fenced body.
fn escaped_body(t: &WorldText) -> String {
    t.fenced().lines().nth(1).unwrap_or_default().to_owned()
}

/// The detail a variant carries and its `Display` leaves out: the world's
/// text for a refusal or a malformed reply, the link's text, the reason an
/// instrument is absent, the wait for a timeout. Empty when there is none.
fn error_detail(e: &InstrumentError) -> String {
    match e {
        InstrumentError::Absent(why) | InstrumentError::Io(why) => why.clone(),
        InstrumentError::Timeout { waited_ms } => waited_ms.to_string(),
        InstrumentError::Rejected(t) | InstrumentError::Malformed(t) => escaped_body(t),
        InstrumentError::Unsupported(why) => (*why).to_owned(),
        _ => String::new(),
    }
}

/// Outside text as one printable ASCII value: 0x20 to 0x7E kept, every other
/// character (all non-ASCII included) becomes `?`, cut to 160 bytes.
fn sanitize_outside(text: &str) -> String {
    text.chars()
        .map(|c| if (' '..='~').contains(&c) { c } else { '?' })
        .take(160)
        .collect()
}

/// Which side of a pair.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum PairSide {
    /// Side `a`.
    A,
    /// Side `b`.
    B,
}

/// The verdict on a pair at one check.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum PairVerdict {
    /// Within tolerance: both new readings earn the measured tier.
    Agree,
    /// Comparable, and further apart than the tolerance. Neither is measured.
    Disagree,
    /// Not comparable (units, quantities, time apart, stale, same
    /// instrument, an unusable tolerance).
    NotComparable(NotComparable),
    /// A side has no current reading (never polled, or withheld).
    Waiting(PairSide),
}

/// One check of a pair.
#[derive(Debug, Clone)]
pub struct PairCheck {
    /// The verdict.
    pub verdict: PairVerdict,
    /// When the host made the check.
    pub at: UtcNanos,
    /// Side `a`'s observation, if it had one.
    pub a: Option<Observation>,
    /// Side `b`'s observation, if it had one.
    pub b: Option<Observation>,
}

/// A pair and its record.
#[derive(Debug, Clone)]
pub struct PairStatus {
    config: PairConfig,
    tolerance: Tolerance,
    last: Option<PairCheck>,
    agree: u64,
    disagree: u64,
    not_comparable: u64,
    last_disagreement: Option<UtcNanos>,
}

impl PairStatus {
    /// The operator's configuration.
    #[must_use]
    pub const fn config(&self) -> &PairConfig {
        &self.config
    }

    /// The last check, if any.
    #[must_use]
    pub const fn last(&self) -> Option<&PairCheck> {
        self.last.as_ref()
    }

    /// Checks that agreed, disagreed, or could not compare (wrong
    /// quantity included).
    #[must_use]
    pub const fn counts(&self) -> (u64, u64, u64) {
        (self.agree, self.disagree, self.not_comparable)
    }

    /// When the pair last disagreed.
    #[must_use]
    pub const fn last_disagreement(&self) -> Option<UtcNanos> {
        self.last_disagreement
    }
}

/// Host-computed energy for one power meter, from its VBUS and IBUS
/// readings. A derived number, never a device reading.
#[derive(Debug, Clone)]
pub struct Energy {
    integrator: EnergyIntegrator,
    refused: u64,
    since: Option<UtcNanos>,
}

impl Energy {
    fn new(poll_ms: u64) -> Self {
        // A gap longer than three poll periods is not integrated: the meter
        // was away, and a straight line across the gap would be a guess.
        let max_gap = poll_ms.saturating_mul(3).saturating_mul(1_000_000);
        Energy {
            integrator: EnergyIntegrator::with_max_gap_ns(max_gap),
            refused: 0,
            since: None,
        }
    }

    /// The totals so far.
    #[must_use]
    pub fn totals(&self) -> EnergyTotals {
        self.integrator.totals()
    }

    /// Sample pairs the integrator refused (time going back, negative volts)
    /// or that could not be read as whole milli-units.
    #[must_use]
    pub const fn refused(&self) -> u64 {
        self.refused
    }

    /// When the first sample was taken.
    #[must_use]
    pub const fn since(&self) -> Option<UtcNanos> {
        self.since
    }
}

/// A reading over the bench's voltage limit.
#[derive(Debug, Clone)]
pub struct LimitException {
    /// The reading.
    pub reading: Reading,
}

/// Why a change to an instrument's own settings was not made.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ConfigureRefusal {
    /// No instrument has that id.
    UnknownInstrument,
    /// The instrument is not serving now.
    NotServing(SlotState),
    /// The instrument's settings cannot be changed by the host.
    NotConfigurable,
    /// The reader does not know the setting or value.
    Unsupported(&'static str),
    /// The change applies a stimulus and the operator has not allowed that
    /// (decision #311).
    StimulusNotAllowed,
    /// The meter's dial is on a function that applies a stimulus, so a
    /// range or rate change would change the stimulus (#332).
    DialOnStimulusFunction,
    /// The meter's function is not known (no successful poll since the last
    /// failure), so a range or rate change cannot be classed (#332).
    DialFunctionUnknown,
    /// The dial moved since the last reading, so a range or rate change was
    /// not made (#332).
    DialMoved,
    /// The instrument was asked and the change failed.
    Failed(ErrorKind),
}

impl std::fmt::Display for ConfigureRefusal {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            ConfigureRefusal::UnknownInstrument => {
                f.write_str("no instrument has that id; call inventory")
            }
            ConfigureRefusal::NotServing(state) => {
                write!(f, "the instrument is not serving: {}", state.describe())
            }
            ConfigureRefusal::NotConfigurable => {
                f.write_str("this instrument's settings cannot be changed by the host")
            }
            ConfigureRefusal::Unsupported(why) => write!(f, "not supported: {why}"),
            ConfigureRefusal::StimulusNotAllowed => f.write_str(
                "refused: this change makes the meter drive a test current or voltage into whatever its probes touch, or drops its input resistance (a current function). By decision #311 that is refused; the person turns the dial",
            ),
            ConfigureRefusal::DialOnStimulusFunction => f.write_str(
                "refused: the meter's dial is on a function that drives a test current or drops its input resistance (resistance, continuity, diode, capacitance or a current function), and a range or rate change there would change that. By decision #311 the agent makes no range or rate change while the dial is there. Turn the dial to a non-stimulus function (DC volts, AC volts, frequency, period or temperature)",
            ),
            ConfigureRefusal::DialFunctionUnknown => f.write_str(
                "refused: the host does not know which function the meter's dial is on (no successful poll yet, or the last poll failed), so it cannot tell whether a range or rate change would change a test current. Wait for a successful poll with the dial on a non-stimulus function (DC volts, AC volts, frequency, period or temperature); only a change of function to one of those is allowed meanwhile",
            ),
            ConfigureRefusal::DialMoved => f.write_str(
                "refused: the dial moved since the last reading; nothing was changed; read again",
            ),
            ConfigureRefusal::Failed(kind) => {
                write!(f, "the meter was asked and the change failed: {}", kind.describe())
            }
        }
    }
}

/// What happened to one requested change.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ConfigResult {
    /// Made; `confirmed` says whether the read-back matched.
    Applied {
        /// The read-back matched.
        confirmed: bool,
    },
    /// Not made.
    Refused(ConfigureRefusal),
}

/// One entry of the configuration-change log. Every request is logged, the
/// refused ones too, with the effect the reader classed it as.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ConfigLogEntry {
    /// When it was asked.
    pub at: UtcNanos,
    /// The instrument asked about.
    pub instrument: Ident,
    /// The change.
    pub change: ConfigChange,
    /// The effect, if the reader could class it.
    pub effect: Option<ConfigEffect>,
    /// What happened.
    pub result: ConfigResult,
}

/// Counts of what one [`Host::tick`] did.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct TickReport {
    /// Instruments serviced (due this tick).
    pub serviced: usize,
    /// Readings made.
    pub readings: usize,
    /// Of those, readings that earned the measured tier.
    pub measured: usize,
}

/// A detected joint, from one iron.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Joint {
    /// The iron.
    pub instrument: Ident,
    /// What the detector reported.
    pub report: JointReport,
}

/// A reading held until its pairs are checked.
#[derive(Debug, Clone)]
struct Held {
    id: u64,
    slot: usize,
    obs: Observation,
    /// The pairs its source belongs to.
    pairs: Vec<usize>,
    /// The verdict of each pair checked so far.
    verdicts: Vec<(usize, PairVerdict)>,
    /// Held readings it was compared with and agreed with.
    agreed_with: Vec<u64>,
    /// When it is released whatever happens: its longest pair skew after
    /// receipt.
    deadline: i64,
}

/// The bench host.
pub struct Host {
    config: Config,
    clock: Arc<dyn Clock>,
    slots: Vec<Slot>,
    pairs: Vec<PairStatus>,
    energy: BTreeMap<usize, Energy>,
    watches: BTreeMap<usize, JointWatch>,
    joints: VecDeque<Joint>,
    joint_samples_refused: u64,
    held: Vec<Held>,
    next_held: u64,
    sink: Box<dyn ReadingSink>,
    recorder: Option<Box<dyn ReadingRecorder>>,
    exceptions: u64,
    last_exception: Option<LimitException>,
    config_log: VecDeque<ConfigLogEntry>,
    readings: u64,
    measured: u64,
    ticks: u64,
    /// Goes up on every attach, detach and driver swap (#534).
    epoch: u64,
    attacher: Option<Box<dyn Attacher>>,
    events: Vec<LifecycleEvent>,
    last_reload: Option<ReloadReport>,
    metrics: crate::metrics::MetricsSchedule,
}

impl std::fmt::Debug for Host {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("Host")
            .field("slots", &self.slots)
            .field("ticks", &self.ticks)
            .finish_non_exhaustive()
    }
}

/// Whole milli-units from exact decimal text with at most three decimals
/// (`5.012` is 5012, `-0.25` is -250). `None` for anything else. The power
/// meter reader writes its values from integer milli-units with three
/// decimals and has no typed accessor for them, so the host reads them back
/// from the text.
#[must_use]
pub fn parse_milli(text: &str) -> Option<i64> {
    let (negative, digits) = match text.as_bytes().first()? {
        b'-' => (true, &text[1..]),
        b'+' => (false, &text[1..]),
        _ => (false, text),
    };
    let (whole, frac) = digits.split_once('.').unwrap_or((digits, ""));
    if whole.is_empty()
        || whole.len() > 15
        || frac.len() > 3
        || !whole.bytes().all(|b| b.is_ascii_digit())
        || !frac.bytes().all(|b| b.is_ascii_digit())
    {
        return None;
    }
    let mut value: i64 = whole.parse().ok()?;
    value = value.checked_mul(1000)?;
    let mut scale = 100;
    for b in frac.bytes() {
        value = value.checked_add(i64::from(b - b'0') * scale)?;
        scale /= 10;
    }
    Some(if negative { -value } else { value })
}

const fn ms_to_ns(ms: u64) -> u64 {
    ms.saturating_mul(1_000_000)
}

fn ns_i64(ns: u64) -> i64 {
    i64::try_from(ns).unwrap_or(i64::MAX)
}

impl Host {
    /// A host for `config`, on `clock`, with `open` making each
    /// instrument's [`Opener`]. Nothing is opened until the first tick.
    pub fn new(
        config: Config,
        clock: Arc<dyn Clock>,
        mut open: impl FnMut(&InstrumentConfig) -> Opener,
    ) -> Self {
        let now = clock.now();
        let slots: Vec<Slot> = config
            .instruments
            .iter()
            .map(|c| Slot::fresh(c.clone(), open(c), now))
            .collect();
        let energy = slots
            .iter()
            .enumerate()
            .filter(|(_, s)| s.config.kind == Kind::Km003c)
            .map(|(i, s)| (i, Energy::new(s.config.poll_ms)))
            .collect();
        let pairs = config
            .pairs
            .iter()
            .map(|p| PairStatus {
                tolerance: Tolerance {
                    relative_ppm: p.relative_ppm,
                    // For the comparison only: never serialised or hashed.
                    absolute: p.absolute.as_f64(),
                },
                config: p.clone(),
                last: None,
                agree: 0,
                disagree: 0,
                not_comparable: 0,
                last_disagreement: None,
            })
            .collect();
        Host {
            config,
            clock,
            slots,
            pairs,
            energy,
            watches: BTreeMap::new(),
            joints: VecDeque::new(),
            joint_samples_refused: 0,
            held: Vec::new(),
            next_held: 0,
            sink: Box::new(NoSink),
            recorder: None,
            exceptions: 0,
            last_exception: None,
            config_log: VecDeque::new(),
            readings: 0,
            measured: 0,
            ticks: 0,
            epoch: 1,
            attacher: None,
            events: Vec::new(),
            last_reload: None,
            metrics: crate::metrics::MetricsSchedule::new(now),
        }
    }

    /// Sets how a reload makes openers and admits drivers (#534). Without it
    /// a reload can detach but not attach or swap.
    pub fn set_attacher(&mut self, attacher: Box<dyn Attacher>) {
        self.attacher = Some(attacher);
    }

    /// The inventory epoch: 1 at start, and up by one on every attach,
    /// detach and driver swap, so an agent can tell its picture of the
    /// inventory is out of date.
    #[must_use]
    pub const fn inventory_epoch(&self) -> u64 {
        self.epoch
    }

    /// The lifecycle events since the last call (attach, detach, swap, swap
    /// failure, crash), oldest first, for the journal.
    pub fn take_events(&mut self) -> Vec<LifecycleEvent> {
        std::mem::take(&mut self.events)
    }

    /// What the last applied reload did.
    #[must_use]
    pub const fn last_reload(&self) -> Option<&ReloadReport> {
        self.last_reload.as_ref()
    }

    /// Hands every reading the host makes to `sink` from now on.
    pub fn set_sink(&mut self, sink: Box<dyn ReadingSink>) {
        self.sink = sink;
    }

    /// What the sink reports about itself.
    #[must_use]
    pub fn sink_status(&self) -> Option<SinkStatus> {
        self.sink.status()
    }

    /// Also records every reading the host releases from now on, with its
    /// origin, in `recorder` (the persistent reading store).
    pub fn set_recorder(&mut self, recorder: Box<dyn ReadingRecorder>) {
        self.recorder = Some(recorder);
    }

    /// The reading store behind the recorder, if there is one (#417).
    #[must_use]
    pub fn reading_store(&self) -> Option<&crate::store::ReadingStore> {
        self.recorder.as_ref().and_then(|r| r.reading_store())
    }

    /// What the recorder reports about itself, if there is one.
    #[must_use]
    pub fn recorder_status(&self) -> Option<crate::store::StoreStats> {
        self.recorder.as_ref().and_then(|r| r.status())
    }

    /// The configuration.
    #[must_use]
    pub const fn config(&self) -> &Config {
        &self.config
    }

    /// The clock's time now.
    #[must_use]
    pub fn now(&self) -> UtcNanos {
        self.clock.now()
    }

    /// The clock.
    #[must_use]
    pub fn clock(&self) -> &Arc<dyn Clock> {
        &self.clock
    }

    /// The instruments, in configuration order.
    #[must_use]
    pub fn slots(&self) -> &[Slot] {
        &self.slots
    }

    /// The instrument with this id.
    #[must_use]
    pub fn slot(&self, id: &str) -> Option<&Slot> {
        self.slots.iter().find(|s| s.config.id.as_str() == id)
    }

    /// The pairs, in configuration order.
    #[must_use]
    pub fn pairs(&self) -> &[PairStatus] {
        &self.pairs
    }

    /// Host-computed energy, per power meter id.
    pub fn energy(&self) -> impl Iterator<Item = (&Ident, &Energy)> {
        self.energy
            .iter()
            .map(|(i, e)| (&self.slots[*i].config.id, e))
    }

    /// Joints detected on the irons, oldest first, at most [`JOINTS_MAX`].
    #[must_use]
    pub const fn joints(&self) -> &VecDeque<Joint> {
        &self.joints
    }

    /// Iron samples the joint detector refused (time going back).
    #[must_use]
    pub const fn joint_samples_refused(&self) -> u64 {
        self.joint_samples_refused
    }

    /// Readings over the bench's voltage limit so far, and the latest one.
    #[must_use]
    pub const fn limit_exceptions(&self) -> (u64, Option<&LimitException>) {
        (self.exceptions, self.last_exception.as_ref())
    }

    /// The configuration-change log, oldest first.
    #[must_use]
    pub const fn config_log(&self) -> &VecDeque<ConfigLogEntry> {
        &self.config_log
    }

    /// Readings made so far, and how many of them earned the measured tier.
    #[must_use]
    pub const fn readings_made(&self) -> (u64, u64) {
        (self.readings, self.measured)
    }

    /// Readings held for their pairs now.
    #[must_use]
    pub fn held(&self) -> usize {
        self.held.len()
    }

    /// Ticks run so far.
    #[must_use]
    pub const fn ticks(&self) -> u64 {
        self.ticks
    }

    /// When the next instrument is due, or a held reading must be released.
    #[must_use]
    pub fn next_due(&self) -> Option<UtcNanos> {
        let polls = self
            .slots
            .iter()
            .filter(|s| !s.is_detached())
            .map(|s| s.next_due.as_unix_nanos());
        let held = self.held.iter().map(|h| h.deadline.saturating_add(1));
        polls.chain(held).min().map(UtcNanos::from_unix_nanos)
    }

    /// One pass of the loop: services every instrument that is due, checks
    /// the pairs touched by new observations, releases held readings whose
    /// checks are done or whose time is up, stamps their tiers and hands
    /// them on.
    pub fn tick(&mut self) -> TickReport {
        let now = self.clock.now();
        self.ticks = self.ticks.saturating_add(1);
        let mut report = TickReport::default();
        let mut fresh: Vec<(usize, Observation)> = Vec::new();
        for i in 0..self.slots.len() {
            if self.slots[i].is_detached()
                || self.slots[i].next_due.as_unix_nanos() > now.as_unix_nanos()
            {
                continue;
            }
            report.serviced += 1;
            let period = ns_i64(ms_to_ns(self.slots[i].config.poll_ms));
            self.slots[i].next_due = now.saturating_add_nanos(period);
            let start = fresh.len();
            self.service(i, now, &mut fresh);
            self.feed_energy(i, &fresh[start..]);
            self.note_crash(i, now);
            if self.slots[i].on_current_function() == Some(true) {
                self.slots[i].last_current = Some(now);
            }
        }
        // The newest observation per source becomes its channel's latest,
        // before the pairs are checked.
        for (i, o) in &fresh {
            let slot = &mut self.slots[*i];
            let key = o.source_id.as_str().to_owned();
            match slot.channels.get_mut(&key) {
                Some(c) => c.latest = o.clone(),
                None => {
                    slot.channels.insert(
                        key,
                        Channel {
                            latest: o.clone(),
                            history: VecDeque::new(),
                        },
                    );
                }
            }
        }
        for (i, o) in fresh {
            let pairs: Vec<usize> = self
                .pairs
                .iter()
                .enumerate()
                .filter(|(_, p)| {
                    p.config.a.source == o.source_id || p.config.b.source == o.source_id
                })
                .map(|(n, _)| n)
                .collect();
            if pairs.is_empty() {
                self.release(i, o, Trust::Unverified, &mut report);
                continue;
            }
            let skew = pairs
                .iter()
                .map(|p| ms_to_ns(self.pairs[*p].config.max_skew_ms))
                .max()
                .unwrap_or(0);
            let deadline = o.received_at.as_unix_nanos().saturating_add(ns_i64(skew));
            self.next_held = self.next_held.wrapping_add(1);
            self.held.push(Held {
                id: self.next_held,
                slot: i,
                obs: o,
                pairs,
                verdicts: Vec::new(),
                agreed_with: Vec::new(),
                deadline,
            });
        }
        while self.held.len() > MAX_HELD {
            let h = self.held.remove(0);
            self.release(h.slot, h.obs, Trust::Unverified, &mut report);
        }
        // Observations are stamped by the readers with the clock as they
        // arrive, which is after the `now` read at the top of this tick. The
        // freshness test needs a "now" that is not older than any reading it
        // judges, so the pairs are checked, and held readings released,
        // against a read taken after the instruments were serviced (#346).
        // On a clock that stepped back this can still be older than a
        // reading: that reading then counts as from the future and the pair
        // is not comparable, which is the safe outcome.
        let checked_at = self.clock.now();
        self.check_pairs(checked_at);
        self.release_due(checked_at, &mut report);
        if let Some(recorder) = self.recorder.as_mut() {
            recorder.on_tick(checked_at);
        }
        report
    }

    /// The `ev=metrics` lines that are due now on the host clock: one per
    /// instrument and one for the daemon, once 60 s after the start and then
    /// every 10 minutes. Empty when none is due. The daemon writes them to
    /// stderr.
    pub fn metrics_lines(&mut self) -> Vec<String> {
        let now = self.clock.now();
        if !self.metrics.due(now) {
            return Vec::new();
        }
        let live = self.slots.iter().filter(|s| !s.is_detached());
        let mut lines: Vec<String> = live
            .clone()
            .map(|s| {
                let stats = s.driver.as_ref().and_then(Driver::diag).map(|d| d.stats);
                crate::metrics::metrics_line(s.config.id.as_str(), &s.poll_timing, stats.as_ref())
            })
            .collect();
        lines.push(crate::metrics::sawd_line(
            self.metrics.uptime_s(now),
            live.count(),
        ));
        lines
    }

    /// Makes the reading, checks the limit, hands it on and keeps it.
    fn release(&mut self, i: usize, o: Observation, tier: Trust, report: &mut TickReport) {
        let reading = Reading::from_observation_host_only(o, tier);
        self.check_limit(&reading);
        self.sink.on_reading(&reading);
        if let Some(recorder) = self.recorder.as_mut() {
            let slot = &self.slots[i];
            recorder.record(
                &ReadingOrigin {
                    instrument: &slot.config.id,
                    identity: slot.pinned.as_ref(),
                    now: self.clock.now(),
                    stale_after_ms: slot.stale_after_ms(),
                },
                &reading,
            );
        }
        self.readings = self.readings.saturating_add(1);
        report.readings += 1;
        if tier == Trust::Measured {
            self.measured = self.measured.saturating_add(1);
            report.measured += 1;
        }
        let history = self.config.history;
        if let Some(c) = self.slots[i].channels.get_mut(reading.source_id().as_str()) {
            c.history.push_back(reading);
            while c.history.len() > history {
                c.history.pop_front();
            }
        }
    }

    /// Opens, identifies and polls one instrument, following its health.
    fn service(&mut self, i: usize, now: UtcNanos, fresh: &mut Vec<(usize, Observation)>) {
        let slot = &mut self.slots[i];
        if slot.refused || slot.is_detached() {
            return;
        }
        if slot.driver.is_none() {
            match (slot.opener)() {
                Ok(d) => {
                    if let Driver::Facts(f) = &d {
                        if let Some(state) = f.capture_state() {
                            slot.capture = Some(state);
                        }
                    }
                    if let Driver::Facts(f) = &d {
                        slot.caps = f.capabilities().to_vec();
                    }
                    slot.driver = Some(d);
                    slot.crashes_seen = 0;
                    slot.opens = slot.opens.saturating_add(1);
                }
                Err(e) => {
                    slot.note_error(&e, now);
                    // A tap that a check refused is not retried: the check
                    // would refuse again, and every try is one more look at
                    // a line the bench does not own.
                    if slot.has_capability("capture")
                        && matches!(e, InstrumentError::Unsupported(_))
                    {
                        slot.refused = true;
                        let why = RefusalReason::of(&e);
                        slot.capture = Some(CaptureState::Refused(why));
                        slot.withhold(Withheld::Refused(why), now);
                        return;
                    }
                    if slot.state != SlotState::Withheld(Withheld::IdentityChanged) {
                        slot.withhold(Withheld::OpenFailed, now);
                    }
                    // A port that is not there opens nothing, so it is
                    // looked for every poll; any other failure came after
                    // an open, which is rationed.
                    if !matches!(e, InstrumentError::Absent(_)) {
                        slot.schedule_reopen(now);
                    }
                    return;
                }
            }
        }
        // A silent radar keeps its reader: no identify, only polls.
        let keeping = matches!(
            slot.state,
            SlotState::Withheld(Withheld::Silent | Withheld::Noise)
        ) && slot.driver.is_some();
        if slot.state != SlotState::Serving && !keeping && !Self::identify(slot, now) {
            return;
        }
        let Some(driver) = slot.driver.as_mut() else {
            return;
        };
        let poll_start = self.clock.now();
        let polled = driver.instrument().poll();
        let poll_end = self.clock.now();
        slot.poll_timing
            .record_span(poll_start, poll_end, polled.is_err());
        slot.record_call(polled.as_ref().map(|_| ()), now);
        let crashes = match &slot.driver {
            Some(Driver::Facts(f)) => Some(f.driver_crashes()),
            _ => None,
        };
        if let Some(crashes) = crashes {
            if crashes > slot.crashes_seen {
                slot.crash_new = slot.crash_new.saturating_add(crashes - slot.crashes_seen);
                slot.crashes_seen = crashes;
            }
        }
        if let Some(Driver::Facts(f)) = &slot.driver {
            if let Some(state) = f.capture_state() {
                slot.capture = Some(state);
            }
        }
        let identity_changed = matches!(polled, Err(InstrumentError::IdentityChanged));
        match slot.health.state {
            HealthState::Faulted | HealthState::Absent if slot.radar_hold().is_some() => {
                if let Some(why) = slot.radar_hold() {
                    slot.withhold(why, now);
                }
                return;
            }
            // The reader said the link is gone: that is what it is, however
            // many errors came before (a silent radar whose port vanishes).
            HealthState::Faulted
                if slot.last_error == Some(ErrorKind::Absent) && !slot.health.identity_changed =>
            {
                slot.withhold(Withheld::LinkLost, now);
                slot.drop_driver(now);
                return;
            }
            HealthState::Faulted => {
                Self::fault(slot, now);
                return;
            }
            HealthState::Absent => {
                slot.withhold(Withheld::LinkLost, now);
                slot.drop_driver(now);
                return;
            }
            HealthState::Ok | HealthState::Degraded if identity_changed => {
                slot.note_refused_identity();
                slot.withhold(Withheld::IdentityChanged, now);
                slot.drop_driver(now);
                return;
            }
            HealthState::Ok | HealthState::Degraded => {
                if matches!(
                    slot.state,
                    SlotState::Withheld(Withheld::Silent | Withheld::Noise)
                ) {
                    slot.state = SlotState::Serving;
                    slot.withheld_since = None;
                }
                if slot.health.state == HealthState::Ok {
                    slot.reopen_streak = 0;
                }
            }
        }
        // A partial poll is served: the reader returned what it could read
        // and counted the failure in its health.
        let mut joint = None;
        if let Ok(observations) = polled {
            // The joint watch reads the iron's declared channels from what the
            // poll returned, whichever program made them.
            if let Some(channels) = slot.joint_channels() {
                if let std::collections::btree_map::Entry::Vacant(e) = self.watches.entry(i) {
                    if let Ok(w) = JointWatch::new(JointThresholds::default()) {
                        e.insert(w);
                    }
                }
                joint = Some(crate::joints::sample_on(
                    now,
                    &slot.config.id,
                    &observations,
                    &channels,
                ));
            }
            let prefix = format!("{}/", slot.config.id);
            for o in observations {
                if o.source_id.as_str().starts_with(&prefix) {
                    fresh.push((i, o));
                } else {
                    slot.foreign = slot.foreign.saturating_add(1);
                }
            }
        }
        if let (Some(sampled), Some(watch)) = (joint, self.watches.get_mut(&i)) {
            match sampled {
                crate::joints::Sampled::Incomplete => {}
                crate::joints::Sampled::Refused => {
                    self.joint_samples_refused = self.joint_samples_refused.saturating_add(1);
                }
                crate::joints::Sampled::Sample(sample) => match watch.observe(sample) {
                    Ok(Some(report)) => {
                        self.joints.push_back(Joint {
                            instrument: self.slots[i].config.id.clone(),
                            report,
                        });
                        while self.joints.len() > JOINTS_MAX {
                            self.joints.pop_front();
                        }
                    }
                    Ok(None) => {}
                    Err(_) => {
                        self.joint_samples_refused = self.joint_samples_refused.saturating_add(1);
                    }
                },
            }
        }
    }

    fn fault(slot: &mut Slot, now: UtcNanos) {
        let why = if slot.health.identity_changed {
            slot.note_refused_identity();
            Withheld::IdentityChanged
        } else {
            Withheld::Faulted
        };
        slot.withhold(why, now);
        // A fresh reader is opened and identified, no sooner than the floor.
        slot.drop_driver(now);
    }

    /// Identifies a slot's reader and checks it against the pinned identity.
    /// True when the slot is now serving.
    fn identify(slot: &mut Slot, now: UtcNanos) -> bool {
        let Some(driver) = slot.driver.as_mut() else {
            return false;
        };
        let was = slot.state;
        let outcome = driver.instrument().identify();
        slot.record_call(outcome.as_ref().map(|_| ()), now);
        match outcome {
            Ok(identity) => {
                let same = slot
                    .pinned
                    .as_ref()
                    .is_none_or(|p| p.same_instrument(&identity));
                slot.latest_identity = Some(identity.clone());
                if !same {
                    slot.withhold(Withheld::IdentityChanged, now);
                    slot.drop_driver(now);
                    return false;
                }
                if slot.pinned.is_none() {
                    slot.pinned = Some(identity);
                } else if matches!(was, SlotState::Withheld(_)) {
                    slot.reidentified = slot.reidentified.saturating_add(1);
                }
                slot.state = SlotState::Serving;
                slot.withheld_since = None;
                true
            }
            Err(e) => {
                let why = match e {
                    InstrumentError::IdentityChanged => Withheld::IdentityChanged,
                    _ if was == SlotState::Withheld(Withheld::IdentityChanged) => {
                        Withheld::IdentityChanged
                    }
                    _ => Withheld::IdentifyFailed,
                };
                if matches!(e, InstrumentError::IdentityChanged) {
                    slot.note_refused_identity();
                }
                slot.withhold(why, now);
                if matches!(
                    e,
                    InstrumentError::Absent(_) | InstrumentError::IdentityChanged
                ) || slot.health.state == HealthState::Faulted
                {
                    slot.drop_driver(now);
                }
                false
            }
        }
    }

    /// The current observation of `source`, if its instrument is serving.
    ///
    /// A channel with no new reading for longer than its instrument's stale
    /// bound ([`Slot::stale_after_ms`]) is not current: `read` marks it
    /// stale, so it is no witness for corroboration either (#348).
    fn current(&self, source: &Ident, now: UtcNanos) -> Option<&Observation> {
        self.slots
            .iter()
            .filter(|s| s.is_serving())
            .find_map(|s| {
                s.channels.get(source.as_str()).filter(|c| {
                    now.nanos_since(c.latest.received_at) <= ns_i64(ms_to_ns(s.stale_after_ms()))
                })
            })
            .map(|c| &c.latest)
    }

    /// Checks each held reading against the current reading of the other
    /// side of each of its pairs.
    fn check_pairs(&mut self, now: UtcNanos) {
        for k in 0..self.held.len() {
            for p in self.held[k].pairs.clone() {
                if self.held[k].verdicts.iter().any(|(q, _)| *q == p) {
                    continue;
                }
                let config = &self.pairs[p].config;
                let this_is_a = config.a.source == self.held[k].obs.source_id;
                let other = if this_is_a { &config.b } else { &config.a };
                let Some(partner) = self.current(&other.source, now).cloned() else {
                    continue;
                };
                let (a, b) = if this_is_a {
                    (&self.held[k].obs, &partner)
                } else {
                    (&partner, &self.held[k].obs)
                };
                let pair = &self.pairs[p];
                // The one call site of the cross-check.
                let verdict = match corroborate_fresh(
                    a,
                    b,
                    pair.tolerance,
                    ms_to_ns(pair.config.max_skew_ms),
                    now,
                    ms_to_ns(pair.config.max_age_ms),
                )
                .agreement
                {
                    Agreement::Agree => PairVerdict::Agree,
                    Agreement::Disagree => PairVerdict::Disagree,
                    Agreement::NotComparable(why) => PairVerdict::NotComparable(why),
                };
                let check = PairCheck {
                    verdict,
                    at: now,
                    a: Some(a.clone()),
                    b: Some(b.clone()),
                };
                // The partner may be held too: it gets the same verdict, so
                // the pair is counted once.
                let partner_held = self
                    .held
                    .iter()
                    .position(|h| h.obs == partner && !h.verdicts.iter().any(|(q, _)| *q == p));
                let pair = &mut self.pairs[p];
                match verdict {
                    PairVerdict::Agree => pair.agree = pair.agree.saturating_add(1),
                    PairVerdict::Disagree => {
                        pair.disagree = pair.disagree.saturating_add(1);
                        pair.last_disagreement = Some(now);
                    }
                    PairVerdict::NotComparable(_) => {
                        pair.not_comparable = pair.not_comparable.saturating_add(1);
                    }
                    PairVerdict::Waiting(_) => {}
                }
                pair.last = Some(check);
                self.held[k].verdicts.push((p, verdict));
                if let Some(j) = partner_held {
                    self.held[j].verdicts.push((p, verdict));
                    if verdict == PairVerdict::Agree {
                        let (ik, ij) = (self.held[k].id, self.held[j].id);
                        self.held[k].agreed_with.push(ij);
                        self.held[j].agreed_with.push(ik);
                    }
                }
            }
        }
    }

    /// Releases held readings whose pairs are all checked (and whose agreeing
    /// partners are ready too), or whose time is up.
    fn release_due(&mut self, now: UtcNanos, report: &mut TickReport) {
        let now = now.as_unix_nanos();
        let n = self.held.len();
        let expired: Vec<bool> = self.held.iter().map(|h| now > h.deadline).collect();
        let complete: Vec<bool> = self
            .held
            .iter()
            .map(|h| {
                h.pairs
                    .iter()
                    .all(|p| h.verdicts.iter().any(|(q, _)| q == p))
            })
            .collect();
        let index = |id: u64, held: &[Held]| held.iter().position(|h| h.id == id);
        // Blocked: waiting for a check, or agreeing with a reading that is.
        let mut blocked: Vec<bool> = (0..n).map(|k| !complete[k] && !expired[k]).collect();
        // Tainted: a disagreement, or agreeing with a reading that has one.
        let mut tainted: Vec<bool> = self
            .held
            .iter()
            .map(|h| h.verdicts.iter().any(|(_, v)| *v == PairVerdict::Disagree))
            .collect();
        loop {
            let mut changed = false;
            for k in 0..n {
                for id in &self.held[k].agreed_with {
                    let Some(j) = index(*id, &self.held) else {
                        continue;
                    };
                    if blocked[j] && !blocked[k] && !expired[k] {
                        blocked[k] = true;
                        changed = true;
                    }
                    if tainted[j] && !tainted[k] {
                        tainted[k] = true;
                        changed = true;
                    }
                }
            }
            if !changed {
                break;
            }
        }
        // A reading that waited out its time records the pairs that never
        // got a partner.
        for k in 0..n {
            if !expired[k] || complete[k] {
                continue;
            }
            for p in self.held[k].pairs.clone() {
                if self.held[k].verdicts.iter().any(|(q, _)| *q == p) {
                    continue;
                }
                let side = if self.pairs[p].config.a.source == self.held[k].obs.source_id {
                    PairSide::B
                } else {
                    PairSide::A
                };
                let pair = &mut self.pairs[p];
                pair.last = Some(PairCheck {
                    verdict: PairVerdict::Waiting(side),
                    at: UtcNanos::from_unix_nanos(now),
                    a: (side == PairSide::B).then(|| self.held[k].obs.clone()),
                    b: (side == PairSide::A).then(|| self.held[k].obs.clone()),
                });
            }
        }
        let mut keep = Vec::new();
        let held = std::mem::take(&mut self.held);
        for (k, h) in held.into_iter().enumerate() {
            if blocked[k] {
                keep.push(h);
                continue;
            }
            let agreed = h.verdicts.iter().any(|(_, v)| *v == PairVerdict::Agree);
            let tier = if agreed && !tainted[k] {
                Trust::Measured
            } else {
                Trust::Unverified
            };
            self.release(h.slot, h.obs, tier, report);
        }
        self.held = keep;
    }

    /// Feeds a power meter's new VBUS and IBUS into its integrator.
    fn feed_energy(&mut self, i: usize, fresh: &[(usize, Observation)]) {
        let Some(energy) = self.energy.get_mut(&i) else {
            return;
        };
        let id = self.slots[i].config.id.as_str();
        let find = |channel: &str| {
            let source = format!("{id}/{channel}");
            fresh
                .iter()
                .rev()
                .find(|(_, o)| o.source_id.as_str() == source)
                .map(|(_, o)| o)
        };
        let (Some(v), Some(c)) = (find(CHANNEL_VBUS), find(CHANNEL_IBUS)) else {
            return;
        };
        let sample = match (parse_milli(v.value.text()), parse_milli(c.value.text())) {
            (Some(millivolts), Some(milliamps))
                if v.unit.as_ref().is_some_and(|u| u.as_str() == UNIT_VOLT)
                    && c.unit.as_ref().is_some_and(|u| u.as_str() == UNIT_AMP) =>
            {
                Sample {
                    time_ns: v.received_at.as_unix_nanos(),
                    millivolts,
                    milliamps,
                }
            }
            _ => {
                energy.refused = energy.refused.saturating_add(1);
                return;
            }
        };
        match energy.integrator.push(sample) {
            Ok(()) => {
                energy.since.get_or_insert(v.received_at);
            }
            Err(
                IntegratorError::TimeWentBackwards { .. } | IntegratorError::NegativeVoltage { .. },
            ) => {
                energy.refused = energy.refused.saturating_add(1);
            }
        }
    }

    fn check_limit(&mut self, reading: &Reading) {
        let volts = reading.unit().is_some_and(|u| u.as_str() == UNIT_VOLT);
        // For the comparison only: the reading keeps its exact text.
        if volts && reading.value().as_f64().abs() > self.config.max_volts.as_f64() {
            self.exceptions = self.exceptions.saturating_add(1);
            self.last_exception = Some(LimitException {
                reading: reading.clone(),
            });
        }
    }

    /// Asks a configurable instrument (the meter) to change one of its own
    /// settings. Classed first by the reader's [`ConfigEffect`]: a change that
    /// applies a stimulus is refused unless the operator's file sets
    /// `allow_stimulus = true` (decision #311). Every request is logged with
    /// its effect, refused or not.
    ///
    /// Not served as an MCP tool: the S.A.W. MVP's tool list is read class
    /// only (see the crate docs and #272).
    ///
    /// # Errors
    ///
    /// [`ConfigureRefusal`] when the change was not made.
    pub fn configure(
        &mut self,
        instrument: &str,
        change: &ConfigChange,
    ) -> Result<ConfigOutcome, ConfigureRefusal> {
        let at = self.clock.now();
        let allow = self.config.allow_stimulus;
        let Some(slot) = self
            .slots
            .iter_mut()
            .find(|s| s.config.id.as_str() == instrument)
        else {
            return Err(ConfigureRefusal::UnknownInstrument);
        };
        let id = slot.config.id.clone();
        let (effect, result) = Self::configure_slot(slot, change, allow, at);
        let logged = match &result {
            Ok(o) => ConfigResult::Applied {
                confirmed: o.confirmed,
            },
            Err(r) => ConfigResult::Refused(r.clone()),
        };
        self.config_log.push_back(ConfigLogEntry {
            at,
            instrument: id,
            change: change.clone(),
            effect,
            result: logged,
        });
        while self.config_log.len() > CONFIG_LOG_MAX {
            self.config_log.pop_front();
        }
        result
    }

    fn configure_slot(
        slot: &mut Slot,
        change: &ConfigChange,
        allow_stimulus: bool,
        at: UtcNanos,
    ) -> (
        Option<ConfigEffect>,
        Result<ConfigOutcome, ConfigureRefusal>,
    ) {
        if !slot.is_serving() {
            return (None, Err(ConfigureRefusal::NotServing(slot.state)));
        }
        let Some(Driver::Facts(facts)) = slot.driver.as_mut() else {
            return (None, Err(ConfigureRefusal::NotConfigurable));
        };
        // Read before the settings are borrowed; asking changes nothing.
        let dial = facts.dial_effect();
        let Some(meter) = facts.configurable() else {
            return (None, Err(ConfigureRefusal::NotConfigurable));
        };
        let effect = match meter.effect_of(change) {
            Ok(effect) => effect,
            Err(InstrumentError::Unsupported(why)) => {
                return (None, Err(ConfigureRefusal::Unsupported(why)))
            }
            Err(e) => return (None, Err(ConfigureRefusal::Failed(ErrorKind::of(&e)))),
        };
        if effect == ConfigEffect::AppliesStimulus && !allow_stimulus {
            return (Some(effect), Err(ConfigureRefusal::StimulusNotAllowed));
        }
        // The class of a range or rate change depends on the dial (#332):
        // only a change of function to an instrument-only function is made
        // while the dial is on, or may be on, a stimulus function.
        if !allow_stimulus && change.setting.as_str() != "function" {
            let raised = match dial {
                Some(ConfigEffect::InstrumentOnly) => None,
                Some(ConfigEffect::AppliesStimulus) => {
                    Some(ConfigureRefusal::DialOnStimulusFunction)
                }
                None => Some(ConfigureRefusal::DialFunctionUnknown),
            };
            if let Some(refusal) = raised {
                return (Some(ConfigEffect::AppliesStimulus), Err(refusal));
            }
        }
        let outcome = meter.configure(change);
        slot.record_call(outcome.as_ref().map(|_| ()), at);
        if slot.health.state == HealthState::Faulted {
            Self::fault(slot, at);
        }
        (
            Some(effect),
            outcome.map_err(|e| match e {
                InstrumentError::Unsupported(why) if why == sawbones_instrument::DIAL_MOVED => {
                    ConfigureRefusal::DialMoved
                }
                InstrumentError::Unsupported(why) => ConfigureRefusal::Unsupported(why),
                e => ConfigureRefusal::Failed(ErrorKind::of(&e)),
            }),
        )
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn regression_666_a_rejected_instrument_error_logs_its_reason() {
        let e = InstrumentError::Rejected(WorldText::new(
            "attribute resolves outside the directory",
            200,
        ));
        let line = instrument_error_line("psu1", &e, 0);
        assert!(line
            .starts_with("saw1 lvl=warn comp=sawd ev=instrument.error inst=psu1 kind=rejected "));
        assert!(line.contains("reason=\"instrument refused the request\""));
        assert!(line.contains("drv_text=\"attribute resolves outside the directory\""));
        // The Display the agents see is unchanged.
        assert_eq!(e.to_string(), "instrument refused the request");
    }

    #[test]
    fn instrument_error_details_by_kind() {
        let t = instrument_error_line("a", &InstrumentError::Timeout { waited_ms: 250 }, 0);
        assert!(t.contains("kind=timeout") && t.contains("drv_text=250"));
        let i = instrument_error_line("a", &InstrumentError::Io("EIO".into()), 0);
        assert!(i.contains("kind=io") && i.contains("drv_text=EIO"));
        let n = instrument_error_line("a", &InstrumentError::Absent("no node".into()), 0);
        assert!(n.contains("kind=absent") && n.contains("drv_text=\"no node\""));
        let c = instrument_error_line("a", &InstrumentError::IdentityChanged, 0);
        assert!(c.contains("kind=identity_changed") && !c.contains("drv_text"));
    }

    #[test]
    fn an_instrument_error_line_has_the_shared_crates_format() {
        let line = instrument_error_line("a b", &InstrumentError::Io("x\ny".into()), 3);
        assert_eq!(
            line,
            "saw1 lvl=warn comp=sawd ev=instrument.error inst=\"a b\" kind=io \
             reason=\"link error: x?y\" suppressed=3 drv_text=x?y"
        );
        assert_eq!(
            sawbones_telemetry::line_head(&line),
            Some((Level::Warn, "sawd"))
        );
        let long = instrument_error_line("a", &InstrumentError::Io("\u{e9}".repeat(300)), 0);
        let text = long.split(" drv_text=").nth(1).unwrap_or("");
        assert!(text.len() <= 160, "{}", text.len());
    }

    #[test]
    fn a_rebuilt_slot_starts_its_poll_timing_over() {
        let config = crate::config::parse(
            "[[instrument]]\nid = \"probe1\"\nkind = \"ds18b20\"\nsysfs = \"/sys/bus/w1/devices/28-00000000abcd\"\n",
        )
        .expect("a valid synthetic config");
        let first = config.instruments[0].clone();
        let opener: Opener = Box::new(|| Err(InstrumentError::Io("none".into())));
        let mut slot = Slot::fresh(first, opener, at(0));
        slot.poll_timing.record(40, false);
        slot.poll_timing.record(2500, true);
        slot.next_due = at(900);
        assert_eq!(slot.poll_timing.count, 2);
        slot.restart_polling(at(100));
        assert_eq!(slot.next_due, at(100));
        assert_eq!(slot.poll_timing, crate::metrics::PollTiming::default());
    }

    fn at(secs: i64) -> UtcNanos {
        UtcNanos::from_unix_nanos(secs * 1_000_000_000)
    }

    fn at_ms(ms: i64) -> UtcNanos {
        UtcNanos::from_unix_nanos(ms * 1_000_000)
    }

    #[test]
    fn a_detail_that_changes_every_poll_logs_once_a_minute_and_counts_the_rest() {
        let mut log = ErrorLog::default();
        // First error: always written.
        assert_eq!(log.note(true, outside_key("d0"), at(0)), Some(0));
        // A new detail every second for 59 s: nothing written.
        for i in 1..60 {
            assert_eq!(log.note(false, outside_key(&format!("d{i}")), at(i)), None);
        }
        // The same detail again is not a change.
        assert_eq!(log.note(false, outside_key("d59"), at(59)), None);
        // At the minute the next change is written, with the count.
        assert_eq!(log.note(false, outside_key("d60"), at(60)), Some(59));
        // A change of kind is always written.
        assert_eq!(log.note(true, outside_key("x"), at(61)), Some(0));
    }

    #[test]
    fn a_kind_that_flips_every_poll_is_capped_per_minute_and_counted() {
        let mut log = ErrorLog::default();
        let mut written = Vec::new();
        // Kinds alternate every poll, twice a second, for 30 s.
        for i in 0..60 {
            if let Some(n) = log.note(true, outside_key(&format!("k{}", i % 2)), at_ms(i * 500)) {
                written.push((i, n));
            }
        }
        assert_eq!(written.len(), 10, "{written:?}");
        assert!(written.iter().all(|&(_, n)| n == 0));
        // The next window's first line carries the 50 left out.
        assert_eq!(log.note(true, outside_key("k0"), at_ms(60_000)), Some(50));
    }

    #[test]
    fn error_and_ok_taking_turns_is_capped_too() {
        let mut log = ErrorLog::default();
        let mut written = 0;
        for i in 0..40 {
            // An ok poll, then an error, every second.
            log.reset_detail();
            if log.note(true, outside_key("same"), at(i)).is_some() {
                written += 1;
            }
        }
        assert_eq!(written, 10);
        log.reset_detail();
        assert_eq!(log.note(true, outside_key("same"), at(60)), Some(30));
    }

    #[test]
    fn outside_text_is_printable_ascii_only() {
        assert_eq!(sanitize_outside("a\u{e9}\u{202e}b\n\u{7f}c"), "a??b??c");
        assert_eq!(outside_key("\u{e9}"), outside_key("\u{e8}"));
    }

    #[test]
    fn a_suppressed_count_is_written_on_the_line() {
        let e = InstrumentError::Io("EIO".into());
        assert!(instrument_error_line("a", &e, 3).contains(" suppressed=3 "));
        assert!(!instrument_error_line("a", &e, 0).contains("suppressed"));
    }

    #[test]
    fn parse_milli_takes_exact_decimals_only() {
        let good = [
            ("5.012", 5012),
            ("5", 5000),
            ("0.25", 250),
            ("-0.250", -250),
            ("+1.5", 1500),
            ("0.001", 1),
            ("-0", 0),
            ("123456789012345", 123_456_789_012_345_000),
            ("5.", 5000),
        ];
        for (text, want) in good {
            assert_eq!(parse_milli(text), Some(want), "{text}");
        }
        for bad in [
            "",
            "-",
            ".5",
            "5.0123",
            "1e3",
            "5,0",
            " 5",
            "5 ",
            "--1",
            "0x10",
            "1234567890123456",
            "٣",
            "+",
            "-.5",
        ] {
            assert_eq!(parse_milli(bad), None, "{bad:?}");
        }
    }

    #[test]
    fn withheld_reasons_say_what_to_do_about_an_identity_change() {
        let text = SlotState::Withheld(Withheld::IdentityChanged).describe();
        assert!(text.starts_with("withheld: "));
        assert!(text.contains("pinned"));
        assert_eq!(SlotState::Serving.describe(), "serving");
    }

    #[test]
    fn the_dial_refusals_say_why_and_what_to_do() {
        let on = ConfigureRefusal::DialOnStimulusFunction.to_string();
        assert!(on.contains("Turn the dial to a non-stimulus function"));
        assert!(on.contains("#311"));
        assert!(!on.contains("allow_stimulus"));
        let unknown = ConfigureRefusal::DialFunctionUnknown.to_string();
        assert!(unknown.contains("does not know"));
        assert!(unknown.contains("non-stimulus function"));
    }

    #[test]
    fn the_stimulus_refusal_names_decision_311() {
        let text = ConfigureRefusal::StimulusNotAllowed.to_string();
        assert!(text.contains("#311"));
        assert!(text.contains("the person turns the dial"));
        // On purpose (#332 review): no refusal an agent reads points it at
        // the override, which stays off on the S.A.W. MVP.
        assert!(!text.contains("allow_stimulus"));
        let on = ConfigureRefusal::DialOnStimulusFunction.to_string();
        assert!(!on.contains("allow_stimulus"));
    }
}
