//! # saw-driver-netcheck: PROVISIONAL
//!
//! The passive network check as a driver program (`docs/driver-contract.md`,
//! #534, step 8): the link state of one interface and the counters of
//! `ethtool -S <interface>`. It wraps the `sawbones-netcheck` reader with the
//! driver SDK. The reader is unchanged. What changed is how it reaches the
//! system:
//!
//! - the link state (`operstate`, `carrier`, `speed`, `duplex`) is read from
//!   the interface's own directory through a `sysfs` link ([`NET_LINK`]) the
//!   daemon holds for that one interface;
//! - the counters come from one command, `ethtool_stats`, on a `command` link
//!   ([`ETHTOOL_LINK`]). The daemon builds the argument vector (`ethtool -S`
//!   and the interface it fixed itself), judges it against the reviewed table
//!   (`standards/driver-safety-passive-net.toml`: `-S` and one name, nothing
//!   else) and runs it.
//!
//! **Passive.** This driver never sends a frame and never drops a link: no
//! cable test, no `iperf3`, no Wi-Fi scan, no `ethtool` option that changes
//! anything. The only command the driver can name is the statistics read,
//! the table refuses every other `ethtool` call whatever a manifest says, and
//! the acting methods of the reader (`cable_test`, `iperf`, an active scan)
//! are not reachable from here. They stay in the daemon's own tools behind
//! their consent rules.
//!
//! Only the 24 channel names on [`MANIFEST`] (the two link readings and the
//! standard kernel counters) and `counters_dropped` are served; any other
//! counter name is the adapter's own text and is dropped and counted.
//!
//! Operator settings at `open`:
//!
//! | Key | Value |
//! |---|---|
//! | `interface` | required: the interface name, for the reader's identity check and its records (the daemon fixes the same name in the command) |
//! | `endpoint` | the label put in provenance and identity, printable, at most 64 bytes |
//!
//! `--sim` ignores the links and reads a synthetic interface ([`sim`]).
//!
//! **Not yet run on the real board.**

#![forbid(unsafe_code)]

pub mod sim;

use std::collections::BTreeMap;
use std::rc::Rc;
use std::sync::Arc;

use sawbones_devargs::Interface;
use sawbones_driver_sdk::protocol::RunExit;
use sawbones_driver_sdk::{CommandAnswer, Device, Driver, OpenContext, ProtocolCommand};
use sawbones_instrument::sysfs::{AttrSource, SysfsDir};
use sawbones_instrument::{Clock, InstrumentError, SystemClock};
use sawbones_netcheck::minted::MintedNames;
use sawbones_netcheck::{
    CommandLine, CommandRunner, Exit, NetCheck, Program, RunError, RunLimits, RunOutput,
};

/// The manifest, exactly as admitted (its SHA-256 is in the signed
/// configuration).
pub const MANIFEST: &str = include_str!("../manifest.json");

/// The name of the `sysfs` link at the interface's directory.
pub const NET_LINK: &str = "net";

/// The name of the `command` link.
pub const ETHTOOL_LINK: &str = "ethtool";

/// The manifest's name for the statistics read.
pub const CMD_ETHTOOL_STATS: &str = "ethtool_stats";

fn label_ok(text: &str) -> bool {
    (1..=64).contains(&text.len()) && text.bytes().all(|b| (0x20..=0x7e).contains(&b))
}

/// What the operator settings say.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Settings {
    /// The interface.
    pub interface: Interface,
    /// The label for identity and provenance.
    pub endpoint: String,
}

/// Reads the operator settings, refusing any key it does not know and any
/// value that does not parse.
///
/// # Errors
///
/// [`InstrumentError::Unsupported`] for a missing `interface`, an unknown key
/// or a bad value.
pub fn parse_settings(operator: &BTreeMap<String, String>) -> Result<Settings, InstrumentError> {
    let mut interface = None;
    let mut endpoint = None;
    for (key, value) in operator {
        match key.as_str() {
            "interface" => {
                interface = Some(
                    Interface::new(value)
                        .map_err(|_| InstrumentError::Unsupported("bad interface setting"))?,
                );
            }
            "endpoint" if label_ok(value) => endpoint = Some(value.clone()),
            "endpoint" => return Err(InstrumentError::Unsupported("bad endpoint label")),
            _ => return Err(InstrumentError::Unsupported("unknown operator setting")),
        }
    }
    Ok(Settings {
        interface: interface.ok_or(InstrumentError::Unsupported(
            "the network check needs the interface setting",
        ))?,
        endpoint: endpoint.unwrap_or_else(|| "netcheck".to_owned()),
    })
}

