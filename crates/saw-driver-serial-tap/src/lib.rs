//! # saw-driver-serial-tap: PROVISIONAL
//!
//! The bench's listen-only serial taps as a driver program
//! (`docs/driver-contract.md`, #534, step 6). The daemon holds the port
//! read-only, never writes it, and forwards what it read as `link_data`;
//! this program finds the Modbus RTU and JBD frames in those bytes (the
//! `sawbones-serial-tap` scanner, unchanged) and reports two counters:
//! `frames_crc_ok` and `unframed_runs`.
//!
//! **It has no file access, and it does not write the capture.** The daemon
//! sees every byte, so the daemon records the raw bytes it reads, through its
//! own bounded writer (`sawbones-capture`: the byte cap, the time cap and the
//! file's mode and place are the daemon's), and keeps every other counter
//! (bytes, chunks, quiet reads, file size, last byte time, whether it is still
//! capturing) and the capture state. What a tap heard never leaves that file
//! and never reaches a driver's observation: the two counters here are
//! integers made by counting.
//!
//! Operator settings at `open` (optional): `endpoint`, the label put in
//! provenance and identity (printable, at most 64 bytes; never a port path).
//! The link is named [`LINK_NAME`]. `--sim` replays a synthetic Modbus
//! conversation ([`sim`]).
//!
//! **Not yet run against real hardware.**

#![forbid(unsafe_code)]
#![deny(clippy::indexing_slicing)]

pub mod sim;

use std::collections::BTreeMap;
use std::sync::Arc;
use std::time::Duration;

use sawbones_driver_sdk::{Device, Driver, OpenContext};
use sawbones_instrument::vocab::{self, quantity};
use sawbones_instrument::{
    provenance, Clock, Health, HealthCounters, Identity, Instrument, InstrumentError,
    InstrumentKind, ListenLink, SystemClock,
};
use sawbones_reading::{DecimalValue, Ident, Observation, TimestampQuality, Transport, UnitBasis};
use sawbones_serial_tap::scan::{FrameScanner, Protocols, ScanEvent};

/// The manifest, exactly as admitted (its SHA-256 is in the signed
/// configuration).
pub const MANIFEST: &str = include_str!("../manifest.json");

/// The name of the listen-only serial link the daemon offers.
pub const LINK_NAME: &str = "port";

/// The channel of CRC-valid frames.
pub const CHANNEL_FRAMES: &str = "frames_crc_ok";
/// The channel of unframed runs.
pub const CHANNEL_UNFRAMED: &str = "unframed_runs";

/// The stated bound on how far a chunk's time may lag its bytes, in
/// nanoseconds (USB serial adapters batch bytes). The daemon's own default,
/// not a measurement.
pub const CLOCK_UNCERTAINTY_NS: u64 = 20_000_000;

/// The most reads one poll makes; a poll also stops at the first read that
/// hears nothing.
pub const MAX_READS_PER_POLL: u32 = 64;

/// A listen-only frame counter over a [`ListenLink`].
pub struct TapDecoder<L: ListenLink> {
    id: Ident,
    endpoint: String,
    link: L,
    clock: Arc<dyn Clock>,
    scanner: FrameScanner,
    events: Vec<ScanEvent>,
    frames: u64,
    unframed: u64,
    health: HealthCounters,
}

impl<L: ListenLink> TapDecoder<L> {
    /// A decoder named `id` over `link`.
    ///
    /// # Errors
    ///
    /// [`InstrumentError::InvalidId`] for an id the readers refuse.
    pub fn new(
        id: Ident,
        endpoint: impl Into<String>,
        link: L,
        clock: Arc<dyn Clock>,
    ) -> Result<Self, InstrumentError> {
        vocab::check_instrument_id(&id)?;
        Ok(Self {
            id,
            endpoint: endpoint.into(),
            link,
            clock,
            scanner: FrameScanner::new(Protocols::ALL),
            events: Vec::new(),
            frames: 0,
            unframed: 0,
            health: HealthCounters::new(),
        })
    }

