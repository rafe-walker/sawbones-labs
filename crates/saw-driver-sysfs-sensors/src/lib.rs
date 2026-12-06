//! # saw-driver-sysfs-sensors: PROVISIONAL
//!
//! The bench's hwmon and IIO sensors as one driver program
//! (`docs/driver-contract.md`, #534, step 4): the POWER-Z KM003C through the
//! `powerz` hwmon driver, the SHT45, the DS18B20, the DHT22 and the KXTJ3
//! accelerometer. It wraps the `sawbones-powerz` and `sawbones-sysfs-sensors`
//! readers with the driver SDK. The readers are unchanged and still read
//! attribute files through [`sawbones_instrument::sysfs::SysfsDir`]; here the
//! directory is one the daemon holds, and each read becomes a `read_sysfs`
//! `link_call` that the daemon answers (name on [`MANIFEST`]'s `sysfs` list,
//! opened with `openat2(RESOLVE_BENEATH)`, bounded read). This process never
//! holds a descriptor for a sensor, and the stage-2 sandbox leaves it no
//! `openat`.
//!
//! One program, one manifest, five families. The daemon starts one process
//! per configured instrument (so a bad sensor never takes down another) and
//! the operator setting `family` says which reader that process builds. One
//! manifest, because the process learns its family only at `open`, after
//! `describe` has to match the admitted manifest, and the root spawner starts
//! a driver with no arguments. The cost is that the admitted `sysfs` list and
//! channel set are the union over the families; every attribute on it is a
//! read-only kernel attribute, and each instrument's link is its own
//! directory.
//!
//! Operator settings at `open`:
//!
//! | Key | Value |
//! |---|---|
//! | `family` | required: `km003c`, `sht45`, `ds18b20`, `dht22` or `accel` |
//! | `endpoint` | the label put in provenance and identity, printable, at most 64 bytes (a path never: a DS18B20's directory holds its serial) |
//! | `dir_name` | the last component of the device directory, which the process cannot look at; the DS18B20 needs it (its 1-Wire id is the directory's name) |
//!
//! The link is named [`LINK_NAME`]. `--sim` ignores the links and reads
//! synthetic attribute trees ([`sim`]).
//!
//! **Not yet run against real sensors.**

#![forbid(unsafe_code)]

pub mod sim;

use std::collections::BTreeMap;
use std::sync::Arc;

use sawbones_driver_sdk::{Device, Driver, OpenContext};
use sawbones_instrument::sysfs::SysfsDir;
use sawbones_instrument::{Clock, Instrument, InstrumentError, SystemClock};
use sawbones_powerz::Km003c;
use sawbones_reading::Ident;
use sawbones_sysfs_sensors::{Dht22, Ds18b20, KionixAccel, Sht45};

/// The manifest, exactly as admitted (its SHA-256 is in the signed
/// configuration).
pub const MANIFEST: &str = include_str!("../manifest.json");

/// The name of the `sysfs` link the daemon offers.
pub const LINK_NAME: &str = "device";

/// Which sensor a process serves.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Family {
    /// The POWER-Z KM003C (hwmon `powerz`).
    Km003c,
    /// The SHT45 (hwmon `sht4x`).
    Sht45,
    /// A DS18B20 probe (1-Wire).
    Ds18b20,
    /// A DHT22 (IIO `dht11`).
    Dht22,
    /// The KXTJ3-1057 accelerometer (IIO `kxcjk-1013`).
    Accel,
}

impl Family {
    /// Every family.
    pub const ALL: [Family; 5] = [
        Family::Km003c,
        Family::Sht45,
        Family::Ds18b20,
        Family::Dht22,
        Family::Accel,
    ];

    /// The word the `family` setting takes (the same as the daemon's
    /// configuration `kind`).
    pub const fn name(self) -> &'static str {
        match self {
            Family::Km003c => "km003c",
            Family::Sht45 => "sht45",
            Family::Ds18b20 => "ds18b20",
            Family::Dht22 => "dht22",
            Family::Accel => "accel",
        }
    }

    /// The family a `family` setting names.
    pub fn parse(word: &str) -> Option<Family> {
        Family::ALL.into_iter().find(|f| f.name() == word)
    }
}

/// What the operator settings say.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Settings {
    /// Which reader to build.
    pub family: Family,
    /// The label for identity and provenance.
    pub endpoint: String,
    /// The device directory's own name, if the daemon gave it.
    pub dir_name: Option<String>,
}

fn label_ok(text: &str) -> bool {
    (1..=64).contains(&text.len()) && text.bytes().all(|b| (0x20..=0x7e).contains(&b))
}