/// The reader's [`CommandRunner`] over the daemon's `command` link: the
/// statistics read becomes the one named command, and nothing else can be
/// asked for.
pub struct LinkRunner {
    command: ProtocolCommand,
    interface: Interface,
}

impl LinkRunner {
    /// A runner for `interface` over `command`.
    pub fn new(command: ProtocolCommand, interface: Interface) -> Self {
        Self { command, interface }
    }
}

impl CommandRunner for LinkRunner {
    fn run(&mut self, command: &CommandLine, _limits: &RunLimits) -> Result<RunOutput, RunError> {
        // The only line this runner can pass on. The limits are the daemon's:
        // the manifest's output cap and deadline.
        let stats = command.program() == Program::Ethtool
            && command.args() == ["-S", self.interface.as_str()];
        if !stats {
            return Err(RunError::NotAllowed(command.program().name()));
        }
        let io = |kind| RunError::Io {
            program: "ethtool",
            kind,
        };
        match self
            .command
            .run(CMD_ETHTOOL_STATS, &[])
            .map_err(|e| io(e.kind()))?
        {
            CommandAnswer::Ran {
                exit,
                stdout,
                stderr,
            } => Ok(RunOutput {
                exit: match exit {
                    RunExit::Code { code } => Exit::Code(code),
                    RunExit::Signalled {} => Exit::Signalled,
                    RunExit::DeadlineExceeded {} => Exit::DeadlineExceeded,
                    RunExit::OutputCapExceeded {} => Exit::OutputCapExceeded,
                },
                stdout,
                stderr,
            }),
            CommandAnswer::Refused => Err(io(std::io::ErrorKind::PermissionDenied)),
            CommandAnswer::Failed => Err(io(std::io::ErrorKind::Other)),
        }
    }
}

/// A runner that answers the statistics read with synthetic output, for the
/// sim.
#[derive(Debug, Clone, Default)]
pub struct SimRunner;

impl CommandRunner for SimRunner {
    fn run(&mut self, command: &CommandLine, _limits: &RunLimits) -> Result<RunOutput, RunError> {
        if command.program() == Program::Ethtool
            && command.args().first().map(String::as_str) == Some("-S")
        {
            Ok(RunOutput::ok(sim::SIM_ETHTOOL_STATS))
        } else {
            Err(RunError::NotAllowed(command.program().name()))
        }
    }
}

/// The SDK driver for the network check.
#[derive(Debug, Clone, Copy, Default)]
pub struct NetDriver {
    /// Read a synthetic interface instead of the links.
    pub sim: bool,
}

impl Driver for NetDriver {
    fn open(&mut self, ctx: OpenContext) -> Result<Device, InstrumentError> {
        let settings = parse_settings(&ctx.settings)?;
        let clock: Arc<dyn Clock> = Arc::new(SystemClock);
        if self.sim {
            let check = NetCheck::new(
                ctx.instrument_id,
                settings.endpoint,
                settings.interface,
                SimRunner,
                clock,
            )?
            .with_link_dir(SysfsDir::from_source(Rc::new(sim::SimInterface::default())));
            return Ok(Device::Plain(Box::new(MintedNames::new(check))));
        }
        let net = ctx
            .links
            .sysfs(NET_LINK, None)
            .ok_or(InstrumentError::Unsupported(
                "the network check needs a sysfs link named net",
            ))?;
        let command = ctx
            .links
            .command(ETHTOOL_LINK)
            .ok_or(InstrumentError::Unsupported(
                "the network check needs a command link named ethtool",
            ))?;
        let source: Rc<dyn AttrSource> = Rc::new(net);
        let check = NetCheck::new(
            ctx.instrument_id,
            settings.endpoint,
            settings.interface.clone(),
            LinkRunner::new(command, settings.interface),
            clock,
        )?
        .with_link_dir(SysfsDir::from_source(source));
        Ok(Device::Plain(Box::new(MintedNames::new(check))))
    }
}