    fn observation(&self, channel: &str, value: u64) -> Result<Observation, InstrumentError> {
        Ok(Observation {
            source_id: vocab::source_id(&self.id, channel)?,
            quantity: Ident::new(quantity::COUNT).map_err(|_| InstrumentError::InvalidId)?,
            value: DecimalValue::parse(&value.to_string())
                .map_err(|_| InstrumentError::Unsupported("counter is not a decimal"))?,
            unit: None,
            unit_basis: UnitBasis::Unknown,
            received_at: self.clock.now(),
            source_timestamp: None,
            timestamp_quality: TimestampQuality::HostReceive {
                uncertainty_ns: CLOCK_UNCERTAINTY_NS,
            },
            // A listen-only tap sends no request, and the counts are ours,
            // not the line's: no address and no raw bytes.
            provenance: provenance(Transport::Serial, &self.endpoint, "", b""),
        })
    }
}

impl<L: ListenLink> Instrument for TapDecoder<L> {
    fn id(&self) -> &Ident {
        &self.id
    }

    fn kind(&self) -> InstrumentKind {
        InstrumentKind::SerialTap
    }

    /// A tap cannot ask the line who is on it: no model, serial or firmware.
    fn identify(&mut self) -> Result<Identity, InstrumentError> {
        self.health.record_quiet();
        Ok(Identity {
            instrument_id: self.id.clone(),
            kind: InstrumentKind::SerialTap,
            endpoint: self.endpoint.clone(),
            claimed: None,
            model: None,
            serial: None,
            firmware: None,
        })
    }

    /// Reads what the daemon forwarded (at most [`MAX_READS_PER_POLL`] reads,
    /// stopping at the first that hears nothing) and returns the two counters.
    /// Never a byte.
    fn poll(&mut self) -> Result<Vec<Observation>, InstrumentError> {
        let mut buf = [0u8; 512];
        let mut heard = false;
        for _ in 0..MAX_READS_PER_POLL {
            match self.link.read(&mut buf, Duration::from_millis(1)) {
                Ok(0) => break,
                Ok(n) => {
                    heard = true;
                    if let Some(bytes) = buf.get(..n) {
                        self.scanner.push(bytes, &mut self.events);
                    }
                    for e in self.events.drain(..) {
                        match e {
                            ScanEvent::Frame(_) => self.frames = self.frames.saturating_add(1),
                            ScanEvent::Unframed { .. } => {
                                self.unframed = self.unframed.saturating_add(1);
                            }
                        }
                    }
                }
                Err(e) => {
                    let err = InstrumentError::Io(format!("{:?}", e.kind()));
                    self.health.record_error(&err);
                    return Err(err);
                }
            }
        }
        if heard {
            self.health.record_ok(self.clock.now());
        } else {
            self.health.record_quiet();
        }
        Ok(vec![
            self.observation(CHANNEL_FRAMES, self.frames)?,
            self.observation(CHANNEL_UNFRAMED, self.unframed)?,
        ])
    }

    fn health(&self) -> Health {
        self.health.health()
    }
}

fn label_ok(text: &str) -> bool {
    (1..=64).contains(&text.len()) && text.bytes().all(|b| (0x20..=0x7e).contains(&b))
}

/// Reads the operator settings, refusing any key it does not know and any
/// value that is not plain printable text. Returns the endpoint label.
///
/// # Errors
///
/// [`InstrumentError::Unsupported`] for an unknown key or a bad value.
pub fn parse_settings(operator: &BTreeMap<String, String>) -> Result<String, InstrumentError> {
    let mut endpoint = None;
    for (key, value) in operator {
        match key.as_str() {
            "endpoint" if label_ok(value) => endpoint = Some(value.clone()),
            "endpoint" => return Err(InstrumentError::Unsupported("bad endpoint label")),
            _ => return Err(InstrumentError::Unsupported("unknown operator setting")),
        }
    }
    Ok(endpoint.unwrap_or_else(|| "serial.tap".to_owned()))
}

