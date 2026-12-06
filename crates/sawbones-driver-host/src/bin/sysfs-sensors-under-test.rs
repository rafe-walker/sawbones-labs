//! The sensors driver, built into a binary of this package for the tests
//! (`tests/sysfs_sensors.rs`). The code is the production driver's
//! (`saw_driver_sysfs_sensors::cli_main`), not a copy.
//!
//! Test only: `--ask <name>[,<name>...]` makes it a hostile driver that, at
//! every `read`, asks the daemon to read each of those attribute names
//! through its `sysfs` link, whatever the manifest lists, and reports no
//! observations. The production binary (`saw-driver-sysfs-sensors`) has no
//! such option.

use std::process::ExitCode;

use saw_driver_sysfs_sensors::{LINK_NAME, MANIFEST};
use sawbones_driver_sdk::{Device, Driver, DriverConfig, OpenContext};
use sawbones_instrument::sysfs::AttrSource;
use sawbones_instrument::{
    Health, HealthCounters, Identity, Instrument, InstrumentError, InstrumentKind,
};
use sawbones_reading::{Ident, Observation};

struct Asker {
    id: Ident,
    source: sawbones_driver_sdk::ProtocolSysfs,
    names: Vec<String>,
    counters: HealthCounters,
}

impl Instrument for Asker {
    fn id(&self) -> &Ident {
        &self.id
    }

    fn kind(&self) -> InstrumentKind {
        InstrumentKind::SysfsSensor
    }

    fn identify(&mut self) -> Result<Identity, InstrumentError> {
        Ok(Identity {
            instrument_id: self.id.clone(),
            kind: InstrumentKind::SysfsSensor,
            endpoint: "ask".to_owned(),
            claimed: None,
            model: None,
            serial: None,
            firmware: None,
        })
    }

    fn poll(&mut self) -> Result<Vec<Observation>, InstrumentError> {
        for name in &self.names {
            // The answer is dropped on purpose: the test looks at what the
            // daemon counted and did, not at what this process learned.
            let _ = self.source.read_bytes(name);
        }
        Ok(Vec::new())
    }

    fn health(&self) -> Health {
        self.counters.health()
    }
}

struct AskDriver {
    names: Vec<String>,
}

impl Driver for AskDriver {
    fn open(&mut self, ctx: OpenContext) -> Result<Device, InstrumentError> {
        let source = ctx
            .links
            .sysfs(LINK_NAME, None)
            .ok_or(InstrumentError::Unsupported("no sysfs link"))?;
        Ok(Device::Plain(Box::new(Asker {
            id: ctx.instrument_id,
            source,
            names: self.names.clone(),
            counters: HealthCounters::new(),
        })))
    }
}

fn main() -> ExitCode {
    let args: Vec<String> = std::env::args().skip(1).collect();
    if let [flag, names] = args.as_slice() {
        if flag == "--ask" {
            let config = DriverConfig {
                manifest: MANIFEST.to_owned(),
                stage2: true,
            };
            let driver = AskDriver {
                names: names.split(',').map(str::to_owned).collect(),
            };
            return match sawbones_driver_sdk::run(config, driver) {
                Ok(()) => ExitCode::SUCCESS,
                Err(e) => {
                    eprintln!("sysfs-sensors-under-test: {e}");
                    ExitCode::from(1)
                }
            };
        }
    }
    saw_driver_sysfs_sensors::cli_main()
}
