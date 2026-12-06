//! The tap as a driver program (#534, step 6).
//!
//! `sawd` holds the serial port, read-only, and reads it itself. What it
//! reads goes two places, in this order: into the capture file, through the
//! daemon's own bounded writer ([`sawbones_capture::CaptureWriter`]), and then
//! on to the driver as `link_data`. The driver has no file access and no way
//! to write anything; it counts frames. So:
//!
//! - [`CapturingLink`] is the listen-only link the supervisor reads. Each
//!   read is checked against the caps first (bytes, time on the daemon's
//!   clock, chunks), cut short to land exactly on the byte cap, written to the
//!   capture, and only then handed on. After a cap or a write failure it reads
//!   nothing more, so the capture file and the driver's counters are final
//!   together.
//! - [`DriverTap`] is the host's [`Instrument`] for the tap. The two counters
//!   the driver decodes (`frames_crc_ok`, `unframed_runs`) come from the
//!   driver, checked against its manifest by the supervisor. Every other
//!   counter in the module table of [`crate::taps`] (`bytes`, `chunks`,
//!   `quiet_reads`, `file_bytes`, `last_byte_unix_s`, `capturing`) is made
//!   here from what the daemon itself did, and so is the [`CaptureState`].
//!
//! `quiet_reads` counts link reads in a row that heard nothing (the daemon
//! reads the link more often than the in-process tap did, so the number runs
//! faster). The read cap counts reads that heard something (chunks), not
//! empty ones, so an idle line never ends a capture early.

use std::io::{self, Write};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex, MutexGuard};
use std::time::Duration;

use sawbones_capture::{CaptureHeader, CaptureWriter, Chunk, Limits};
use sawbones_instrument::vocab::quantity;
use sawbones_instrument::{
    provenance, Clock, Health, HealthCounters, HealthState, Identity, Instrument, InstrumentError,
    InstrumentKind, ListenLink,
};
use sawbones_reading::{
    DecimalValue, Ident, Observation, TimestampQuality, Transport, UnitBasis, UtcNanos,
};

use sawbones_driver_host::{RemoteInstrument, SwapTo, Widening};

use super::vocab_names::{BYTES, CAPTURING, CHUNKS, FILE_BYTES, LAST_BYTE_UNIX_S, QUIET_READS};
use super::{TapSettings, CLOCK_UNCERTAINTY_NS};
use crate::host::{DriverFacts, DriverRun, SwapFailure};
use crate::taps::CaptureState;

/// The most reads that heard something one tap makes in one capture (the tap
/// crate's default read cap).
pub const MAX_CHUNK_READS: u64 = 1_000_000;

/// Why a capture stopped, as the daemon decided.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Stop {
    ByteCap,
    Duration,
    ReadCap,
}

/// A writer that counts what it wrote, for the capture file's size without
/// asking the file system.
struct CountingSink {
    inner: Box<dyn Write + Send>,
    written: Arc<AtomicU64>,
}

impl Write for CountingSink {
    fn write(&mut self, buf: &[u8]) -> io::Result<usize> {
        let n = self.inner.write(buf)?;
        self.written.fetch_add(n as u64, Ordering::Relaxed);
        Ok(n)
    }

    fn flush(&mut self) -> io::Result<()> {
        self.inner.flush()
    }
}

/// What the link and the tap share: the capture and its counters.
struct Core {
    writer: CaptureWriter<CountingSink>,
    file_bytes: Arc<AtomicU64>,
    clock: Arc<dyn Clock>,
    max_duration: Duration,
    max_bytes: u64,
    started_at: Option<UtcNanos>,
    bytes: u64,
    chunks: u64,
    quiet_reads: u64,
    last_byte_at: Option<UtcNanos>,
    stopped: Option<Stop>,
    write_failed: bool,
    /// Bytes heard since the tap last looked.
    heard: bool,
    /// A read of the port failed since the tap last looked.
    link_error: Option<io::ErrorKind>,
}

impl Core {
    /// Checks the bounds; sets `stopped` if one is reached.
    fn check_bounds(&mut self, now: UtcNanos) {
        if self.stopped.is_some() {
            return;
        }
        let started = *self.started_at.get_or_insert(now);
        let elapsed = u128::try_from(now.nanos_since(started)).unwrap_or(0);
        self.stopped = if self.bytes >= self.max_bytes {
            Some(Stop::ByteCap)
        } else if elapsed >= self.max_duration.as_nanos() {
            Some(Stop::Duration)
        } else if self.chunks >= MAX_CHUNK_READS {
            Some(Stop::ReadCap)
        } else {
            None
        };
    }
}

