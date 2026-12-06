//! # saw-driver-pinecil: PROVISIONAL
//!
//! The Pinecil V2 soldering iron, read over Bluetooth, as a driver program
//! (`docs/driver-contract.md`, #534, step 7). It wraps the `sawbones-pinecil`
//! reader with the driver SDK. The reader is unchanged: it decodes the 56-byte
//! telemetry payload and builds its eight observations. What changed is how it
//! reaches BlueZ. The reader's `busctl` runner is replaced by [`LinkRunner`],
//! which turns each call into a `link_call` naming one of three commands on
//! [`MANIFEST`]'s list (`get_managed_objects`, `read_value`, `connect`), with
//! typed values only (a timeout, and the two four-digit hexadecimal parts of a
//! characteristic's object name). The **daemon** builds the `busctl` argument
//! vector, with the device's object path from its own configuration, judges it
//! against the reviewed safety table (`standards/driver-safety-bluez-gatt.toml`)
//! and runs it. This process holds no descriptor, runs no program (the stage-2
//! sandbox leaves it no `execve`) and cannot name an object path.
//!
//! **Read only.** The S.A.W. never writes the iron. The safety table refuses
//! every `WriteValue`, `Set`, `Pair`, scan or disconnect whatever this
//! manifest says, and the manifest lists none. The one call that changes
//! anything is `connect`, which opens the Bluetooth link to the one configured
//! iron (class `link`); it changes nothing on the iron.
//!
//! Operator settings at `open`:
//!
//! | Key | Value |
//! |---|---|
//! | `address` | required: the iron's Bluetooth address, `XX:XX:XX:XX:XX:XX`. **Private**: it is needed to find the iron in BlueZ's object list; it is never put in provenance, identity or an error |
//! | `adapter` | optional: `hci0` (default) |
//! | `endpoint` | the label put in provenance and identity, printable, at most 64 bytes, and never an address |
//!
//! The link is named [`LINK_NAME`]. `--sim` ignores the links and reads a
//! synthetic iron ([`sim`]).
//!
//! **Not yet run against a real iron.**

#![forbid(unsafe_code)]

pub mod sim;

use std::collections::BTreeMap;
use std::sync::Arc;

use sawbones_devargs::{AdapterName, BluetoothAddress};
use sawbones_driver_sdk::protocol::RunExit;
use sawbones_driver_sdk::{CommandAnswer, Device, Driver, OpenContext, ProtocolCommand};
use sawbones_instrument::{Clock, InstrumentError, SystemClock};
use sawbones_pinecil::{
    BusCommand, BusMethod, BusctlGatt, CommandRunner, Exit, Pinecil, RunError, RunLimits, RunOutput,
};

/// The manifest, exactly as admitted (its SHA-256 is in the signed
/// configuration).
pub const MANIFEST: &str = include_str!("../manifest.json");

/// The name of the `command` link the daemon offers.
pub const LINK_NAME: &str = "bluez";

/// The manifest's name for the object list call.
pub const CMD_GET_MANAGED_OBJECTS: &str = "get_managed_objects";
/// The manifest's name for the characteristic read.
pub const CMD_READ_VALUE: &str = "read_value";
/// The manifest's name for the connect call.
pub const CMD_CONNECT: &str = "connect";

fn label_ok(text: &str) -> bool {
    (1..=64).contains(&text.len()) && text.bytes().all(|b| (0x20..=0x7e).contains(&b))
}

/// What the operator settings say.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Settings {
    /// The iron's address (private; `Debug` hides it).
    pub address: BluetoothAddress,
    /// The adapter.
    pub adapter: AdapterName,
    /// The label for identity and provenance.
    pub endpoint: String,
}

/// Reads the operator settings, refusing any key it does not know and any
/// value that does not parse. No message holds the address.
///
/// # Errors
///
/// [`InstrumentError::Unsupported`] for a missing `address`, an unknown key or
/// a bad value.
pub fn parse_settings(operator: &BTreeMap<String, String>) -> Result<Settings, InstrumentError> {
    let mut address = None;
    let mut adapter = None;
    let mut endpoint = None;
    for (key, value) in operator {
        match key.as_str() {
            "address" => {
                address = Some(
                    BluetoothAddress::parse(value)
                        .map_err(|_| InstrumentError::Unsupported("bad address setting"))?,
                );
            }
            "adapter" => {
                adapter = Some(
                    AdapterName::new(value)
                        .map_err(|_| InstrumentError::Unsupported("bad adapter setting"))?,
                );
            }
            "endpoint" if label_ok(value) => endpoint = Some(value.clone()),
            "endpoint" => return Err(InstrumentError::Unsupported("bad endpoint label")),
            _ => return Err(InstrumentError::Unsupported("unknown operator setting")),
        }
    }
    Ok(Settings {
        address: address.ok_or(InstrumentError::Unsupported(
            "the iron driver needs the address setting",
        ))?,
        adapter: match adapter {
            Some(a) => a,
            None => AdapterName::new("hci0")
                .map_err(|_| InstrumentError::Unsupported("bad adapter setting"))?,
        },
        endpoint: endpoint.unwrap_or_else(|| "pinecil.v2".to_owned()),
    })
}

