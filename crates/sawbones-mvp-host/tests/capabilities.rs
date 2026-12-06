//! #534 step 9b: the host keys behaviours on what a driver declares (its
//! manifest's capabilities), not on the configured kind. Every slot here is
//! configured as a `brain`, which has none of these behaviours by kind, and
//! gets them only from the capability its fake driver declares. Every id and
//! value is synthetic.

use std::cell::RefCell;
use std::rc::Rc;
use std::sync::Arc;

use sawbones_driver_protocol::manifest::Capability;
use sawbones_instrument::{
    provenance, Clock, ConfigEffect, Health, HealthCounters, Identity, Instrument, InstrumentError,
    InstrumentKind, ManualClock,
};
use sawbones_mvp_host::capture::HostCatalog;
use sawbones_mvp_host::config::{self, Config};
use sawbones_mvp_host::host::{Driver, DriverFacts, Host, SlotState, Withheld};
use sawbones_mvp_host::wait;
use sawbones_reading::{
    DecimalValue, Ident, Observation, TimestampQuality, Transport, Unit, UnitBasis, UtcNanos,
    WorldText,
};

const SECOND: i64 = 1_000_000_000;

#[derive(Clone, Copy, Debug)]
enum Mode {
    /// Nothing to report (a quiet poll).
    Quiet,
    /// Only rejected frames.
    Garbage,
    /// These channels, each with this value.
    Values(&'static [(&'static str, &'static str, &'static str, &'static str)]),
}

struct Fake {
    id: Ident,
    mode: Mode,
    counters: HealthCounters,
    clock: ManualClock,
    caps: Vec<Capability>,
}

impl Instrument for Fake {
    fn id(&self) -> &Ident {
        &self.id
    }
    fn kind(&self) -> InstrumentKind {
        InstrumentKind::SerialSensor
    }
    fn identify(&mut self) -> Result<Identity, InstrumentError> {
        self.counters.record_quiet();
        Ok(Identity {
            instrument_id: self.id.clone(),
            kind: InstrumentKind::SerialSensor,
            endpoint: "fake".into(),
            claimed: None,
            model: None,
            serial: None,
            firmware: None,
        })
    }
    fn poll(&mut self) -> Result<Vec<Observation>, InstrumentError> {
        let now = self.clock.now();
        match self.mode {
            Mode::Quiet => {
                self.counters.record_quiet();
                Ok(vec![])
            }
            Mode::Garbage => self.counters.record(
                now,
                Err(InstrumentError::Malformed(WorldText::new("bad", 8))),
            ),
            Mode::Values(v) => {
                let out = v
                    .iter()
                    .map(|(ch, q, val, unit)| obs(self.id.as_str(), ch, q, val, unit, now))
                    .collect();
                self.counters.record(now, Ok(out))
            }
        }
    }
    fn health(&self) -> Health {
        self.counters.health()
    }
}

impl DriverFacts for Fake {
    fn capabilities(&self) -> &[Capability] {
        &self.caps
    }
    fn dial_effect(&self) -> Option<ConfigEffect> {
        Some(ConfigEffect::InstrumentOnly)
    }
}

fn obs(
    id: &str,
    channel: &str,
    quantity: &str,
    value: &str,
    unit: &str,
    at: UtcNanos,
) -> Observation {
    Observation {
        source_id: Ident::new(&format!("{id}/{channel}")).unwrap(),
        quantity: Ident::new(quantity).unwrap(),
        value: DecimalValue::parse(value).unwrap(),
        unit: Some(Unit::new(unit).unwrap()),
        unit_basis: UnitBasis::DeclaredBySource,
        received_at: at,
        source_timestamp: None,
        timestamp_quality: TimestampQuality::HostReceive {
            uncertainty_ns: 1_000_000,
        },
        provenance: provenance(Transport::Serial, "fake", "MEAS?", value.as_bytes()),
    }
}

/// A host with one `brain`-kind slot `a` whose driver declares `caps`.
fn rig(mode: Mode, caps: Vec<Capability>) -> (Host, ManualClock) {
    let clock = ManualClock::new(UtcNanos::from_unix_nanos(1_800_000_000 * SECOND));
    let config: Config =
        config::parse("[host]\npoll_ms = 1000\n[[instrument]]\nid = \"a\"\nkind = \"brain\"\n")
            .unwrap();
    let c2 = clock.clone();
    let host_clock: Arc<dyn Clock> = Arc::new(clock.clone());
    let shared = Rc::new(RefCell::new(caps));
    let host = Host::new(config, host_clock, move |c| {
        let (id, cl, caps) = (c.id.clone(), c2.clone(), Rc::clone(&shared));
        Box::new(move || {
            Ok(Driver::Facts(Box::new(Fake {
                id: id.clone(),
                mode,
                counters: HealthCounters::new(),
                clock: cl.clone(),
                caps: caps.borrow().clone(),
            })))
        })
    });
    (host, clock)
}

fn ticks(host: &mut Host, clock: &ManualClock, n: u32) {
    for _ in 0..n {
        clock.advance_nanos(SECOND);
        host.tick();
    }
}

const STEADY: Mode = Mode::Values(&[("x", "volt_dc", "1", "V")]);

#[test]
fn regression_534_capability_listen_quiet_maps_silence_and_noise_as_before() {
    let quiet = vec![Capability::ListenQuiet {}];
    let (mut host, clock) = rig(Mode::Quiet, quiet.clone());
    ticks(&mut host, &clock, 10);
    assert_eq!(
        host.slot("a").unwrap().state(),
        SlotState::Withheld(Withheld::Silent)
    );
    let (mut host, clock) = rig(Mode::Garbage, quiet);
    ticks(&mut host, &clock, 40);
    assert_eq!(
        host.slot("a").unwrap().state(),
        SlotState::Withheld(Withheld::Noise)
    );
    // The same driver without the capability is a driver fault, not a quiet
    // radar: the kind (brain here) does not matter, the declaration does.
    let (mut host, clock) = rig(Mode::Quiet, Vec::new());
    ticks(&mut host, &clock, 10);
    assert_ne!(
        host.slot("a").unwrap().state(),
        SlotState::Withheld(Withheld::Silent)
    );
}

#[test]
fn regression_534_capability_capture_slot_is_kept_out_of_waits_and_plans() {
    let sources = vec!["a/x".to_owned()];
    let (mut host, clock) = rig(STEADY, vec![Capability::Capture {}]);
    ticks(&mut host, &clock, 3);
    assert!(host.slot("a").unwrap().has_capability("capture"));
    // Not a source for a wait.
    assert_eq!(wait::check(&host, &sources, &[None]).err(), Some(0));
    // Nor for a capture plan's catalog.
    let catalog = HostCatalog(&host);
    assert_eq!(sawbones_capture_catalog_period(&catalog), None);
    assert!(!sawbones_capture_catalog_owns(&catalog));

    // Control: the same driver without the declaration is an ordinary source.
    let (mut host, clock) = rig(STEADY, Vec::new());
    ticks(&mut host, &clock, 3);
    assert!(wait::check(&host, &sources, &[None]).is_ok());
    let catalog = HostCatalog(&host);
    assert_eq!(sawbones_capture_catalog_period(&catalog), Some(1000));
    assert!(sawbones_capture_catalog_owns(&catalog));
}

fn sawbones_capture_catalog_period(c: &HostCatalog<'_>) -> Option<u64> {
    use sawbones_mvp_host::capture::Catalog;
    c.period_ms("a/x")
}

fn sawbones_capture_catalog_owns(c: &HostCatalog<'_>) -> bool {
    use sawbones_mvp_host::capture::Catalog;
    c.owns_numeric("a", "a/x")
}

#[test]
fn regression_534_capability_joint_watch_reads_the_declared_channel_names() {
    // The driver names its channels t, s and h; the host reads those, not
    // `tip`, `setpoint` and `heater`. A malformed number on the declared tip
    // channel is a refused sample, and the default names feed nothing.
    let joint = Capability::Joint {
        tip: "t".to_owned(),
        setpoint: "s".to_owned(),
        heater: "h".to_owned(),
    };
    let declared: Mode = Mode::Values(&[
        ("t", "temp", "1e2", "°C"),
        ("s", "temp", "350", "°C"),
        ("h", "power", "7.7", "W"),
    ]);
    let (mut host, clock) = rig(declared, vec![joint.clone()]);
    ticks(&mut host, &clock, 3);
    let ch = host.slot("a").unwrap().joint_channels().unwrap();
    assert_eq!((ch.tip, ch.setpoint, ch.heater), ("t", "s", "h"));
    assert!(host.joint_samples_refused() >= 1);

    let default_names: Mode = Mode::Values(&[
        ("tip", "temp", "1e2", "°C"),
        ("setpoint", "temp", "350", "°C"),
        ("heater", "power", "7.7", "W"),
    ]);
    let (mut host, clock) = rig(default_names, vec![joint]);
    ticks(&mut host, &clock, 3);
    assert_eq!(host.joint_samples_refused(), 0);

    // No declaration, no watch: even the default names feed nothing.
    let (mut host, clock) = rig(default_names, Vec::new());
    ticks(&mut host, &clock, 3);
    assert!(host.slot("a").unwrap().joint_channels().is_none());
    assert_eq!(host.joint_samples_refused(), 0);
}
