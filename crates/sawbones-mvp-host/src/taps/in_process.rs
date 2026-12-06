//! The in-process tap: a [`sawbones_serial_tap::Tap`] over a [`TeeLink`],
//! writing a capture and serving only numbers about it (see the parent
//! module). Built only with the `in-process-taps` feature: the simulated
//! world and the tests. The Pi build runs taps as a driver program
//! ([`super::driver`]) and does not link the tap crate.

use std::cell::{Cell, RefCell};
use std::io::{self, Write};
use std::rc::Rc;
use std::sync::Arc;
use std::time::Duration;

use sawbones_capture::{CaptureHeader, CaptureWriter, Limits};
use sawbones_instrument::vocab::quantity;
use sawbones_instrument::{
    Clock, Health, HealthState, Identity, Instrument, InstrumentError, InstrumentKind, ListenLink,
};
use sawbones_reading::{DecimalValue, Ident, Observation, UtcNanos};
use sawbones_serial_tap::scan::{FrameScanner, Protocols, ScanEvent};
use sawbones_serial_tap::{StopReason, Tap, TapConfig, TapCounters};

use super::vocab_names::{CAPTURING, FILE_BYTES, LAST_BYTE_UNIX_S, QUIET_READS, UNFRAMED_RUNS};
use super::{CaptureState, TapSettings, CLOCK_UNCERTAINTY_NS, MAX_READS_PER_POLL};
use crate::host::DriverFacts;

/// Counters the link keeps about the bytes that pass it. Numbers only.
#[derive(Debug, Default)]
struct LinkStats {
    unframed_runs: u64,
    last_byte_at: Option<UtcNanos>,
}

/// A [`ListenLink`] that passes every read through unchanged and keeps
/// counters on the side: a second frame scanner and the time of the last
/// byte. The bytes go no further than the scanner.
pub struct TeeLink<L: ListenLink> {
    inner: L,
    clock: Arc<dyn Clock>,
    scanner: FrameScanner,
    events: Vec<ScanEvent>,
    stats: Rc<RefCell<LinkStats>>,
}

impl<L: ListenLink> ListenLink for TeeLink<L> {
    fn read(&mut self, buf: &mut [u8], timeout: Duration) -> io::Result<usize> {
        let n = self.inner.read(buf, timeout)?;
        // The tap caps `n` at the buffer it gave, so do the same here.
        let n = n.min(buf.len());
        if let Some(heard) = buf.get(..n).filter(|h| !h.is_empty()) {
            self.scanner.push(heard, &mut self.events);
            let mut stats = self.stats.borrow_mut();
            stats.last_byte_at = Some(self.clock.now());
            let runs = self
                .events
                .drain(..)
                .filter(|e| matches!(e, ScanEvent::Unframed { .. }))
                .count();
            stats.unframed_runs = stats.unframed_runs.saturating_add(runs as u64);
        }
        Ok(n)
    }
}

/// A writer that counts the bytes written to it, for the capture file's
/// size without asking the file system.
#[derive(Debug)]
pub struct CountingWriter<W: Write> {
    inner: W,
    written: Rc<Cell<u64>>,
}

impl<W: Write> CountingWriter<W> {
    /// `inner`, counting into `written`.
    pub fn new(inner: W, written: Rc<Cell<u64>>) -> Self {
        CountingWriter { inner, written }
    }
}

impl<W: Write> Write for CountingWriter<W> {
    fn write(&mut self, buf: &[u8]) -> io::Result<usize> {
        let n = self.inner.write(buf)?;
        self.written
            .set(self.written.get().saturating_add(n as u64));
        Ok(n)
    }

    fn flush(&mut self) -> io::Result<()> {
        self.inner.flush()
    }
}

/// A listen-only tap as the host's [`Instrument`]: a
/// [`sawbones_serial_tap::Tap`] over a [`TeeLink`], writing a capture, and
/// serving only numbers about it (see the module documentation).
pub struct HostTap<L: ListenLink, W: Write> {
    id: Ident,
    tap: Tap<TeeLink<L>, CountingWriter<W>>,
    link: Rc<RefCell<LinkStats>>,
    file_bytes: Rc<Cell<u64>>,
    write_failed: bool,
    final_answer_given: bool,
}