/// The reader's [`CommandRunner`] over the daemon's `command` link: each
/// `busctl` call the reader makes becomes one named command with typed
/// values, and the daemon's answer becomes what the process would have
/// printed.
pub struct LinkRunner {
    command: ProtocolCommand,
    device_path: String,
}

impl LinkRunner {
    /// A runner for the iron at `address` on `adapter`, over `command`.
    pub fn new(
        command: ProtocolCommand,
        adapter: &AdapterName,
        address: &BluetoothAddress,
    ) -> Self {
        Self {
            command,
            device_path: adapter.device_path(address),
        }
    }

    /// The command name and its values for `call`, or `None` if the call is
    /// not one of the three (the reader cannot make another).
    fn plan(&self, call: &BusCommand) -> Option<(&'static str, Vec<String>)> {
        let timeout = call.timeout_secs().to_string();
        match call.method() {
            BusMethod::GetManagedObjects => Some((CMD_GET_MANAGED_OBJECTS, vec![timeout])),
            BusMethod::Connect => Some((CMD_CONNECT, vec![timeout])),
            BusMethod::ReadValue => {
                let rest = call
                    .target()?
                    .strip_prefix(self.device_path.as_str())?
                    .strip_prefix("/service")?;
                let (service, chr) = rest.split_once("/char")?;
                Some((
                    CMD_READ_VALUE,
                    vec![timeout, service.to_owned(), chr.to_owned()],
                ))
            }
            _ => None,
        }
    }
}

impl CommandRunner for LinkRunner {
    fn run(&mut self, command: &BusCommand, _limits: &RunLimits) -> Result<RunOutput, RunError> {
        // The limits are the daemon's: the manifest's output cap and deadline.
        let (name, args) = self
            .plan(command)
            .ok_or(RunError::Io(std::io::ErrorKind::InvalidInput))?;
        match self
            .command
            .run(name, &args)
            .map_err(|e| RunError::Io(e.kind()))?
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
            CommandAnswer::Refused => Err(RunError::Io(std::io::ErrorKind::PermissionDenied)),
            CommandAnswer::Failed => Err(RunError::Io(std::io::ErrorKind::Other)),
        }
    }
}

/// The SDK driver for the iron.
#[derive(Debug, Clone, Copy, Default)]
pub struct IronDriver {
    /// Read a synthetic iron instead of the link.
    pub sim: bool,
}

impl Driver for IronDriver {
    fn open(&mut self, ctx: OpenContext) -> Result<Device, InstrumentError> {
        let settings = parse_settings(&ctx.settings)?;
        let clock: Arc<dyn Clock> = Arc::new(SystemClock);
        if self.sim {
            let iron = Pinecil::new(
                ctx.instrument_id,
                settings.endpoint,
                sim::SimGatt::new(),
                clock,
            )?;
            return Ok(Device::Plain(Box::new(iron)));
        }
        let command = ctx
            .links
            .command(LINK_NAME)
            .ok_or(InstrumentError::Unsupported(
                "the iron driver needs a command link named bluez",
            ))?;
        let runner = LinkRunner::new(command, &settings.adapter, &settings.address);
        let gatt = BusctlGatt::new(runner, settings.adapter, settings.address);
        Ok(Device::Plain(Box::new(Pinecil::new(
            ctx.instrument_id,
            settings.endpoint,
            gatt,
            clock,
        )?)))
    }
}

