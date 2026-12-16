//! # saw-driver-brain: PROVISIONAL
//!
//! The unit computer's own health as a driver program
//! (`docs/driver-contract.md`, #534, step 8): the SoC temperature, the fan
//! controller, the firmware's throttle flags, the RTC, the kernel release and
//! the board model. It wraps the `sawbones-brain` reader with the driver SDK.
//! The reader is unchanged in what it reads and how it builds observations.
//! What changed is where the bytes come from: the daemon holds two `sysfs`
//! links, one at `/sys` ([`SYS_LINK`]) and one at `/proc` ([`PROC_LINK`]),
//! and each file the reader asks for becomes a `read_sysfs` `link_call` with a
//! relative path that is on [`MANIFEST`]'s `sysfs` list. The daemon opens the
//! file with `openat2(RESOLVE_BENEATH)` under the root, so a path, a link or a
//! `..` that leaves the root is refused, and the read is bounded. This
//! process holds no descriptor and the stage-2 sandbox leaves it no `openat`.
//!
//! A link cannot list a directory, so the reader looks at
//! `class/hwmon/hwmon0` to `hwmon15` in turn (the manifest lists the same
//! range). **The USB inventory is not part of the driver**: the daemon's `usb`
//! tool reads it itself (`sawbones-usb`).
//!
//! Read only: no write frame, no setting, no command. Operator settings at
//! `open`:
//!
//! | Key | Value |
//! |---|---|
//! | `endpoint` | the label put in provenance and identity, printable, at most 64 bytes |
//!
//! `--sim` ignores the links and reads a synthetic board ([`sim`]).
//!
//! **Not yet run on the real board.**

#![forbid(unsafe_code)]

pub mod sim;

use std::collections::BTreeMap;
use std::sync::Arc;

use sawbones_brain::{BrainHealth, BrainRoots};
use sawbones_driver_sdk::{Device, Driver, OpenContext};
use sawbones_instrument::{Clock, InstrumentError, SystemClock};

/// The manifest, exactly as admitted (its SHA-256 is in the signed
/// configuration).
pub const MANIFEST: &str = include_str!("../manifest.json");

/// The name of the `sysfs` link at `/sys`.
pub const SYS_LINK: &str = "sys";

/// The name of the `sysfs` link at `/proc`.
pub const PROC_LINK: &str = "proc";

fn label_ok(text: &str) -> bool {
    (1..=64).contains(&text.len()) && text.bytes().all(|b| (0x20..=0x7e).contains(&b))
}

/// Reads the operator settings, refusing any key it does not know.
///
/// # Errors
///
/// [`InstrumentError::Unsupported`] for an unknown key or a bad label.
pub fn parse_settings(operator: &BTreeMap<String, String>) -> Result<String, InstrumentError> {
    let mut endpoint = None;
    for (key, value) in operator {
        match key.as_str() {
            "endpoint" if label_ok(value) => endpoint = Some(value.clone()),
            "endpoint" => return Err(InstrumentError::Unsupported("bad endpoint label")),
            _ => return Err(InstrumentError::Unsupported("unknown operator setting")),
        }
    }
    Ok(endpoint.unwrap_or_else(|| "brain".to_owned()))
}

/// The SDK driver for the brain.
#[derive(Debug, Clone, Copy, Default)]
pub struct BrainDriver {
    /// Read a synthetic board instead of the links.
    pub sim: bool,
}

impl Driver for BrainDriver {
    fn open(&mut self, ctx: OpenContext) -> Result<Device, InstrumentError> {
        let endpoint = parse_settings(&ctx.settings)?;
        let clock: Arc<dyn Clock> = Arc::new(SystemClock);
        let roots = if self.sim {
            BrainRoots::from_sources(sim::sys(), sim::proc())
        } else {
            let link = |name: &str| {
                ctx.links
                    .sysfs(name, None)
                    .map(|l| {
                        std::rc::Rc::new(l)
                            as std::rc::Rc<dyn sawbones_instrument::sysfs::AttrSource>
                    })
                    .ok_or(InstrumentError::Unsupported(
                        "the brain driver needs sysfs links named sys and proc",
                    ))
            };
            BrainRoots::from_sources(link(SYS_LINK)?, link(PROC_LINK)?)
        };
        Ok(Device::Plain(Box::new(BrainHealth::new(
            ctx.instrument_id,
            endpoint,
            roots,
            clock,
        )?)))
    }
}

