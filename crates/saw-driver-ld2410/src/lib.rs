//! # saw-driver-ld2410: PROVISIONAL
//!
//! The Hi-Link HLK-LD2410C radar as a driver program
//! (`docs/driver-contract.md`, #534, step 5). It wraps the `sawbones-ld2410`
//! reader with the driver SDK. The reader is unchanged and still has no way
//! to send a byte; here the link it reads is one the daemon holds: `sawd`
//! opened the port read-only, never writes it, and forwards what it read as
//! `link_data` frames. This process never holds a descriptor, and the manifest
//! lists no write frame, so the daemon would refuse one whatever it asked.
//!
//! The daemon `subscribe`s after `open`: the SDK then polls the reader at the
//! asked rate and sends each report as an `observations` event, which the
//! daemon checks against [`MANIFEST`]. The reader's own health (silence after
//! frames is a timeout, only rejected frames is malformed) stays in this
//! process and is read by the daemon through `health`, so the host's silent
//! and noise withholding works as it did with the reader in the daemon.
//!
//! Operator settings at `open` (optional): `endpoint`, the label put in
//! provenance and identity (printable, at most 64 bytes; never a port path).
//!
//! The link is named [`LINK_NAME`]. `--sim` ignores the links and replays the
//! vendor document's example frame ([`sim`]).
//!
//! **Not yet run against a real module.**

#![forbid(unsafe_code)]

pub mod sim;

use std::collections::BTreeMap;
use std::sync::Arc;

use sawbones_driver_sdk::{Device, Driver, OpenContext};
use sawbones_instrument::{Clock, InstrumentError, SystemClock};
use sawbones_ld2410::Ld2410;

/// The manifest, exactly as admitted (its SHA-256 is in the signed
/// configuration).
pub const MANIFEST: &str = include_str!("../manifest.json");

/// The name of the listen-only serial link the daemon offers.
pub const LINK_NAME: &str = "port";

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
    Ok(endpoint.unwrap_or_else(|| "ld2410.radar".to_owned()))
}

/// The SDK driver for the radar.
#[derive(Debug, Clone, Copy, Default)]
pub struct RadarDriver {
    /// Replay the vendor document's example frame instead of reading the link.
    pub sim: bool,
}

impl Driver for RadarDriver {
    fn open(&mut self, ctx: OpenContext) -> Result<Device, InstrumentError> {
        let endpoint = parse_settings(&ctx.settings)?;
        let clock: Arc<dyn Clock> = Arc::new(SystemClock);
        if self.sim {
            let reader = Ld2410::new(ctx.instrument_id, endpoint, sim::SimRadar::new(), clock)?;
            return Ok(Device::Plain(Box::new(reader)));
        }
        let link = ctx
            .links
            .listen(LINK_NAME)
            .ok_or(InstrumentError::Unsupported(
                "the radar driver needs a listen-only serial link named port",
            ))?;
        Ok(Device::Plain(Box::new(Ld2410::new(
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
/// the root spawner) from a sealed copy, never from a path. `--sim` replays
/// a recorded frame and needs no link. `--print-manifest` writes the manifest
/// to stdout and exits, so an install can hash exactly what the driver will
/// answer `describe` with.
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
                eprintln!("saw-driver-ld2410: unknown argument");
                return ExitCode::from(2);
            }
        }
    }
    let config = sawbones_driver_sdk::DriverConfig {
        manifest: MANIFEST.to_owned(),
        stage2: true,
    };
    match sawbones_driver_sdk::run(config, RadarDriver { sim }) {
        Ok(()) => ExitCode::SUCCESS,
        Err(e) => {
            eprintln!("saw-driver-ld2410: {e}");
            ExitCode::from(1)
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use sawbones_driver_sdk::protocol::{LinkKind, Manifest};
    use sawbones_instrument::{Instrument, ManualClock};
    use sawbones_reading::{Ident, UtcNanos};

    fn manifest() -> Manifest {
        Manifest::parse(MANIFEST.as_bytes()).unwrap()
    }

    #[test]
    fn the_manifest_is_valid_listen_only_and_read_only() {
        let m = manifest();
        assert_eq!(m.driver.name, "ld2410.radar");
        assert_eq!(m.links, vec![LinkKind::SerialListen]);
        // No write frame, no setting to change, nothing to read from sysfs
        // or to run: the driver can ask the daemon for nothing.
        assert!(m.writes.is_empty() && m.settings.is_empty());
        assert!(m.sysfs.is_empty() && m.commands.is_empty());
    }

    #[test]
    fn every_observation_of_the_sim_frame_passes_the_manifest() {
        let m = manifest();
        let clock: Arc<dyn Clock> = Arc::new(ManualClock::new(UtcNanos::from_unix_nanos(0)));
        let mut reader = Ld2410::new(
            Ident::new("radar").unwrap(),
            "sim",
            sim::SimRadar::new(),
            clock,
        )
        .unwrap();
        reader.identify().unwrap();
        let observations = reader.poll().unwrap();
        assert_eq!(observations.len(), 8);
        for o in observations {
            let channel = o.source_id.as_str().rsplit('/').next().unwrap();
            let decl = m
                .channel(channel)
                .unwrap_or_else(|| panic!("channel {channel} is not declared"));
            assert!(
                decl.accepts(&o.quantity, o.unit.as_ref(), o.value.as_f64()),
                "{channel}: {:?} {:?} {:?}",
                o.quantity,
                o.unit,
                o.value
            );
        }
    }

    #[test]
    fn the_manifest_declares_every_channel_the_reader_serves_and_no_other() {
        let clock: Arc<dyn Clock> = Arc::new(ManualClock::new(UtcNanos::from_unix_nanos(0)));
        let mut reader = Ld2410::new(
            Ident::new("radar").unwrap(),
            "sim",
            sim::SimRadar::new(),
            clock,
        )
        .unwrap();
        let mut served: Vec<String> = reader
            .poll()
            .unwrap()
            .iter()
            .map(|o| o.source_id.as_str().rsplit('/').next().unwrap().to_owned())
            .collect();
        served.sort();
        let mut declared: Vec<String> = manifest().channels.into_iter().map(|c| c.name).collect();
        declared.sort();
        assert_eq!(served, declared);
    }

    #[test]
    fn operator_settings_are_checked() {
        let s = |pairs: &[(&str, &str)]| {
            pairs
                .iter()
                .map(|(k, v)| ((*k).to_owned(), (*v).to_owned()))
                .collect::<BTreeMap<_, _>>()
        };
        assert_eq!(parse_settings(&s(&[])).unwrap(), "ld2410.radar");
        assert_eq!(
            parse_settings(&s(&[("endpoint", "radar 0@256000-8N1")])).unwrap(),
            "radar 0@256000-8N1"
        );
        for bad in [
            s(&[("endpoint", "")]),
            s(&[("endpoint", &"x".repeat(65))]),
            s(&[("endpoint", "tab\there")]),
            s(&[("surprise", "x")]),
        ] {
            assert!(parse_settings(&bad).is_err(), "{bad:?}");
        }
    }
}