fn lock(core: &Mutex<Core>) -> MutexGuard<'_, Core> {
    // A panic elsewhere cannot leave the counters in a state worth refusing.
    core.lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner)
}

/// The receive-only link the supervisor reads for a tap driver: reads the
/// port, writes the capture, passes the bytes on.
pub struct CapturingLink<L: ListenLink + Send> {
    inner: L,
    core: Arc<Mutex<Core>>,
}

impl<L: ListenLink + Send> ListenLink for CapturingLink<L> {
    fn read(&mut self, buf: &mut [u8], timeout: Duration) -> io::Result<usize> {
        let mut core = lock(&self.core);
        let now = core.clock.now();
        core.check_bounds(now);
        if core.stopped.is_some() || core.write_failed {
            // Stopped: the port is not read any more, and the driver hears
            // nothing more either.
            return Ok(0);
        }
        // Cut to land exactly on the byte cap and inside one chunk.
        let remaining = core.max_bytes.saturating_sub(core.bytes);
        let window = buf
            .len()
            .min(usize::try_from(remaining).unwrap_or(usize::MAX))
            .min(core.writer.limits().max_chunk_bytes);
        let Some(window) = buf.get_mut(..window) else {
            return Ok(0);
        };
        let n = match self.inner.read(window, timeout) {
            Ok(n) => n.min(window.len()),
            Err(e) => {
                core.link_error = Some(e.kind());
                return Err(e);
            }
        };
        if n == 0 {
            core.quiet_reads = core.quiet_reads.saturating_add(1);
            return Ok(0);
        }
        let at = core.clock.now();
        let Some(heard) = window.get(..n) else {
            return Ok(0);
        };
        let chunk = Chunk {
            received_at: at,
            bytes: heard.to_vec(),
        };
        // The capture first. A write failure is final: bytes must not go
        // missing from the middle of a capture without a trace, so the
        // driver is not given them either.
        if core.writer.write_chunk(&chunk).is_err() {
            core.write_failed = true;
            return Ok(0);
        }
        core.bytes = core.bytes.saturating_add(n as u64);
        core.chunks = core.chunks.saturating_add(1);
        core.quiet_reads = 0;
        core.last_byte_at = Some(at);
        core.heard = true;
        Ok(n)
    }
}

/// The tap's end of the shared capture.
#[derive(Clone)]
pub struct TapCapture {
    core: Arc<Mutex<Core>>,
}

/// What the tap reads off the shared capture at a poll.
struct Snapshot {
    bytes: u64,
    chunks: u64,
    quiet_reads: u64,
    file_bytes: u64,
    last_byte_at: Option<UtcNanos>,
    stopped: Option<Stop>,
    write_failed: bool,
    heard: bool,
    link_error: Option<io::ErrorKind>,
}