/// The program: `[--sim] [--print-manifest]`.
///
/// Serves the driver protocol on stdin and stdout. Started by the daemon (or
/// the root spawner) from a sealed copy, never from a path. `--sim` reads a
/// synthetic iron and needs no link. `--print-manifest` writes the manifest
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
                eprintln!("saw-driver-pinecil: unknown argument");
                return ExitCode::from(2);
            }
        }
    }
    let config = sawbones_driver_sdk::DriverConfig {
        manifest: MANIFEST.to_owned(),
        stage2: true,
    };
    match sawbones_driver_sdk::run(config, IronDriver { sim }) {
        Ok(()) => ExitCode::SUCCESS,
        Err(e) => {
            eprintln!("saw-driver-pinecil: {e}");
            ExitCode::from(1)
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use sawbones_driver_sdk::protocol::{CommandEffect, LinkKind, Manifest};
    use sawbones_instrument::{Instrument, ManualClock};
    use sawbones_reading::{Ident, UtcNanos};

    fn manifest() -> Manifest {
        Manifest::parse(MANIFEST.as_bytes()).unwrap()
    }

    fn settings(pairs: &[(&str, &str)]) -> BTreeMap<String, String> {
        pairs
            .iter()
            .map(|(k, v)| ((*k).to_owned(), (*v).to_owned()))
            .collect()
    }

    const ADDR: &str = "00:00:5E:00:53:01";

    #[test]
    fn the_manifest_is_valid_read_only_and_names_exactly_three_commands() {
        let m = manifest();
        assert_eq!(m.driver.name, "pinecil.v2");
        assert_eq!(m.links, vec![LinkKind::Command]);
        // Read only: no write frame, no setting to change, no sysfs read.
        assert!(m.writes.is_empty() && m.settings.is_empty() && m.sysfs.is_empty());
        let names: Vec<&str> = m.commands.iter().map(|c| c.name.as_str()).collect();
        assert_eq!(
            names,
            [CMD_GET_MANAGED_OBJECTS, CMD_READ_VALUE, CMD_CONNECT]
        );
        assert!(m.commands.iter().all(|c| c.program == "busctl"));
        let classes: Vec<CommandEffect> = m.commands.iter().map(|c| c.effect).collect();
        assert_eq!(
            classes,
            [
                CommandEffect::Query,
                CommandEffect::Query,
                CommandEffect::Link
            ]
        );
        // No command line names a method that changes state.
        for c in &m.commands {
            for word in &c.argv {
                for bad in ["WriteValue", "Set", "Pair", "StartDiscovery", "Disconnect"] {
                    assert!(!word.contains(bad), "{}: {word}", c.name);
                }
            }
        }
    }

    #[test]
    fn operator_settings_are_checked_and_the_address_is_never_echoed() {
        let ok = parse_settings(&settings(&[("address", ADDR)])).unwrap();
        assert_eq!(ok.adapter.as_str(), "hci0");
        assert_eq!(ok.endpoint, "pinecil.v2");
        let full = parse_settings(&settings(&[
            ("address", ADDR),
            ("adapter", "hci1"),
            ("endpoint", "pinecil-bench"),
        ]))
        .unwrap();
        assert_eq!(full.adapter.as_str(), "hci1");
        assert!(!format!("{full:?}").contains("5E"));
        for bad in [
            settings(&[]),
            settings(&[("address", "not an address")]),
            settings(&[("address", ADDR), ("adapter", "wlan0")]),
            settings(&[("address", ADDR), ("surprise", "x")]),
            settings(&[("address", ADDR), ("endpoint", "")]),
            settings(&[("address", ADDR), ("endpoint", &"x".repeat(65))]),
        ] {
            let e = parse_settings(&bad).unwrap_err();
            assert!(!format!("{e}").contains("5E:00"), "{e}");
        }
    }

    #[test]
    fn the_sim_iron_reads_and_every_observation_passes_the_manifest() {
        let m = manifest();
        let clock: Arc<dyn Clock> = Arc::new(ManualClock::new(UtcNanos::from_unix_nanos(0)));
        let mut iron = Pinecil::new(
            Ident::new("iron").unwrap(),
            "pinecil-bench",
            sim::SimGatt::new(),
            clock,
        )
        .unwrap();
        iron.identify().unwrap();
        for _ in 0..10 {
            let observations = iron.poll().unwrap();
            assert_eq!(observations.len(), 8);
            for o in observations {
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
        }
    }

    /// Every channel the reader can produce is on the manifest, with the
    /// reader's own quantity and unit.
    #[test]
    fn the_manifest_declares_every_channel_the_reader_produces() {
        let m = manifest();
        for (channel, quantity, unit) in sawbones_pinecil::POLL_CHANNELS {
            let decl = m.channel(channel).unwrap();
            assert_eq!(decl.quantity.as_str(), quantity, "{channel}");
            assert_eq!(decl.unit.as_ref().map(|u| u.as_str()), unit, "{channel}");
        }
        assert_eq!(m.channels.len(), sawbones_pinecil::POLL_CHANNELS.len());
    }
}