/// Reads the operator settings, refusing any key it does not know and any
/// value that is not plain printable text.
///
/// # Errors
///
/// [`InstrumentError::Unsupported`] for a missing `family`, an unknown key,
/// family or a bad value.
pub fn parse_settings(operator: &BTreeMap<String, String>) -> Result<Settings, InstrumentError> {
    let mut family = None;
    let mut endpoint = None;
    let mut dir_name = None;
    for (key, value) in operator {
        match key.as_str() {
            "family" => {
                family = Some(
                    Family::parse(value)
                        .ok_or(InstrumentError::Unsupported("unknown sensor family"))?,
                );
            }
            "endpoint" if label_ok(value) => endpoint = Some(value.clone()),
            "endpoint" => return Err(InstrumentError::Unsupported("bad endpoint label")),
            "dir_name" if label_ok(value) && !value.contains('/') => {
                dir_name = Some(value.clone());
            }
            "dir_name" => return Err(InstrumentError::Unsupported("bad dir_name")),
            _ => return Err(InstrumentError::Unsupported("unknown operator setting")),
        }
    }
    let family = family.ok_or(InstrumentError::Unsupported(
        "the sensors driver needs the family setting",
    ))?;
    Ok(Settings {
        family,
        endpoint: endpoint.unwrap_or_else(|| format!("sysfs.{}", family.name())),
        dir_name,
    })
}

/// Builds the reader for `family` over `dir`.
///
/// # Errors
///
/// The reader's refusal of the id.
pub fn build(
    family: Family,
    id: Ident,
    endpoint: &str,
    dir: SysfsDir,
    clock: Arc<dyn Clock>,
) -> Result<Box<dyn Instrument>, InstrumentError> {
    Ok(match family {
        Family::Km003c => Box::new(Km003c::new(id, endpoint, dir, clock)?),
        Family::Sht45 => Box::new(Sht45::new(id, endpoint, dir, clock)?),
        Family::Ds18b20 => Box::new(Ds18b20::new(id, endpoint, dir, clock)?),
        Family::Dht22 => Box::new(Dht22::new(id, endpoint, dir, clock)?),
        Family::Accel => Box::new(KionixAccel::new(id, endpoint, dir, clock)?),
    })
}

/// The SDK driver for the sensors.
#[derive(Debug, Clone, Copy, Default)]
pub struct SensorsDriver {
    /// Read the synthetic trees of [`sim`] instead of the link.
    pub sim: bool,
}

impl Driver for SensorsDriver {
    fn open(&mut self, ctx: OpenContext) -> Result<Device, InstrumentError> {
        let settings = parse_settings(&ctx.settings)?;
        let clock: Arc<dyn Clock> = Arc::new(SystemClock);
        let dir = if self.sim {
            sim::dir(settings.family, settings.dir_name.as_deref())
        } else {
            ctx.links
                .sysfs(LINK_NAME, settings.dir_name.clone())
                .ok_or(InstrumentError::Unsupported(
                    "the sensors driver needs a sysfs link named device",
                ))?
                .into_dir()
        };
        let reader = build(
            settings.family,
            ctx.instrument_id,
            &settings.endpoint,
            dir,
            clock,
        )?;
        Ok(Device::Plain(reader))
    }
}

