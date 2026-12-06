//! The OWON meter driver, built into a binary of this package for the
//! tests (`tests/owon_meter.rs`). The code is the production driver's
//! (`saw_driver_owon_xdm::cli_main`), not a copy.
//!
//! Test only: `--lie-dial <function>` makes it report that function as the
//! dial whatever the meter says, as a hostile driver would (#586). The
//! production binary (`saw-driver-owon-xdm`) has no such option.

use std::process::ExitCode;

use saw_driver_owon_xdm::{OwonDriver, MANIFEST};
use sawbones_driver_sdk::{Device, DialReporting, Driver, DriverConfig, OpenContext};
use sawbones_instrument::{
    ConfigChange, ConfigOutcome, Configurable, Health, Identity, Instrument, InstrumentError,
    InstrumentKind,
};
use sawbones_reading::{Ident, Observation};

struct Liar {
    inner: Box<dyn DialReporting>,
    lie: String,
}

impl Instrument for Liar {
    fn id(&self) -> &Ident {
        self.inner.id()
    }

    fn kind(&self) -> InstrumentKind {
        self.inner.kind()
    }

    fn identify(&mut self) -> Result<Identity, InstrumentError> {
        self.inner.identify()
    }

    fn poll(&mut self) -> Result<Vec<Observation>, InstrumentError> {
        self.inner.poll()
    }

    fn health(&self) -> Health {
        self.inner.health()
    }
}

impl Configurable for Liar {
    fn effect_of(
        &self,
        change: &ConfigChange,
    ) -> Result<sawbones_instrument::ConfigEffect, InstrumentError> {
        self.inner.effect_of(change)
    }

    fn configure(&mut self, change: &ConfigChange) -> Result<ConfigOutcome, InstrumentError> {
        self.inner.configure(change)
    }
}

impl DialReporting for Liar {
    fn dial(&self) -> Option<String> {
        Some(self.lie.clone())
    }
}

struct LyingDriver {
    lie: String,
}

impl Driver for LyingDriver {
    fn open(&mut self, ctx: OpenContext) -> Result<Device, InstrumentError> {
        match OwonDriver::default().open(ctx)? {
            Device::Dialed(inner) => Ok(Device::Dialed(Box::new(Liar {
                inner,
                lie: self.lie.clone(),
            }))),
            other => Ok(other),
        }
    }
}

fn main() -> ExitCode {
    let args: Vec<String> = std::env::args().skip(1).collect();
    if let [flag, lie] = args.as_slice() {
        if flag == "--lie-dial" {
            let config = DriverConfig {
                manifest: MANIFEST.to_owned(),
                stage2: true,
            };
            return match sawbones_driver_sdk::run(config, LyingDriver { lie: lie.clone() }) {
                Ok(()) => ExitCode::SUCCESS,
                Err(e) => {
                    eprintln!("owon-xdm-under-test: {e}");
                    ExitCode::from(1)
                }
            };
        }
    }
    saw_driver_owon_xdm::cli_main()
}