impl<L: ListenLink, W: Write> std::fmt::Debug for HostTap<L, W> {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        // Counters only: a tap's debug output never holds what it heard.
        f.debug_struct("HostTap")
            .field("id", &self.id)
            .field("counters", &self.tap.counters())
            .finish_non_exhaustive()
    }
}

impl<L: ListenLink, W: Write> HostTap<L, W> {
    /// A tap named `id` over `link`, recording to `out`.
    ///
    /// `label` is the operator's label for the capture header and
    /// `endpoint` is the provenance label (never a port path).
    ///
    /// # Errors
    ///
    /// [`InstrumentError::InvalidId`] for an id the readers refuse, and
    /// [`InstrumentError::Io`] if the capture header cannot be written.
    pub fn new(
        id: Ident,
        label: &Ident,
        endpoint: &str,
        settings: &TapSettings,
        link: L,
        out: W,
        clock: &Arc<dyn Clock>,
    ) -> Result<Self, InstrumentError> {
        let file_bytes = Rc::new(Cell::new(0));
        let writer = CaptureWriter::new(
            CountingWriter::new(out, Rc::clone(&file_bytes)),
            CaptureHeader {
                label: label.clone(),
                line_settings: settings.line,
                clock_uncertainty_ns: CLOCK_UNCERTAINTY_NS,
            },
            Limits::DEFAULT,
        )
        .map_err(|_| InstrumentError::Io("capture header".to_owned()))?;
        let stats = Rc::new(RefCell::new(LinkStats::default()));
        let tee = TeeLink {
            inner: link,
            clock: Arc::clone(clock),
            scanner: FrameScanner::new(Protocols::ALL),
            events: Vec::new(),
            stats: Rc::clone(&stats),
        };
        let mut config = TapConfig::new();
        config.max_duration = settings.max_duration;
        config.max_bytes = settings.max_bytes;
        let tap = Tap::new(id.clone(), endpoint, tee, writer, Arc::clone(clock), config)?;
        Ok(HostTap {
            id,
            tap,
            link: stats,
            file_bytes,
            write_failed: false,
            final_answer_given: false,
        })
    }

    /// The tap's running counts.
    #[must_use]
    pub fn counters(&self) -> TapCounters {
        self.tap.counters()
    }
}

/// `value` as an observation on `template`'s pattern: the same time,
/// quantity, provenance and uncertainty, a new fixed channel and an integer.
fn counted(
    template: &Observation,
    id: &Ident,
    channel: &str,
    value: u64,
    quantity_name: &str,
) -> Result<Observation, InstrumentError> {
    let mut o = template.clone();
    o.quantity = Ident::new(quantity_name).map_err(|_| InstrumentError::InvalidId)?;
    o.source_id = sawbones_instrument::vocab::source_id(id, channel)?;
    o.value = DecimalValue::parse(&value.to_string())
        .map_err(|_| InstrumentError::Unsupported("counter is not a decimal"))?;
    Ok(o)
}

impl<L: ListenLink, W: Write> Instrument for HostTap<L, W> {
    fn id(&self) -> &Ident {
        &self.id
    }

    fn kind(&self) -> InstrumentKind {
        InstrumentKind::SerialTap
    }

    /// A tap cannot ask the line who is on it: no model, serial or firmware.
    fn identify(&mut self) -> Result<Identity, InstrumentError> {
        self.tap.identify()
    }