impl TapCapture {
    /// Makes the capture over `out` (the header is written now) and the link
    /// that feeds it, over `link`.
    ///
    /// # Errors
    ///
    /// [`InstrumentError::Io`] if the capture header cannot be written.
    pub fn new<L: ListenLink + Send, W: Write + Send + 'static>(
        label: &Ident,
        settings: &TapSettings,
        link: L,
        out: W,
        clock: &Arc<dyn Clock>,
    ) -> Result<(CapturingLink<L>, TapCapture), InstrumentError> {
        let file_bytes = Arc::new(AtomicU64::new(0));
        let sink = CountingSink {
            inner: Box::new(out),
            written: Arc::clone(&file_bytes),
        };
        let writer = CaptureWriter::new(
            sink,
            CaptureHeader {
                label: label.clone(),
                line_settings: settings.line,
                clock_uncertainty_ns: CLOCK_UNCERTAINTY_NS,
            },
            Limits::DEFAULT,
        )
        .map_err(|_| InstrumentError::Io("capture header".to_owned()))?;
        let core = Arc::new(Mutex::new(Core {
            writer,
            file_bytes,
            clock: Arc::clone(clock),
            max_duration: settings.max_duration,
            max_bytes: settings.max_bytes,
            started_at: None,
            bytes: 0,
            chunks: 0,
            quiet_reads: 0,
            last_byte_at: None,
            stopped: None,
            write_failed: false,
            heard: false,
            link_error: None,
        }));
        Ok((
            CapturingLink {
                inner: link,
                core: Arc::clone(&core),
            },
            TapCapture { core },
        ))
    }

    /// Looks, and takes what is "since the last look".
    fn snapshot(&self, now: UtcNanos) -> Snapshot {
        let mut core = lock(&self.core);
        core.check_bounds(now);
        Snapshot {
            bytes: core.bytes,
            chunks: core.chunks,
            quiet_reads: core.quiet_reads,
            file_bytes: core.file_bytes.load(Ordering::Relaxed),
            last_byte_at: core.last_byte_at,
            stopped: core.stopped,
            write_failed: core.write_failed,
            heard: std::mem::take(&mut core.heard),
            link_error: core.link_error.take(),
        }
    }

    /// Where the capture is, in the host's words.
    pub fn state(&self) -> CaptureState {
        let core = lock(&self.core);
        if core.write_failed {
            return CaptureState::StoppedAtFault;
        }
        match core.stopped {
            Some(Stop::ByteCap) => CaptureState::StoppedAtByteCap,
            Some(Stop::Duration) => CaptureState::StoppedAtTimeCap,
            Some(Stop::ReadCap) => CaptureState::StoppedAtReadCap,
            None if core.bytes == 0 => CaptureState::NothingHeardYet,
            None => CaptureState::Capturing,
        }
    }
}

/// A link error as the instrument contract names it: a missing device node
/// is `Absent` and anything else is a link error. Only the kind is carried.
fn link_error(kind: io::ErrorKind) -> InstrumentError {
    if kind == io::ErrorKind::NotFound {
        InstrumentError::Absent(format!("{kind:?}"))
    } else {
        InstrumentError::Io(format!("{kind:?}"))
    }
}

/// The host's tap instrument over a driver program: the driver's two frame
/// counters, plus every counter the daemon makes from its own capture.
pub struct DriverTap {
    remote: RemoteInstrument,
    capture: TapCapture,
    endpoint: String,
    clock: Arc<dyn Clock>,
    health: HealthCounters,
    final_answer_given: bool,
}

impl std::fmt::Debug for DriverTap {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        // Counters only: a tap's debug output never holds what it heard.
        f.debug_struct("DriverTap")
            .field("id", self.remote.id())
            .field("capture", &self.capture.state())
            .finish_non_exhaustive()
    }
}

impl DriverTap {
    /// A tap over `remote`, the driver the supervisor runs on the
    /// [`CapturingLink`] that feeds `capture`. `endpoint` is the provenance
    /// label (never a port path).
    pub fn new(
        remote: RemoteInstrument,
        capture: TapCapture,
        endpoint: &str,
        clock: &Arc<dyn Clock>,
    ) -> Self {
        DriverTap {
            remote,
            capture,
            endpoint: endpoint.to_owned(),
            clock: Arc::clone(clock),
            health: HealthCounters::new(),
            final_answer_given: false,
        }
    }

    /// `value` as one of the daemon's own counters: quantity `count` (or
    /// `flag`), no unit, a fixed channel.
    fn counter(
        &self,
        channel: &str,
        value: u64,
        quantity_name: &str,
        at: UtcNanos,
    ) -> Result<Observation, InstrumentError> {
        Ok(Observation {
            source_id: sawbones_instrument::vocab::source_id(self.remote.id(), channel)?,
            quantity: Ident::new(quantity_name).map_err(|_| InstrumentError::InvalidId)?,
            value: DecimalValue::parse(&value.to_string())
                .map_err(|_| InstrumentError::Unsupported("counter is not a decimal"))?,
            unit: None,
            unit_basis: UnitBasis::Unknown,
            received_at: at,
            source_timestamp: None,
            timestamp_quality: TimestampQuality::HostReceive {
                uncertainty_ns: CLOCK_UNCERTAINTY_NS,
            },
            // The counts are ours, not the line's: no address, no raw bytes.
            provenance: provenance(Transport::Serial, &self.endpoint, "", b""),
        })
    }
}