/// The program: `[--sim] [--print-manifest]`.
///
/// Serves the driver protocol on stdin and stdout. Started by the daemon (or
/// the root spawner) from a sealed copy, never from a path. `--sim` reads a
/// synthetic interface and needs no link. `--print-manifest` writes the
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
                eprintln!("saw-driver-netcheck: unknown argument");
                return ExitCode::from(2);
            }
        }
    }
    let config = sawbones_driver_sdk::DriverConfig {
        manifest: MANIFEST.to_owned(),
        stage2: true,
    };
    match sawbones_driver_sdk::run(config, NetDriver { sim }) {
        Ok(()) => ExitCode::SUCCESS,
        Err(e) => {
            eprintln!("saw-driver-netcheck: {e}");
            ExitCode::from(1)
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use sawbones_driver_sdk::protocol::{CommandEffect, LinkKind, Manifest};
    use sawbones_instrument::{HealthState, Instrument, ManualClock};
    use sawbones_netcheck::minted::{NET_CHANNELS, NET_DROPPED_CHANNEL};
    use sawbones_reading::{Ident, UtcNanos};

    fn manifest() -> Manifest {
        Manifest::parse(MANIFEST.as_bytes()).unwrap()
    }

    #[test]
    fn the_manifest_is_valid_passive_and_names_one_command() {
        let m = manifest();
        assert_eq!(m.driver.name, "netcheck.passive");
        assert_eq!(m.links, vec![LinkKind::Sysfs, LinkKind::Command]);
        assert!(m.writes.is_empty() && m.settings.is_empty());
        assert_eq!(m.sysfs, ["operstate", "carrier", "speed", "duplex"]);
        assert_eq!(m.commands.len(), 1);
        let c = &m.commands[0];
        assert_eq!(c.name, CMD_ETHTOOL_STATS);
        assert_eq!(
            (c.program.as_str(), c.argv.as_slice()),
            (
                "ethtool",
                ["-S".to_owned(), "{interface}".to_owned()].as_slice()
            )
        );
        assert_eq!(c.effect, CommandEffect::Query);
        assert!(c.slots.is_empty());
    }

    #[test]
    fn the_manifest_channels_are_exactly_the_minted_names() {
        let m = manifest();
        let mut want: Vec<&str> = NET_CHANNELS.to_vec();
        want.push(NET_DROPPED_CHANNEL);
        let mut got: Vec<&str> = m.channels.iter().map(|c| c.name.as_str()).collect();
        want.sort_unstable();
        got.sort_unstable();
        assert_eq!(got, want);
    }

    #[test]
    fn operator_settings_are_checked() {
        let s = |pairs: &[(&str, &str)]| {
            pairs
                .iter()
                .map(|(k, v)| ((*k).to_owned(), (*v).to_owned()))
                .collect::<BTreeMap<_, _>>()
        };
        let ok = parse_settings(&s(&[("interface", "eth0")])).unwrap();
        assert_eq!(ok.interface.as_str(), "eth0");
        assert_eq!(ok.endpoint, "netcheck");
        for bad in [
            s(&[]),
            s(&[("interface", "eth0;reboot")]),
            s(&[("interface", "-S")]),
            s(&[("interface", "eth0"), ("surprise", "x")]),
            s(&[("interface", "eth0"), ("endpoint", "")]),
        ] {
            assert!(parse_settings(&bad).is_err(), "{bad:?}");
        }
    }

    #[test]
    fn the_sim_interface_reads_and_every_observation_passes_the_manifest() {
        let m = manifest();
        let clock: Arc<dyn Clock> = Arc::new(ManualClock::new(UtcNanos::from_unix_nanos(0)));
        let check = NetCheck::new(
            Ident::new("net").unwrap(),
            "unit",
            Interface::new("eth0").unwrap(),
            SimRunner,
            clock,
        )
        .unwrap()
        .with_link_dir(SysfsDir::from_source(Rc::new(sim::SimInterface::default())));
        let mut check = MintedNames::new(check);
        check.identify().unwrap();
        let observations = check.poll().unwrap();
        assert!(observations.len() >= 6, "{}", observations.len());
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
        assert_eq!(check.health().state, HealthState::Ok);
    }
}