/// The SDK driver for the taps.
#[derive(Debug, Clone, Copy, Default)]
pub struct TapDriver {
    /// Replay the synthetic conversation instead of reading the link.
    pub sim: bool,
}

impl Driver for TapDriver {
    fn open(&mut self, ctx: OpenContext) -> Result<Device, InstrumentError> {
        let endpoint = parse_settings(&ctx.settings)?;
        let clock: Arc<dyn Clock> = Arc::new(SystemClock);
        if self.sim {
            return Ok(Device::Plain(Box::new(TapDecoder::new(
                ctx.instrument_id,
                endpoint,
                sim::SimSolar::new(),
                clock,
            )?)));
        }
        let link = ctx
            .links
            .listen(LINK_NAME)
            .ok_or(InstrumentError::Unsupported(
                "the tap driver needs a listen-only serial link named port",
            ))?;
        Ok(Device::Plain(Box::new(TapDecoder::new(
            ctx.instrument_id,
            endpoint,
            link,
            clock,
        )?)))
    }
}

/// The program: `[--sim] [--print-manifest]`.
///
/// Serves the driver protocol on stdin and stdout. Started by the daemon (or
/// the root spawner) from a sealed copy, never from a path. `--sim` replays a
/// synthetic conversation and needs no link. `--print-manifest` writes the
/// manifest to stdout and exits, so an install can hash exactly what the
/// driver will answer `describe` with.
pub fn cli_main() -> std::process::ExitCode {
    use std::process::ExitCode;

    let mut sim = false;
    for a in std::env::args().skip(1) {
        match a.as_str() {
            "--sim" => sim = true,
            "--print-manifest" => {
                print!("{MANIFEST}");
                return ExitCode::SUCCESS;
            }
            _ => {
                eprintln!("saw-driver-serial-tap: unknown argument");
                return ExitCode::from(2);
            }
        }
    }
    let config = sawbones_driver_sdk::DriverConfig {
        manifest: MANIFEST.to_owned(),
        stage2: true,
    };
    match sawbones_driver_sdk::run(config, TapDriver { sim }) {
        Ok(()) => ExitCode::SUCCESS,
        Err(e) => {
            eprintln!("saw-driver-serial-tap: {e}");
            ExitCode::from(1)
        }
    }
}

#[cfg(test)]
#[allow(clippy::indexing_slicing)]
mod tests {
    use super::*;
    use sawbones_driver_sdk::protocol::{LinkKind, Manifest};
    use sawbones_instrument::ManualClock;
    use sawbones_reading::UtcNanos;

    fn manifest() -> Manifest {
        Manifest::parse(MANIFEST.as_bytes()).unwrap()
    }

    fn decoder<L: ListenLink>(link: L) -> TapDecoder<L> {
        let clock: Arc<dyn Clock> = Arc::new(ManualClock::new(UtcNanos::from_unix_nanos(0)));
        TapDecoder::new(Ident::new("tap").unwrap(), "sim", link, clock).unwrap()
    }

    fn count(obs: &[Observation], channel: &str) -> String {
        obs.iter()
            .find(|o| o.source_id.as_str() == format!("tap/{channel}"))
            .unwrap()
            .value
            .text()
            .to_owned()
    }

    #[test]
    fn the_manifest_is_valid_listen_only_and_read_only() {
        let m = manifest();
        assert_eq!(m.driver.name, "serial.tap");
        assert_eq!(m.links, vec![LinkKind::SerialListen]);
        assert!(m.writes.is_empty() && m.settings.is_empty());
        assert!(m.sysfs.is_empty() && m.commands.is_empty());
        let names: Vec<&str> = m.channels.iter().map(|c| c.name.as_str()).collect();
        assert_eq!(names, [CHANNEL_FRAMES, CHANNEL_UNFRAMED]);
    }