impl Instrument for DriverTap {
    fn id(&self) -> &Ident {
        self.remote.id()
    }

    fn kind(&self) -> InstrumentKind {
        InstrumentKind::SerialTap
    }

    /// A tap cannot ask the line who is on it: no model, serial or firmware.
    /// This starts the driver.
    fn identify(&mut self) -> Result<Identity, InstrumentError> {
        match self.remote.identify() {
            Ok(identity) => {
                self.health.record_quiet();
                Ok(identity)
            }
            Err(e) => {
                self.health.record_error(&e);
                Err(e)
            }
        }
    }

    /// One poll: the daemon's counters (the port is read while the driver is
    /// served) and the driver's. Never a byte. After the capture has stopped
    /// and given its final answer it returns nothing, so its readings stop
    /// moving.
    fn poll(&mut self) -> Result<Vec<Observation>, InstrumentError> {
        if self.final_answer_given {
            return Ok(Vec::new());
        }
        let polled = self.remote.poll();
        let now = self.clock.now();
        let snap = self.capture.snapshot(now);
        if snap.write_failed {
            let e = InstrumentError::Io("capture write".to_owned());
            self.health.record_error(&e);
            return Err(e);
        }
        if let Some(kind) = snap.link_error {
            let e = link_error(kind);
            self.health.record_error(&e);
            return Err(e);
        }
        let mut observations = match polled {
            Ok(o) => o,
            Err(e) => {
                self.health.record_error(&e);
                return Err(e);
            }
        };
        if snap.heard {
            self.health.record_ok(now);
        } else {
            self.health.record_quiet();
        }
        let stopped = snap.stopped.is_some();
        if stopped {
            self.final_answer_given = true;
        }
        let mut own = vec![
            (BYTES, snap.bytes, quantity::COUNT),
            (CHUNKS, snap.chunks, quantity::COUNT),
            (FILE_BYTES, snap.file_bytes, quantity::COUNT),
        ];
        // No reads happen any more once stopped: a frozen "quiet reads"
        // would claim a busy line.
        if !stopped {
            own.push((QUIET_READS, snap.quiet_reads, quantity::COUNT));
        }
        if let Some(at) = snap.last_byte_at {
            let seconds = at.as_unix_nanos().max(0) / 1_000_000_000;
            own.push((
                LAST_BYTE_UNIX_S,
                u64::try_from(seconds).unwrap_or(0),
                quantity::COUNT,
            ));
        }
        own.push((CAPTURING, u64::from(!stopped), quantity::FLAG));
        for (channel, value, q) in own {
            observations.push(self.counter(channel, value, q, now)?);
        }
        Ok(observations)
    }

    /// The tap's health, except that a line that has only ever been quiet is
    /// not `Absent`: the port opened, nothing has been said. A link error
    /// still counts. It is `Degraded`, not `Ok`, while nothing has been heard
    /// and once the tap has stopped capturing.
    fn health(&self) -> Health {
        let mut h = self.health.health();
        if h.state == HealthState::Absent && h.link_errors == 0 {
            h.state = HealthState::Degraded;
        }
        if h.state == HealthState::Ok && !self.capture.state().is_live_and_heard() {
            h.state = HealthState::Degraded;
        }
        h
    }
}

impl DriverFacts for DriverTap {
    fn capabilities(&self) -> &[sawbones_driver_protocol::manifest::Capability] {
        &self.remote.driver().manifest.capabilities
    }
    fn dial_effect(&self) -> Option<sawbones_instrument::ConfigEffect> {
        // No dial: a sensor without settings, or a listen-only tap.
        Some(sawbones_instrument::ConfigEffect::InstrumentOnly)
    }
    fn capture_state(&self) -> Option<CaptureState> {
        Some(self.capture.state())
    }

    fn driver_run(&self) -> Option<DriverRun> {
        Some(crate::readers::driver_run_of(&self.remote))
    }

    fn driver_crashes(&self) -> u64 {
        self.remote.stats().crashes
    }

    fn swap_widening(&self, to: &SwapTo) -> Widening {
        sawbones_driver_host::widening(&self.remote.driver().manifest, &to.driver.manifest)
    }

    fn swap_driver(&mut self, to: SwapTo) -> Result<(), SwapFailure> {
        self.remote
            .swap(to)
            .map_err(crate::readers::swap_failure_of)
    }
}