    /// Reads until the line goes quiet (at most [`MAX_READS_PER_POLL`]
    /// reads) and returns the counters in the module table. Never a byte.
    /// After the tap has stopped and given its final answer it returns
    /// nothing, so its readings stop moving.
    fn poll(&mut self) -> Result<Vec<Observation>, InstrumentError> {
        if self.final_answer_given {
            return Ok(Vec::new());
        }
        let mut observations = match self.tap.poll() {
            Ok(o) => o,
            Err(e) => return Err(self.note_failure(e)),
        };
        for _ in 1..MAX_READS_PER_POLL {
            if self.tap.counters().quiet_reads > 0 || self.tap.stopped().is_some() {
                break;
            }
            observations = match self.tap.poll() {
                Ok(o) => o,
                Err(e) => return Err(self.note_failure(e)),
            };
        }
        let stopped = self.tap.stopped().is_some();
        if stopped {
            self.final_answer_given = true;
            // No reads happen any more: a frozen "quiet reads" would claim
            // a busy line.
            observations.retain(|o| !o.source_id.as_str().ends_with(&format!("/{QUIET_READS}")));
        }
        let Some(template) = observations.first().cloned() else {
            return Ok(observations);
        };
        let stats = self.link.borrow();
        let mut extra = vec![
            (UNFRAMED_RUNS, stats.unframed_runs),
            (FILE_BYTES, self.file_bytes.get()),
        ];
        if let Some(at) = stats.last_byte_at {
            let seconds = at.as_unix_nanos().max(0) / 1_000_000_000;
            extra.push((LAST_BYTE_UNIX_S, u64::try_from(seconds).unwrap_or(0)));
        }
        for (channel, value) in extra {
            observations.push(counted(
                &template,
                &self.id,
                channel,
                value,
                quantity::COUNT,
            )?);
        }
        observations.push(counted(
            &template,
            &self.id,
            CAPTURING,
            u64::from(!stopped),
            quantity::FLAG,
        )?);
        Ok(observations)
    }

    /// The tap's health, except that a line that has only ever been quiet
    /// is not `Absent`: the port opened, nothing has been said. A link
    /// error still counts, and a port that went away still reads as absent,
    /// so the host does not drop the tap (and start a new capture file)
    /// because an inverter was silent. It is `Degraded`, not `Ok`, while
    /// nothing has been heard and once the tap has stopped capturing: a tap
    /// that is not capturing is never plainly healthy.
    fn health(&self) -> Health {
        let mut h = self.tap.health();
        if h.state == HealthState::Absent && h.link_errors == 0 {
            h.state = HealthState::Degraded;
        }
        if h.state == HealthState::Ok && !self.capture().is_live_and_heard() {
            h.state = HealthState::Degraded;
        }
        h
    }
}

impl<L: ListenLink, W: Write> HostTap<L, W> {
    /// Notes a failed poll and turns the tap's error into the contract's.
    fn note_failure(&mut self, e: InstrumentError) -> InstrumentError {
        if matches!(&e, InstrumentError::Io(what) if what == "capture write") {
            self.write_failed = true;
        }
        e
    }
}

impl<L: ListenLink, W: Write> HostTap<L, W> {
    fn capture(&self) -> CaptureState {
        if self.write_failed {
            return CaptureState::StoppedAtFault;
        }
        match self.tap.stopped() {
            Some(StopReason::ByteCap) => CaptureState::StoppedAtByteCap,
            Some(StopReason::Duration) => CaptureState::StoppedAtTimeCap,
            Some(StopReason::ReadCap) => CaptureState::StoppedAtReadCap,
            None if self.tap.counters().bytes == 0 => CaptureState::NothingHeardYet,
            None => CaptureState::Capturing,
        }
    }
}

impl<L: ListenLink, W: Write> DriverFacts for HostTap<L, W> {
    fn capabilities(&self) -> &[sawbones_driver_protocol::manifest::Capability] {
        &[sawbones_driver_protocol::manifest::Capability::Capture {}]
    }
    fn dial_effect(&self) -> Option<sawbones_instrument::ConfigEffect> {
        // No dial: a sensor without settings, or a listen-only tap.
        Some(sawbones_instrument::ConfigEffect::InstrumentOnly)
    }
    fn capture_state(&self) -> Option<CaptureState> {
        Some(self.capture())
    }
}