/// The program: `[--sim] [--print-manifest]`.
///
/// Serves the driver protocol on stdin and stdout. Started by the daemon (or
/// the root spawner) from a sealed copy, never from a path. `--sim` reads
/// synthetic attribute trees and needs no link. `--print-manifest` writes the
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
                eprintln!("saw-driver-sysfs-sensors: unknown argument");
                return ExitCode::from(2);
            }
        }
    }
    let config = sawbones_driver_sdk::DriverConfig {
        manifest: MANIFEST.to_owned(),
        stage2: true,
    };
    match sawbones_driver_sdk::run(config, SensorsDriver { sim }) {
        Ok(()) => ExitCode::SUCCESS,
        Err(e) => {
            eprintln!("saw-driver-sysfs-sensors: {e}");
            ExitCode::from(1)
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use sawbones_driver_sdk::protocol::Manifest;
    use sawbones_instrument::sysfs::AttrSource;
    use sawbones_instrument::ManualClock;
    use sawbones_reading::UtcNanos;
    use std::cell::RefCell;
    use std::rc::Rc;

    fn manifest() -> Manifest {
        Manifest::parse(MANIFEST.as_bytes()).unwrap()
    }

    fn clock() -> Arc<dyn Clock> {
        Arc::new(ManualClock::new(UtcNanos::from_unix_nanos(0)))
    }

    fn settings(pairs: &[(&str, &str)]) -> BTreeMap<String, String> {
        pairs
            .iter()
            .map(|(k, v)| ((*k).to_owned(), (*v).to_owned()))
            .collect()
    }

    #[test]
    fn the_manifest_is_valid_and_names_the_driver_and_the_families() {
        let m = manifest();
        assert_eq!(m.driver.name, "sysfs.sensors");
        assert_eq!(m.families.len(), Family::ALL.len());
        assert_eq!(
            m.links,
            vec![sawbones_driver_sdk::protocol::LinkKind::Sysfs]
        );
        // Read only: no write frame, no setting to change, no command.
        assert!(m.writes.is_empty() && m.settings.is_empty() && m.commands.is_empty());
    }

    /// A source that records every attribute the reader asks for.
    struct Recording {
        inner: Rc<dyn AttrSource>,
        seen: Rc<RefCell<Vec<String>>>,
    }

    impl AttrSource for Recording {
        fn read_bytes(&self, attr: &str) -> Result<Vec<u8>, InstrumentError> {
            self.seen.borrow_mut().push(attr.to_owned());
            self.inner.read_bytes(attr)
        }

        fn has(&self, attr: &str) -> bool {
            self.seen.borrow_mut().push(attr.to_owned());
            self.inner.has(attr)
        }

        fn dir_name(&self) -> Option<String> {
            self.inner.dir_name()
        }
    }

    fn recorded(family: Family) -> (Box<dyn Instrument>, Rc<RefCell<Vec<String>>>) {
        let seen = Rc::new(RefCell::new(Vec::new()));
        let dir = SysfsDir::from_source(Rc::new(Recording {
            inner: sim::source(family, None),
            seen: Rc::clone(&seen),
        }));
        let reader = build(family, Ident::new("s1").unwrap(), "bench", dir, clock()).unwrap();
        (reader, seen)
    }

    #[test]
    fn every_family_reads_in_sim_and_every_observation_passes_the_manifest() {
        let m = manifest();
        for family in Family::ALL {
            let (mut reader, _) = recorded(family);
            reader
                .identify()
                .unwrap_or_else(|e| panic!("{family:?}: {e}"));
            let observations = reader.poll().unwrap_or_else(|e| panic!("{family:?}: {e}"));
            assert!(!observations.is_empty(), "{family:?}");
            for o in observations {
                let channel = o.source_id.as_str().rsplit('/').next().unwrap();
                let decl = m
                    .channel(channel)
                    .unwrap_or_else(|| panic!("{family:?}: channel {channel} is not declared"));
                assert!(
                    decl.accepts(&o.quantity, o.unit.as_ref(), o.value.as_f64()),
                    "{family:?}/{channel}: {:?} {:?}",
                    o.quantity,
                    o.value
                );
            }
        }
    }

    #[test]
    fn every_attribute_a_reader_asks_for_is_on_the_manifest_list() {
        let m = manifest();
        for family in Family::ALL {
            let (mut reader, seen) = recorded(family);
            reader.identify().unwrap();
            reader.poll().unwrap();
            let seen = seen.borrow();
            assert!(!seen.is_empty());
            for attr in seen.iter() {
                assert!(
                    m.sysfs.iter().any(|a| a == attr),
                    "{family:?} reads {attr}, which is not on the sysfs list"
                );
            }
        }
    }

    #[test]
    fn the_sim_values_are_the_hosts_simulated_bench() {
        let value = |family: Family, channel: &str| {
            let (mut reader, _) = recorded(family);
            reader.identify().unwrap();
            reader
                .poll()
                .unwrap()
                .into_iter()
                .find(|o| o.source_id.as_str().ends_with(&format!("/{channel}")))
                .unwrap()
                .value
                .text()
                .to_owned()
        };
        assert_eq!(value(Family::Km003c, "vbus"), "5.012");
        assert_eq!(value(Family::Km003c, "ibus"), "0.250");
        assert_eq!(value(Family::Sht45, "temp"), "25.100");
        assert_eq!(value(Family::Ds18b20, "probe"), "25.300");
        assert_eq!(value(Family::Dht22, "temp"), "31.000");
    }

    #[test]
    fn operator_settings_are_checked() {
        let ok = parse_settings(&settings(&[("family", "sht45")])).unwrap();
        assert_eq!(ok.family, Family::Sht45);
        assert_eq!(ok.endpoint, "sysfs.sht45");
        assert_eq!(ok.dir_name, None);
        let full = parse_settings(&settings(&[
            ("family", "ds18b20"),
            ("endpoint", "probe 0"),
            ("dir_name", "28-00000000abcd"),
        ]))
        .unwrap();
        assert_eq!(full.dir_name.as_deref(), Some("28-00000000abcd"));
        for bad in [
            settings(&[]),
            settings(&[("family", "xdm1241")]),
            settings(&[("family", "sht45"), ("surprise", "x")]),
            settings(&[("family", "sht45"), ("endpoint", "")]),
            settings(&[("family", "sht45"), ("endpoint", &"x".repeat(65))]),
            settings(&[("family", "sht45"), ("endpoint", "tab\there")]),
            settings(&[("family", "sht45"), ("dir_name", "../x")]),
        ] {
            assert!(parse_settings(&bad).is_err(), "{bad:?}");
        }
    }

    #[test]
    fn family_words_are_the_daemons_kind_words() {
        for f in Family::ALL {
            assert_eq!(Family::parse(f.name()), Some(f));
        }
        assert_eq!(Family::parse("brain"), None);
    }
}