    #[test]
    fn the_sim_conversation_counts_frames_and_one_unframed_run_and_passes_the_manifest() {
        let m = manifest();
        let mut d = decoder(sim::SimSolar::new());
        d.identify().unwrap();
        let mut last = Vec::new();
        for _ in 0..4 {
            last = d.poll().unwrap();
        }
        // Requests and good responses are frames; the corrupted first
        // response is one unframed run (counted once the next frame ends it).
        assert_ne!(count(&last, CHANNEL_FRAMES), "0");
        assert!(count(&last, CHANNEL_UNFRAMED).parse::<u64>().unwrap() >= 1);
        for o in last {
            let channel = o.source_id.as_str().rsplit('/').next().unwrap();
            let decl = m.channel(channel).unwrap();
            assert!(
                decl.accepts(&o.quantity, o.unit.as_ref(), o.value.as_f64()),
                "{channel}"
            );
            // Counts only: no raw bytes of what was heard.
            assert!(o.provenance.raw_payload.is_empty());
        }
    }

    #[test]
    fn a_poll_with_nothing_heard_is_quiet_and_returns_zero_counters() {
        struct Quiet;
        impl ListenLink for Quiet {
            fn read(&mut self, _: &mut [u8], _: Duration) -> std::io::Result<usize> {
                Ok(0)
            }
        }
        let mut d = decoder(Quiet);
        let obs = d.poll().unwrap();
        assert_eq!(count(&obs, CHANNEL_FRAMES), "0");
        assert_eq!(count(&obs, CHANNEL_UNFRAMED), "0");
        assert_eq!(d.health().quiet, 1);
    }

    /// #350: a line that never stops talking cannot hold a poll open. One
    /// read always has data (as a device sending a byte inside every read
    /// timeout would), and each read waits as long as it is allowed. The poll
    /// makes at most `MAX_READS_PER_POLL` reads, each asked to wait no more
    /// than a few milliseconds, so the time one poll can take does not depend
    /// on what the device sends.
    #[test]
    fn regression_350_a_line_that_never_stops_talking_cannot_hold_a_poll_open() {
        struct Talkative {
            reads: u32,
            longest_wait: Duration,
        }
        impl ListenLink for Talkative {
            fn read(&mut self, buf: &mut [u8], wait: Duration) -> std::io::Result<usize> {
                self.reads += 1;
                self.longest_wait = self.longest_wait.max(wait);
                buf.fill(0x55);
                Ok(buf.len())
            }
        }
        let mut d = decoder(Talkative {
            reads: 0,
            longest_wait: Duration::ZERO,
        });
        let obs = d.poll().unwrap();
        assert_eq!(obs.len(), 2);
        assert_eq!(d.link.reads, MAX_READS_PER_POLL);
        // The most one poll can wait: reads times the wait of each.
        let bound = d.link.longest_wait * d.link.reads;
        assert!(bound <= Duration::from_millis(250), "{bound:?}");
        // And the next poll is bounded the same way: nothing carries over.
        d.poll().unwrap();
        assert_eq!(d.link.reads, 2 * MAX_READS_PER_POLL);
    }

    #[test]
    fn operator_settings_are_checked() {
        let s = |pairs: &[(&str, &str)]| {
            pairs
                .iter()
                .map(|(k, v)| ((*k).to_owned(), (*v).to_owned()))
                .collect::<BTreeMap<_, _>>()
        };
        assert_eq!(parse_settings(&s(&[])).unwrap(), "serial.tap");
        assert!(parse_settings(&s(&[("endpoint", "solar@9600-8N1")])).is_ok());
        for bad in [
            s(&[("endpoint", "")]),
            s(&[("endpoint", &"x".repeat(65))]),
            s(&[("surprise", "x")]),
        ] {
            assert!(parse_settings(&bad).is_err(), "{bad:?}");
        }
    }
}