/// The program: `[--sim] [--print-manifest]`.
///
/// Serves the driver protocol on stdin and stdout. Started by the daemon (or
/// the root spawner) from a sealed copy, never from a path. `--sim` reads a
/// synthetic board and needs no link. `--print-manifest` writes the manifest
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
                eprintln!("saw-driver-brain: unknown argument");
                return ExitCode::from(2);
            }
        }
    }
    let config = sawbones_driver_sdk::DriverConfig {
        manifest: MANIFEST.to_owned(),
        stage2: true,
    };
    match sawbones_driver_sdk::run(config, BrainDriver { sim }) {
        Ok(()) => ExitCode::SUCCESS,
        Err(e) => {
            eprintln!("saw-driver-brain: {e}");
            ExitCode::from(1)
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use sawbones_driver_sdk::protocol::{LinkKind, Manifest};
    use sawbones_instrument::{HealthState, Instrument, ManualClock};
    use sawbones_reading::{Ident, UtcNanos};

    fn manifest() -> Manifest {
        Manifest::parse(MANIFEST.as_bytes()).unwrap()
    }

    fn sim_brain() -> BrainHealth {
        let clock: Arc<dyn Clock> = Arc::new(ManualClock::new(UtcNanos::from_unix_nanos(0)));
        BrainHealth::new(
            Ident::new("brain").unwrap(),
            "unit",
            BrainRoots::from_sources(sim::sys(), sim::proc()),
            clock,
        )
        .unwrap()
    }

    #[test]
    fn the_manifest_is_valid_read_only_and_lists_relative_paths_under_two_roots() {
        let m = manifest();
        assert_eq!(m.driver.name, "brain.health");
        assert_eq!(m.links, vec![LinkKind::Sysfs]);
        assert!(m.writes.is_empty() && m.settings.is_empty() && m.commands.is_empty());
        for must in [
            "class/thermal/thermal_zone0/temp",
            "class/hwmon/hwmon0/name",
            "class/hwmon/hwmon15/fan1_input",
            "devices/platform/soc/soc:firmware/get_throttled",
            "class/rtc/rtc0/name",
            "firmware/devicetree/base/model",
            "sys/kernel/osrelease",
            "device-tree/model",
        ] {
            assert!(m.sysfs.iter().any(|a| a == must), "{must}");
        }
        // The hwmon range is the reader's.
        let hwmon = m
            .sysfs
            .iter()
            .filter(|a| a.ends_with("/name") && a.starts_with("class/hwmon/"))
            .count();
        assert_eq!(hwmon, sawbones_brain::HWMON_NODES as usize);
        // Nothing here writes: no attribute is a control file.
        for a in &m.sysfs {
            for bad in ["_enable", "pwm1_enable", "set_", "config"] {
                assert!(!a.contains(bad), "{a}");
            }
        }
    }

    #[test]
    fn operator_settings_are_checked() {
        let one = |k: &str, v: &str| BTreeMap::from([(k.to_owned(), v.to_owned())]);
        assert_eq!(parse_settings(&BTreeMap::new()).unwrap(), "brain");
        assert_eq!(parse_settings(&one("endpoint", "cm4")).unwrap(), "cm4");
        assert!(parse_settings(&one("endpoint", "")).is_err());
        assert!(parse_settings(&one("sys_root", "/sys")).is_err());
    }

    #[test]
    fn the_sim_board_reads_and_every_observation_passes_the_manifest() {
        let m = manifest();
        let mut brain = sim_brain();
        let id = brain.identify().unwrap();
        assert!(id.model.is_some());
        let observations = brain.poll().unwrap();
        assert!(observations.len() >= 7, "{}", observations.len());
        for o in &observations {
            let channel = o.source_id.as_str().rsplit('/').next().unwrap();
            let decl = m
                .channel(channel)
                .unwrap_or_else(|| panic!("channel {channel} is not declared"));
            assert!(
                decl.accepts(&o.quantity, o.unit.as_ref(), o.value.as_f64()),
                "{channel}: {:?} {:?}",
                o.quantity,
                o.value
            );
        }
        assert_eq!(brain.health().state, HealthState::Ok);
    }

    /// Every attribute the reader asks for through a source is on the
    /// manifest's list: the daemon would refuse the others.
    #[test]
    fn every_read_the_reader_makes_is_on_the_manifest_list() {
        use sawbones_instrument::sysfs::AttrSource;
        use std::cell::RefCell;
        use std::rc::Rc;

        struct Spy {
            inner: Rc<dyn AttrSource>,
            seen: Rc<RefCell<Vec<String>>>,
        }
        impl AttrSource for Spy {
            fn read_bytes(&self, attr: &str) -> Result<Vec<u8>, InstrumentError> {
                self.seen.borrow_mut().push(attr.to_owned());
                self.inner.read_bytes(attr)
            }
            fn has(&self, attr: &str) -> bool {
                self.inner.has(attr)
            }
            fn dir_name(&self) -> Option<String> {
                None
            }
        }
        let seen = Rc::new(RefCell::new(Vec::new()));
        let spy = |inner| -> Rc<dyn AttrSource> {
            Rc::new(Spy {
                inner,
                seen: Rc::clone(&seen),
            })
        };
        let clock: Arc<dyn Clock> = Arc::new(ManualClock::new(UtcNanos::from_unix_nanos(0)));
        let mut brain = BrainHealth::new(
            Ident::new("brain").unwrap(),
            "unit",
            BrainRoots::from_sources(spy(sim::sys()), spy(sim::proc())),
            clock,
        )
        .unwrap();
        brain.identify().unwrap();
        brain.poll().unwrap();
        // A board with nothing on it reads the fallbacks too.
        let empty: Rc<dyn AttrSource> = Rc::new(sim::MemTree::new());
        let clock: Arc<dyn Clock> = Arc::new(ManualClock::new(UtcNanos::from_unix_nanos(0)));
        let mut bare = BrainHealth::new(
            Ident::new("brain").unwrap(),
            "unit",
            BrainRoots::from_sources(
                spy(Rc::new(
                    sim::MemTree::new().with("class/thermal/thermal_zone0/temp", "40000\n"),
                )),
                spy(empty),
            ),
            clock,
        )
        .unwrap();
        bare.poll().unwrap();
        let m = manifest();
        let seen = seen.borrow();
        assert!(seen.len() > 10);
        for path in seen.iter() {
            assert!(m.sysfs.iter().any(|a| a == path), "{path}");
        }
    }
}
