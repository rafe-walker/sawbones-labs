//! Every reader the host builds, built here and nowhere else, and every
//! channel, quantity and unit name the host relies on. When the readers'
//! constructors change, this is the one module that follows them.
//!
//! Every reader takes the same shape (the bench MVP conventions, rule 5):
//! `new(id, endpoint label, <link, directory or source>, Arc<dyn Clock>)`.
//! The endpoint is always the instrument's operator label, never a port
//! path, a sysfs path that holds a serial (the DS18B20's) or a Bluetooth
//! address. Serial ports are opened only through `sawbones-serial`: the
//! meter with [`Port`] (it must ask SCPI questions), the radar with
//! [`ListenPort`] (receive only, opened read-only, so the kernel refuses a
//! write too), both renamed to the label with `with_label`. A radar that
//! runs as a driver program (#534, step 5) gets that listen-only port as a
//! `serial_listen` link: the daemon reads it and passes the bytes on, and the
//! program has no way to write it.

use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::Duration;

#[cfg(feature = "in-process-brain")]
use sawbones_brain::{BrainHealth, BrainRoots};
use sawbones_capture::LineSettings;
use sawbones_devargs::{AdapterName, BluetoothAddress, Interface};
use sawbones_instrument::sysfs::{find_by_name, SysfsDir};
use sawbones_instrument::{
    vocab, Clock, ConfigEffect, Configurable, Health, Identity, Instrument, InstrumentError, Link,
    ListenLink,
};
#[cfg(feature = "in-process-radar")]
use sawbones_ld2410::Ld2410;
#[cfg(feature = "in-process-netcheck")]
use sawbones_netcheck::{
    minted::MintedNames, CommandLine, CommandRunner, NetCheck, ProcessRunner as NetRunner, Program,
    RunError, RunLimits, RunOutput,
};
#[cfg(feature = "in-process-iron")]
use sawbones_pinecil::{BusctlGatt, GattSource, Pinecil, ProcessRunner};
#[cfg(feature = "in-process-sensors")]
use sawbones_powerz::Km003c;
use sawbones_serial::{ListenPort, Port, SerialSettings};
#[cfg(feature = "in-process-sensors")]
use sawbones_sysfs_sensors::{Dht22, Ds18b20, KionixAccel, Sht45};
#[cfg(feature = "in-process-meter")]
use sawbones_xdm1241::{ChannelStatus, Function, Settings, Xdm1241};

use sawbones_driver_host::safety::safety_table;
use sawbones_driver_host::{
    widening, Admission, AdmittedDriver, CommandLink, DenyAllWrites, HostLink, LinkSet,
    ProcessExec, RemoteConfig, RemoteInstrument, RemoteState, SpawnSpec, StaticCheck,
    SubscribeSpec, SwapError, SwapTo, SysfsLink, Widening, WriteCheck,
};
use sawbones_driver_protocol::manifest::{Capability, Manifest};
use sawbones_instrument::InstrumentKind;

#[cfg(feature = "in-process-meter")]
use crate::config::TempUnit;
use crate::config::{DriverEntry, Endpoint, InstrumentConfig, Kind};
use crate::host::{Attacher, Driver, DriverFacts, DriverRun, Opener, SwapFailure};
use crate::taps::{self, driver::DriverTap, driver::TapCapture, TapSettings};

/// The power meter's bus voltage channel (`<id>/vbus`). The host's energy
/// totals read this and [`CHANNEL_IBUS`] from observations, whichever program
/// made them; the power meter's driver declares both in its manifest.
pub const CHANNEL_VBUS: &str = "vbus";
/// The power meter's bus current channel (`<id>/ibus`).
pub const CHANNEL_IBUS: &str = "ibus";
/// The hwmon `name` the POWER-Z meter's kernel driver registers, which
/// `discover` looks for.
pub const HWMON_NAME_POWERZ: &str = "powerz";
/// The hwmon `name` the SHT45's kernel driver registers.
pub const HWMON_NAME_SHT4X: &str = "sht4x";
/// The name of the `sysfs` link the sensors driver is given.
pub const SENSORS_LINK: &str = "device";
/// The name of the listen-only serial link the radar driver is given.
pub const RADAR_LINK: &str = "port";
/// The name of the listen-only serial link the tap driver is given.
pub const TAP_LINK: &str = "port";
/// The name of the `command` link the iron's driver is given.
pub const IRON_LINK: &str = "bluez";
/// Where `busctl` is, on Debian and Raspberry Pi OS (to verify on the unit
/// computer). The daemon's command link holds the path; a driver never names
/// one.
pub const BUSCTL_PATH: &str = "/usr/bin/busctl";
/// The unit of volts.
pub const UNIT_VOLT: &str = vocab::unit::VOLT;
/// The unit of amps.
pub const UNIT_AMP: &str = vocab::unit::AMPERE;

/// The one directory under `class_dir` whose driver `name` is `name`.
///
/// # Errors
///
/// [`InstrumentError::Absent`] when none matches, and
/// [`InstrumentError::Unsupported`] when more than one does: the operator
/// must then name the directory with `sysfs`.
pub fn discover_one(class_dir: &Path, name: &str) -> Result<SysfsDir, InstrumentError> {
    let mut found = find_by_name(class_dir, name);
    match found.len() {
        0 => Err(InstrumentError::Absent(format!(
            "no {name} device under {}",
            class_dir.display()
        ))),
        1 => Ok(found.remove(0)),
        _ => Err(InstrumentError::Unsupported(
            "more than one device matches; name its directory with 'sysfs'",
        )),
    }
}

fn sysfs_dir(endpoint: &Endpoint, driver_name: &str) -> Result<SysfsDir, InstrumentError> {
    match endpoint {
        Endpoint::Sysfs(dir) => Ok(SysfsDir::new(dir)),
        Endpoint::Discover(class) => discover_one(class, driver_name),
        _ => Err(InstrumentError::Unsupported("not a sysfs endpoint")),
    }
}

fn serial(endpoint: &Endpoint) -> Result<(PathBuf, SerialSettings), InstrumentError> {
    match endpoint {
        Endpoint::Serial { port, line } => Ok((
            port.clone(),
            SerialSettings::parse(line)
                .map_err(|_| InstrumentError::Unsupported("line settings"))?,
        )),
        _ => Err(InstrumentError::Unsupported("not a serial endpoint")),
    }
}

#[cfg(feature = "in-process-meter")]
impl<L: Link> DriverFacts for Xdm1241<L> {
    fn capabilities(&self) -> &[Capability] {
        &[Capability::Dial {}]
    }

    fn configurable(&mut self) -> Option<&mut dyn Configurable> {
        Some(self)
    }

    /// From the last poll's main display function. A poll in which the
    /// function changed is treated as unknown: the function it names is
    /// the one before the dial moved. So is a reader whose last poll did not
    /// read the main display at all, even if a function change has been
    /// confirmed since: only a successful poll makes the dial known (#332).
    fn dial_effect(&self) -> Option<ConfigEffect> {
        let report = self.last_poll();
        if report.primary == ChannelStatus::FunctionChanged
            || report.primary == ChannelStatus::NotRead
        {
            return None;
        }
        report.function.map(Function::effect)
    }

    fn on_current_function(&self) -> Option<bool> {
        let report = self.last_poll();
        if report.primary == ChannelStatus::FunctionChanged
            || report.primary == ChannelStatus::NotRead
        {
            return None;
        }
        report
            .function
            .map(|f| matches!(f, Function::CurrDc | Function::CurrAc))
    }
}

/// The driver-backed meter answers the dial question from the function the
/// driver reported at its last poll, but only when the daemon's own parse of
/// the meter's raw `FUNC?` reply agrees (#586); otherwise it is unknown.
impl DriverFacts for RemoteInstrument {
    fn capabilities(&self) -> &[Capability] {
        &self.driver().manifest.capabilities
    }

    fn configurable(&mut self) -> Option<&mut dyn Configurable> {
        Some(self)
    }

    fn dial_effect(&self) -> Option<ConfigEffect> {
        RemoteInstrument::dial_effect(self)
    }

    fn on_current_function(&self) -> Option<bool> {
        RemoteInstrument::on_current_function(self)
    }

    fn driver_run(&self) -> Option<DriverRun> {
        Some(driver_run_of(self))
    }

    fn driver_crashes(&self) -> u64 {
        self.stats().crashes
    }

    fn driver_diag(&self) -> Option<crate::diag::DriverDiag> {
        Some(driver_diag_of(self))
    }

    fn swap_widening(&self, to: &SwapTo) -> Widening {
        widening(&self.driver().manifest, &to.driver.manifest)
    }

    fn swap_driver(&mut self, to: SwapTo) -> Result<(), SwapFailure> {
        self.swap(to).map_err(swap_failure_of)
    }
}

/// The in-process radar declares what the radar driver's manifest declares.
#[cfg(feature = "in-process-radar")]
impl<L: ListenLink> DriverFacts for Ld2410<L> {
    fn capabilities(&self) -> &[Capability] {
        &[Capability::ListenQuiet {}]
    }

    fn dial_effect(&self) -> Option<ConfigEffect> {
        // No dial: a listen-only radar.
        Some(ConfigEffect::InstrumentOnly)
    }
}

/// The in-process iron declares what the iron driver's manifest declares.
#[cfg(feature = "in-process-iron")]
pub struct InProcessIron<G: GattSource> {
    iron: Pinecil<G>,
    caps: [Capability; 1],
}

#[cfg(feature = "in-process-iron")]
impl<G: GattSource> Instrument for InProcessIron<G> {
    fn id(&self) -> &sawbones_reading::Ident {
        self.iron.id()
    }

    fn kind(&self) -> InstrumentKind {
        self.iron.kind()
    }

    fn identify(&mut self) -> Result<Identity, InstrumentError> {
        self.iron.identify()
    }

    fn poll(&mut self) -> Result<Vec<sawbones_reading::Observation>, InstrumentError> {
        self.iron.poll()
    }

    fn health(&self) -> Health {
        self.iron.health()
    }

    fn refused_identity(&self) -> Option<Identity> {
        self.iron.refused_identity()
    }
}

#[cfg(feature = "in-process-iron")]
impl<G: GattSource> DriverFacts for InProcessIron<G> {
    fn capabilities(&self) -> &[Capability] {
        &self.caps
    }

    fn dial_effect(&self) -> Option<ConfigEffect> {
        // No dial: a soldering iron.
        Some(ConfigEffect::InstrumentOnly)
    }
}

/// Where a driver program is in its life, as the inventory shows it.
pub(crate) fn driver_run_of(remote: &RemoteInstrument) -> DriverRun {
    match remote.state() {
        RemoteState::Starting => DriverRun::Starting,
        RemoteState::Serving => DriverRun::Serving,
        RemoteState::Restarting => DriverRun::Restarting,
        RemoteState::Withheld(_) => DriverRun::Withheld,
        RemoteState::Closed => DriverRun::Closed,
    }
}

/// What `sawd diag` shows of a driver program: read-only accessors only.
pub(crate) fn driver_diag_of(remote: &RemoteInstrument) -> crate::diag::DriverDiag {
    crate::diag::DriverDiag {
        run: match remote.state() {
            RemoteState::Starting => "starting",
            RemoteState::Serving => "serving",
            RemoteState::Restarting => "restarting",
            RemoteState::Withheld(_) => "withheld",
            RemoteState::Closed => "closed",
        },
        pid: remote.pid(),
        stats: remote.stats(),
        log: remote.log_lines(),
    }
}

/// Why a version swap did not happen, in the host's words.
pub(crate) fn swap_failure_of(e: SwapError) -> SwapFailure {
    match e {
        SwapError::Closed => SwapFailure::Closed,
        SwapError::OtherDriver => SwapFailure::OtherDriver,
        SwapError::Start(why) => SwapFailure::StartFailed(why),
        SwapError::IdentityDiffers => SwapFailure::IdentityDiffers,
    }
}

/// A driver-backed sensor: the driver-program facts of the meter's
/// [`RemoteInstrument`], and no settings or dial.
pub struct NoSettings(pub RemoteInstrument);

impl Instrument for NoSettings {
    fn id(&self) -> &sawbones_reading::Ident {
        self.0.id()
    }

    fn kind(&self) -> InstrumentKind {
        self.0.kind()
    }

    fn identify(&mut self) -> Result<Identity, InstrumentError> {
        self.0.identify()
    }

    fn poll(&mut self) -> Result<Vec<sawbones_reading::Observation>, InstrumentError> {
        self.0.poll()
    }

    fn health(&self) -> Health {
        self.0.health()
    }

    fn refused_identity(&self) -> Option<Identity> {
        self.0.refused_identity()
    }
}

impl DriverFacts for NoSettings {
    fn capabilities(&self) -> &[Capability] {
        &self.0.driver().manifest.capabilities
    }

    fn dial_effect(&self) -> Option<ConfigEffect> {
        // No dial: a sensor without settings, or a listen-only tap.
        Some(ConfigEffect::InstrumentOnly)
    }
    fn driver_run(&self) -> Option<DriverRun> {
        Some(driver_run_of(&self.0))
    }

    fn driver_crashes(&self) -> u64 {
        self.0.stats().crashes
    }

    fn driver_diag(&self) -> Option<crate::diag::DriverDiag> {
        Some(driver_diag_of(&self.0))
    }

    fn swap_widening(&self, to: &SwapTo) -> Widening {
        widening(&self.0.driver().manifest, &to.driver.manifest)
    }

    fn swap_driver(&mut self, to: SwapTo) -> Result<(), SwapFailure> {
        self.0.swap(to).map_err(swap_failure_of)
    }
}

/// Whether admission refuses a driver that is not a static executable
/// (`docs/driver-contract.md`, section 5, #534). Required in every build
/// except one made with the cargo feature `dynamic-drivers`, which only the
/// test builds turn on (this crate's and `sawbones-driver-host`'s
/// dev-dependencies). It is fixed when the daemon is built: no flag, no
/// environment variable and no configuration key can change it.
pub const STATIC_CHECK: StaticCheck = if cfg!(feature = "dynamic-drivers") {
    StaticCheck::Skip
} else {
    StaticCheck::Require
};

/// The socket of the root spawner (`saw-driver-spawn`, #534 step 2a). A
/// constant: the daemon has no direct-spawn mode.
pub const DRIVER_SPAWNER_SOCKET: &str = "/run/saw-driver-spawn/spawn.sock";

/// Admits the meter driver `entry` names: the executable and the manifest are
/// read once, hashed against the signed values, the executable is copied into
/// a sealed memory file, and the safety table is loaded. What it returns is
/// all a start or a version swap needs. The driver starts through the root
/// spawner (the daemon has no direct-spawn mode).
///
/// # Errors
///
/// A host-written reason: a file is missing, a hash is not the signed one, the
/// manifest is not valid, the safety table does not load, or the table is not
/// one for a link the manifest declares.
pub fn admit_meter_driver(entry: &DriverEntry) -> Result<SwapTo, String> {
    admit_driver(entry)
}

/// Admits the driver `entry` names, as [`admit_meter_driver`] does. The safety
/// table is the one the driver's manifest names (`safety`, #534 step 9b),
/// looked up in the daemon's closed registry of built-in tables; the owner
/// sees the name through the signed manifest hash. **A manifest with no
/// `safety`, or one the registry does not know, gets no writes and runs no
/// commands at all** (`docs/driver-contract.md`, 3.2), which is right for the
/// read-only sensors. A table is only used for the link kind it was written
/// for: a manifest that names a table but does not declare that link is
/// refused.
///
/// # Errors
///
/// As [`admit_meter_driver`].
pub fn admit_driver(entry: &DriverEntry) -> Result<SwapTo, String> {
    let admitted = AdmittedDriver::load_checked(
        &Admission {
            name: entry.name.clone(),
            version: entry.version.clone(),
            exe_path: entry.exe.clone(),
            exe_sha256: entry.exe_sha256.clone(),
            manifest_path: entry.manifest.clone(),
            manifest_sha256: entry.manifest_sha256.clone(),
        },
        STATIC_CHECK,
    )
    .map_err(|e| format!("driver not admitted: {e}"))?;
    let write_check = write_check_for(&admitted.manifest)?;
    Ok(SwapTo {
        driver: Arc::new(admitted),
        spawn: SpawnSpec {
            // Unused in spawner mode: the spawner owns the launcher.
            launcher: PathBuf::from("/nonexistent"),
            work_dir: PathBuf::from("/"),
            args: Vec::new(),
            spawner_socket: Some(PathBuf::from(DRIVER_SPAWNER_SOCKET)),
        },
        write_check,
    })
}

/// The write check the manifest's `safety` name gives: the registry's table,
/// or [`DenyAllWrites`] for no name or an unknown one. A table written for a
/// link kind the manifest does not declare is refused (fail closed).
pub(crate) fn write_check_for(manifest: &Manifest) -> Result<Box<dyn WriteCheck>, String> {
    let Some(name) = manifest.safety.as_deref() else {
        return Ok(Box::new(DenyAllWrites));
    };
    match safety_table(name)? {
        None => Ok(Box::new(DenyAllWrites)),
        Some(t) if manifest.links.contains(&t.link) => Ok(t.check),
        Some(t) => Err(format!(
            "driver not admitted: safety table {name} is for a {:?} link, which the manifest does not declare",
            t.link
        )),
    }
}

/// What the daemon's host reloads with: the real openers, and the drivers
/// (the meter's, the sensors') admitted through [`admit_driver`].
pub struct RealAttacher {
    clock: Arc<dyn Clock>,
    state_dir: Option<PathBuf>,
}

impl RealAttacher {
    /// An attacher on `clock`; `state_dir` is where a serial tap writes its
    /// capture files.
    #[must_use]
    pub fn new(clock: Arc<dyn Clock>, state_dir: Option<PathBuf>) -> Self {
        RealAttacher { clock, state_dir }
    }
}

impl Attacher for RealAttacher {
    fn opener(&mut self, config: &InstrumentConfig) -> Opener {
        real_opener_in(config, Arc::clone(&self.clock), self.state_dir.clone())
    }

    fn admit(&mut self, config: &InstrumentConfig) -> Result<SwapTo, String> {
        let entry = config
            .driver
            .as_ref()
            .ok_or_else(|| "the instrument names no driver".to_owned())?;
        let to = admit_driver(entry)?;
        if config.kind == Kind::Other {
            // A version swap or attach whose links the configuration does
            // not supply is refused here, before anything runs.
            generic_plan(&to.driver.manifest, &config.endpoint)
                .map_err(|why| format!("driver not admitted: {why}"))?;
        }
        Ok(to)
    }
}

/// The meter as a driver program: the daemon holds the serial port and passes
/// bytes; the program is admitted by hash, started by the spawner as its own
/// user, and every write passes the SCPI safety table.
///
/// # Errors
///
/// The driver is not admitted (a file is missing or does not hash to the
/// signed value), the safety table does not load, or the id is refused.
pub fn driver_meter<L: Link + Send + 'static>(
    config: &InstrumentConfig,
    entry: &DriverEntry,
    endpoint: &str,
    link: L,
    clock: &Arc<dyn Clock>,
) -> Result<Driver, InstrumentError> {
    let to = admit_meter_driver(entry).map_err(InstrumentError::Io)?;
    let mut remote = RemoteConfig::new(
        config.id.clone(),
        InstrumentKind::Multimeter,
        to.driver,
        to.spawn,
        LinkSet::new().with("port", HostLink::Serial(Box::new(link))),
    );
    remote.limits.startup_deadline = Duration::from_secs(15);
    remote.limits.request_deadline = Duration::from_secs(10);
    remote.write_check = to.write_check;
    remote.clock = Arc::clone(clock);
    remote
        .settings
        .insert("endpoint".to_owned(), endpoint.to_owned());
    if let Some(unit) = config.temp_unit {
        remote
            .settings
            .insert("temp_unit".to_owned(), unit.spelling().to_owned());
    }
    Ok(Driver::Facts(Box::new(RemoteInstrument::new(remote)?)))
}

/// A hwmon or IIO sensor, or the POWER-Z meter, as a driver program: the
/// daemon holds the device directory and reads each attribute the driver asks
/// for through the `sysfs` link; the program is admitted by hash and started
/// by the spawner as its own user. `dir` is where the sensor is now (found
/// by `discover` or named in the configuration).
///
/// # Errors
///
/// The driver is not admitted (a file is missing or does not hash to the
/// signed value), or the id is refused.
pub fn driver_sensor(
    config: &InstrumentConfig,
    entry: &DriverEntry,
    dir: &SysfsDir,
) -> Result<Driver, InstrumentError> {
    let to = admit_driver(entry).map_err(InstrumentError::Io)?;
    let kind = if config.kind == Kind::Km003c {
        InstrumentKind::UsbPowerMeter
    } else {
        InstrumentKind::SysfsSensor
    };
    let mut remote = RemoteConfig::new(
        config.id.clone(),
        kind,
        to.driver,
        to.spawn,
        LinkSet::new().with(SENSORS_LINK, HostLink::Sysfs(SysfsLink::new(dir.path()))),
    );
    remote.limits.startup_deadline = Duration::from_secs(15);
    remote.limits.request_deadline = Duration::from_secs(10);
    remote.write_check = to.write_check;
    remote
        .settings
        .insert("family".to_owned(), config.kind.as_str().to_owned());
    // The label is the reading's endpoint, as it is for an in-process reader:
    // never the directory, which for a DS18B20 holds the probe's serial.
    remote
        .settings
        .insert("endpoint".to_owned(), config.label.as_str().to_owned());
    if config.kind == Kind::Ds18b20 {
        // The probe's 1-Wire id is its directory's name, and the driver
        // cannot look at the directory.
        if let Some(name) = dir.dir_name() {
            remote.settings.insert("dir_name".to_owned(), name);
        }
    }
    Ok(Driver::Facts(Box::new(NoSettings(RemoteInstrument::new(
        remote,
    )?))))
}

/// The name of the serial link of a third-party family (`serial` or
/// `serial_listen` in its manifest).
pub const GENERIC_PORT_LINK: &str = "port";
/// The name of the `sysfs` link of a third-party family.
pub const GENERIC_SYSFS_LINK: &str = "device";
/// The name of the `command` link of a third-party family.
pub const GENERIC_COMMAND_LINK: &str = "command";

/// What a third-party family's manifest and its configuration together
/// allow to be opened (#534 step 9b.6). Built by [`generic_plan`], which
/// refuses every mismatch.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct GenericPlan {
    /// The serial port, its line settings, and whether the link is
    /// listen-only (`serial_listen`).
    pub serial: Option<(PathBuf, String, bool)>,
    /// The device directory for a `sysfs` link.
    pub sysfs: Option<PathBuf>,
    /// Whether a `command` link is held (it runs nothing the manifest and
    /// its safety table do not allow, and the host names no program for it).
    pub command: bool,
}

/// Matches the links `manifest` declares against the generic endpoint keys of
/// `endpoint`, fail closed: a declared `serial` or `serial_listen` link needs
/// `port`, a `sysfs` link needs `sysfs`, a `command` link needs a safety
/// table for commands, and a key with no declared link to use it is refused
/// (no device access nobody uses). A `none` link needs nothing. Opens
/// nothing.
///
/// # Errors
///
/// The reason for the first mismatch, in host-written words.
pub fn generic_plan(manifest: &Manifest, endpoint: &Endpoint) -> Result<GenericPlan, String> {
    use sawbones_driver_protocol::LinkKind;
    let (port, line, sysfs) = match endpoint {
        Endpoint::Generic { port, line, sysfs } => (port.as_ref(), line.as_ref(), sysfs.as_ref()),
        Endpoint::Driver => (None, None, None),
        _ => return Err("not a generic endpoint".to_owned()),
    };
    let has = |k: LinkKind| manifest.links.contains(&k);
    let listen = has(LinkKind::SerialListen);
    if has(LinkKind::Serial) {
        // Serial sending on this unit is gated by the owner's port marks and
        // the fingerprint, and a third-party family has no mark.
        return Err(
            "a third-party family may only listen on a serial port (serial_listen) until owner port marks cover it"
                .to_owned(),
        );
    }
    if let Some(name) = manifest.safety.as_deref() {
        if safety_table(name)?.is_some_and(|t| t.link == LinkKind::Serial) {
            return Err(format!(
                "a third-party family may not use the serial safety table {name}"
            ));
        }
    }
    let serial = if listen || has(LinkKind::Serial) {
        let Some(port) = port else {
            return Err(
                "the driver declares a serial link and the instrument has no 'port'".into(),
            );
        };
        let line = line.cloned().unwrap_or_else(|| "115200-8N1".to_owned());
        Some((port.clone(), line, listen))
    } else {
        if port.is_some() {
            return Err(
                "the instrument has a 'port' and the driver declares no serial link".into(),
            );
        }
        None
    };
    let sysfs = if has(LinkKind::Sysfs) {
        match sysfs {
            Some(dir)
                if dir
                    .to_str()
                    .is_some_and(|d| d.len() > 5 && d.starts_with("/sys/")) =>
            {
                Some(dir.clone())
            }
            Some(_) => return Err("the 'sysfs' directory must be under /sys/".into()),
            None => {
                return Err(
                    "the driver declares a sysfs link and the instrument has no 'sysfs'".into(),
                )
            }
        }
    } else {
        if sysfs.is_some() {
            return Err(
                "the instrument has a 'sysfs' and the driver declares no sysfs link".into(),
            );
        }
        None
    };
    let command = has(LinkKind::Command);
    if command {
        let is_command_table = match manifest.safety.as_deref() {
            Some(name) => safety_table(name)?.is_some_and(|t| t.link == LinkKind::Command),
            None => false,
        };
        if !is_command_table {
            return Err(
                "the driver declares a command link and its manifest names no command safety table"
                    .into(),
            );
        }
    }
    Ok(GenericPlan {
        serial,
        sysfs,
        command,
    })
}

/// The links of a third-party driver for `plan`, the serial one opened by
/// `open_serial` (path, settings, listen-only) and returned with the text
/// that names it as an endpoint.
///
/// # Errors
///
/// The refusal of the serial opener, or a line setting that does not parse.
pub fn generic_links(
    plan: &GenericPlan,
    open_serial: impl FnOnce(
        &Path,
        &SerialSettings,
        bool,
    ) -> Result<(HostLink, String), InstrumentError>,
) -> Result<(LinkSet, Option<String>), InstrumentError> {
    let mut links = LinkSet::new();
    let mut at = None;
    if let Some((path, line, listen)) = &plan.serial {
        let settings = SerialSettings::parse(line)
            .map_err(|_| InstrumentError::Unsupported("line settings"))?;
        let (link, endpoint) = open_serial(path, &settings, *listen)?;
        links = links.with(GENERIC_PORT_LINK, link);
        at = Some(endpoint);
    }
    if let Some(dir) = &plan.sysfs {
        links = links.with(GENERIC_SYSFS_LINK, HostLink::Sysfs(SysfsLink::new(dir)));
    }
    if plan.command {
        // No program is named: the link can run nothing until a later step
        // gives the configuration a way to name one.
        links = links.with(
            GENERIC_COMMAND_LINK,
            HostLink::Command(CommandLink::new(ProcessExec)),
        );
    }
    Ok((links, at))
}

/// A third-party family as a driver program, opened from its admitted
/// manifest's links and the generic endpoint keys of its configuration
/// ([`generic_plan`]). It gets no capability beyond the manifest's own, no
/// settings and no dial, and no mark: a serial link is a `serial_listen` one
/// or a `serial` one whose writes all pass the manifest's safety table (none
/// named: all denied).
///
/// # Errors
///
/// The driver is not admitted, the manifest and the configuration do not
/// match, the port cannot be opened, or the id is refused.
pub fn driver_generic(
    config: &InstrumentConfig,
    entry: &DriverEntry,
    clock: &Arc<dyn Clock>,
) -> Result<Driver, InstrumentError> {
    let to = admit_driver(entry).map_err(InstrumentError::Io)?;
    driver_generic_with(config, to, clock, |path, settings, listen| {
        if listen {
            let port = ListenPort::open(path, settings)?.with_label(&config.label);
            let at = port.endpoint().to_owned();
            Ok((HostLink::Listen(Box::new(port)), at))
        } else {
            let port = Port::open(path, settings)?.with_label(&config.label);
            let at = port.endpoint().to_owned();
            Ok((HostLink::Serial(Box::new(port)), at))
        }
    })
}

/// [`driver_generic`] with the admitted driver given and the serial opener
/// supplied, for the tests.
///
/// # Errors
///
/// As [`driver_generic`].
pub fn driver_generic_with(
    config: &InstrumentConfig,
    to: SwapTo,
    clock: &Arc<dyn Clock>,
    open_serial: impl FnOnce(
        &Path,
        &SerialSettings,
        bool,
    ) -> Result<(HostLink, String), InstrumentError>,
) -> Result<Driver, InstrumentError> {
    let plan = generic_plan(&to.driver.manifest, &config.endpoint)
        .map_err(|why| InstrumentError::Io(format!("driver not admitted: {why}")))?;
    let (links, at) = generic_links(&plan, open_serial)?;
    let kind = if plan.serial.is_some() {
        InstrumentKind::SerialSensor
    } else {
        InstrumentKind::SysfsSensor
    };
    let mut remote = RemoteConfig::new(config.id.clone(), kind, to.driver, to.spawn, links);
    remote.limits.startup_deadline = Duration::from_secs(15);
    remote.limits.request_deadline = Duration::from_secs(10);
    remote.write_check = to.write_check;
    remote.clock = Arc::clone(clock);
    // The label is the reading's endpoint, as for a sensor: a port path is
    // never put in a reading unless the serial link names it.
    remote.settings.insert(
        "endpoint".to_owned(),
        at.unwrap_or_else(|| config.label.as_str().to_owned()),
    );
    Ok(Driver::Facts(Box::new(NoSettings(RemoteInstrument::new(
        remote,
    )?))))
}

/// The meter's in-process reader over `link`, with the operator's
/// temperature unit. Built only with the `in-process-meter` feature (the
/// simulated world and the tests); the Pi build runs the meter as a driver.
///
/// # Errors
///
/// The reader's refusal of the id.
#[cfg(feature = "in-process-meter")]
pub fn meter<L: Link + 'static>(
    config: &InstrumentConfig,
    endpoint: &str,
    link: L,
    clock: &Arc<dyn Clock>,
) -> Result<Driver, InstrumentError> {
    let settings = Settings {
        temp_unit: config
            .temp_unit
            .map(|TempUnit::Celsius| sawbones_xdm1241::TempUnit::Celsius),
        ..Settings::default()
    };
    Ok(Driver::Facts(Box::new(
        Xdm1241::new(config.id.clone(), endpoint, link, Arc::clone(clock))?.with_settings(settings),
    )))
}

/// The radar as a driver program: the daemon holds the read-only serial port
/// and passes the bytes it reads; the program is admitted by hash, started by
/// the spawner as its own user, and asked to stream (`subscribe`) the
/// channels its manifest declares at about the instrument's poll rate. It has
/// no safety table and so no writes, and the link it gets is a `serial_listen`
/// one, which has no write at all.
///
/// # Errors
///
/// The driver is not admitted (a file is missing or does not hash to the
/// signed value), or the id is refused.
pub fn driver_radar<L: ListenLink + Send + 'static>(
    config: &InstrumentConfig,
    entry: &DriverEntry,
    endpoint: &str,
    link: L,
    clock: &Arc<dyn Clock>,
) -> Result<Driver, InstrumentError> {
    let to = admit_driver(entry).map_err(InstrumentError::Io)?;
    let channels: Vec<sawbones_reading::Ident> = to
        .driver
        .manifest
        .channels
        .iter()
        .filter_map(|c| sawbones_reading::Ident::new(&c.name).ok())
        .collect();
    let mut remote = RemoteConfig::new(
        config.id.clone(),
        InstrumentKind::SerialSensor,
        to.driver,
        to.spawn,
        LinkSet::new().with(RADAR_LINK, HostLink::Listen(Box::new(link))),
    );
    remote.limits.startup_deadline = Duration::from_secs(15);
    remote.limits.request_deadline = Duration::from_secs(10);
    remote.write_check = to.write_check;
    remote.clock = Arc::clone(clock);
    remote
        .settings
        .insert("endpoint".to_owned(), endpoint.to_owned());
    // About one set of observations per poll: a faster stream would only be
    // collapsed to the newest of each channel.
    let max_rate_hz = u32::try_from((1_000 / config.poll_ms.max(1)).clamp(1, 20)).unwrap_or(1);
    remote.subscribe = Some(SubscribeSpec {
        channels,
        max_rate_hz,
    });
    Ok(Driver::Facts(Box::new(NoSettings(RemoteInstrument::new(
        remote,
    )?))))
}

/// The radar's in-process reader over a receive-only `link`. Built only with
/// the `in-process-radar` feature (the simulated world and the tests); the Pi
/// build runs the radar as a driver.
///
/// # Errors
///
/// The reader's refusal of the id.
#[cfg(feature = "in-process-radar")]
pub fn radar<L: ListenLink + 'static>(
    config: &InstrumentConfig,
    endpoint: &str,
    link: L,
    clock: &Arc<dyn Clock>,
) -> Result<Driver, InstrumentError> {
    Ok(Driver::Facts(Box::new(Ld2410::new(
        config.id.clone(),
        endpoint,
        link,
        Arc::clone(clock),
    )?)))
}

/// The name of the brain's `sysfs` link at `/sys`.
pub const BRAIN_SYS_LINK: &str = "sys";
/// The name of the brain's `sysfs` link at `/proc`.
pub const BRAIN_PROC_LINK: &str = "proc";
/// The name of the network check's `sysfs` link at the interface's directory.
pub const NET_SYSFS_LINK: &str = "net";
/// The name of the network check's `command` link.
pub const NET_COMMAND_LINK: &str = "ethtool";
/// Where `ethtool` is on the Pi.
pub const ETHTOOL_PATH: &str = "/usr/sbin/ethtool";

/// The unit's health as a driver program: the daemon holds two `sysfs` links,
/// one at the configured `sys_root` and one at `proc_root`, each reading the
/// relative paths the manifest lists, beneath the root only. The driver is
/// given nothing else and writes nothing.
///
/// # Errors
///
/// The driver is not admitted, or the id is refused.
pub fn driver_brain(
    config: &InstrumentConfig,
    entry: &DriverEntry,
    sys: &Path,
    proc: &Path,
) -> Result<Driver, InstrumentError> {
    let to = admit_driver(entry).map_err(InstrumentError::Io)?;
    let mut remote = RemoteConfig::new(
        config.id.clone(),
        InstrumentKind::BrainHealth,
        to.driver,
        to.spawn,
        LinkSet::new()
            .with(BRAIN_SYS_LINK, HostLink::Sysfs(SysfsLink::tree(sys)))
            .with(BRAIN_PROC_LINK, HostLink::Sysfs(SysfsLink::tree(proc))),
    );
    remote.write_check = to.write_check;
    remote
        .settings
        .insert("endpoint".to_owned(), config.label.as_str().to_owned());
    Ok(Driver::Facts(Box::new(NoSettings(RemoteInstrument::new(
        remote,
    )?))))
}

/// The passive network check as a driver program: the daemon holds a `sysfs`
/// link at the one interface's directory under `net_root`, and a `command`
/// link whose one program is `ethtool` and whose one fixed value is the
/// interface, and runs only the statistics read the driver asks for, through
/// the passive-network safety table (`-S` and one name, nothing else). It
/// sends no frame and drops no link.
///
/// # Errors
///
/// The driver is not admitted, or the id is refused.
pub fn driver_netcheck(
    config: &InstrumentConfig,
    entry: &DriverEntry,
    interface: &Interface,
    net_root: &Path,
) -> Result<Driver, InstrumentError> {
    driver_netcheck_with(
        config,
        entry,
        interface,
        net_root,
        ProcessExec,
        ETHTOOL_PATH,
    )
}

/// [`driver_netcheck`] with the runner and the path of `ethtool` given, for
/// the tests and the simulated world, which run no real program.
///
/// # Errors
///
/// As [`driver_netcheck`].
pub fn driver_netcheck_with(
    config: &InstrumentConfig,
    entry: &DriverEntry,
    interface: &Interface,
    net_root: &Path,
    exec: impl sawbones_driver_host::CommandExec + 'static,
    ethtool: &str,
) -> Result<Driver, InstrumentError> {
    let to = admit_driver(entry).map_err(InstrumentError::Io)?;
    let command = CommandLink::new(exec)
        .program("ethtool", ethtool)
        .fixed("interface", interface.as_str());
    let mut remote = RemoteConfig::new(
        config.id.clone(),
        InstrumentKind::NetworkCheck,
        to.driver,
        to.spawn,
        LinkSet::new()
            .with(
                NET_SYSFS_LINK,
                HostLink::Sysfs(SysfsLink::new(net_root.join(interface.as_str()))),
            )
            .with(NET_COMMAND_LINK, HostLink::Command(command)),
    );
    remote.write_check = to.write_check;
    remote
        .settings
        .insert("endpoint".to_owned(), config.label.as_str().to_owned());
    remote
        .settings
        .insert("interface".to_owned(), interface.as_str().to_owned());
    Ok(Driver::Facts(Box::new(NoSettings(RemoteInstrument::new(
        remote,
    )?))))
}

/// The iron as a driver program: the daemon holds the `command` link, whose
/// one program is `busctl` and whose one fixed value is the iron's D-Bus
/// object path (built here from the configured address, so the driver can
/// reach no other device), and runs the three calls the driver asks for
/// through the BlueZ safety table. The program is admitted by hash and started
/// by the spawner as its own user. It only reads: the table refuses every
/// write, set, pairing and scan.
///
/// The driver is given the address as an operator setting, because it has to
/// find the iron in BlueZ's object list; it is never put in its identity,
/// provenance or an error.
///
/// # Errors
///
/// The driver is not admitted (a file is missing or does not hash to the
/// signed value), or the id is refused.
pub fn driver_iron(
    config: &InstrumentConfig,
    entry: &DriverEntry,
    adapter: &AdapterName,
    address: &BluetoothAddress,
) -> Result<Driver, InstrumentError> {
    driver_iron_with(config, entry, adapter, address, ProcessExec, BUSCTL_PATH)
}

/// [`driver_iron`] with the runner and the path of `busctl` given, for the
/// tests and the simulated world, which run no real program.
///
/// # Errors
///
/// As [`driver_iron`].
pub fn driver_iron_with(
    config: &InstrumentConfig,
    entry: &DriverEntry,
    adapter: &AdapterName,
    address: &BluetoothAddress,
    exec: impl sawbones_driver_host::CommandExec + 'static,
    busctl: &str,
) -> Result<Driver, InstrumentError> {
    let to = admit_driver(entry).map_err(InstrumentError::Io)?;
    let link = CommandLink::new(exec)
        .program("busctl", busctl)
        .fixed("device", adapter.device_path(address));
    let mut remote = RemoteConfig::new(
        config.id.clone(),
        InstrumentKind::IronTelemetry,
        to.driver,
        to.spawn,
        LinkSet::new().with(IRON_LINK, HostLink::Command(link)),
    );
    // The first read connects to the iron, which can take most of a minute.
    remote.limits.startup_deadline = Duration::from_secs(90);
    remote.limits.request_deadline = Duration::from_secs(90);
    remote.write_check = to.write_check;
    remote
        .settings
        .insert("endpoint".to_owned(), config.label.as_str().to_owned());
    remote
        .settings
        .insert("address".to_owned(), address.to_string());
    remote
        .settings
        .insert("adapter".to_owned(), adapter.as_str().to_owned());
    Ok(Driver::Facts(Box::new(NoSettings(RemoteInstrument::new(
        remote,
    )?))))
}

/// The settings of a tap entry, or `None` for any other endpoint.
fn tap_settings(endpoint: &Endpoint) -> Result<TapSettings, InstrumentError> {
    match endpoint {
        Endpoint::Tap {
            line,
            max_seconds,
            max_bytes,
            ..
        } => Ok(TapSettings {
            line: line
                .parse::<LineSettings>()
                .map_err(|_| InstrumentError::Unsupported("line settings"))?,
            max_duration: std::time::Duration::from_secs(*max_seconds),
            max_bytes: *max_bytes,
        }),
        _ => Err(InstrumentError::Unsupported("not a tap endpoint")),
    }
}

/// A listen-only tap as a driver program: the daemon holds the read-only
/// serial port, records what it reads to the capture file `out` with its own
/// bounded writer (the byte and time caps and the capture state are the
/// daemon's), and passes the same bytes to the driver, which counts frames.
/// The program is admitted by hash and started by the spawner as its own user;
/// it has no file access, no safety table (so no writes) and a link with no
/// write at all. It serves counters only; see [`crate::taps`].
///
/// # Errors
///
/// The driver is not admitted (a file is missing or does not hash to the
/// signed value), the id or the endpoint is refused, or the capture header
/// cannot be written.
pub fn driver_tap<L: ListenLink + Send + 'static, W: std::io::Write + Send + 'static>(
    config: &InstrumentConfig,
    entry: &DriverEntry,
    endpoint: &str,
    link: L,
    out: W,
    clock: &Arc<dyn Clock>,
) -> Result<Driver, InstrumentError> {
    let settings = tap_settings(&config.endpoint)?;
    let to = admit_driver(entry).map_err(InstrumentError::Io)?;
    let (capturing, capture) = TapCapture::new(&config.label, &settings, link, out, clock)?;
    let mut remote = RemoteConfig::new(
        config.id.clone(),
        InstrumentKind::SerialTap,
        to.driver,
        to.spawn,
        LinkSet::new().with(TAP_LINK, HostLink::Listen(Box::new(capturing))),
    );
    remote.limits.startup_deadline = Duration::from_secs(15);
    remote.limits.request_deadline = Duration::from_secs(10);
    remote.write_check = to.write_check;
    remote.clock = Arc::clone(clock);
    remote
        .settings
        .insert("endpoint".to_owned(), endpoint.to_owned());
    let remote = RemoteInstrument::new(remote)?;
    Ok(Driver::Facts(Box::new(DriverTap::new(
        remote, capture, endpoint, clock,
    ))))
}

/// A listen-only tap's in-process reader over a receive-only `link`,
/// recording to `out`. It serves counters only; see [`crate::taps`]. Built
/// only with the `in-process-taps` feature (the simulated world and the
/// tests); the Pi build runs taps as a driver program.
///
/// # Errors
///
/// The reader's refusal of the id, a refused endpoint, or a capture
/// header that cannot be written.
#[cfg(feature = "in-process-taps")]
pub fn serial_tap<L: ListenLink + 'static, W: std::io::Write + 'static>(
    config: &InstrumentConfig,
    endpoint: &str,
    link: L,
    out: W,
    clock: &Arc<dyn Clock>,
) -> Result<Driver, InstrumentError> {
    let settings = tap_settings(&config.endpoint)?;
    Ok(Driver::Facts(Box::new(crate::taps::HostTap::new(
        config.id.clone(),
        &config.label,
        endpoint,
        &settings,
        link,
        out,
        clock,
    )?)))
}

/// A runner that runs `ethtool -S <interface>` and nothing else. Whatever
/// is behind it, an acting command (a cable test, `iperf3`, a Wi-Fi scan,
/// any other `ethtool` call) is refused before it reaches `inner`.
#[cfg(feature = "in-process-netcheck")]
#[derive(Debug)]
pub struct PassiveOnly<R: CommandRunner> {
    inner: R,
    interface: Interface,
}

#[cfg(feature = "in-process-netcheck")]
impl<R: CommandRunner> PassiveOnly<R> {
    /// `inner`, restricted to the statistics read on `interface`.
    pub fn new(inner: R, interface: Interface) -> Self {
        PassiveOnly { inner, interface }
    }

    /// The runner behind the restriction, for tests.
    pub fn inner(&self) -> &R {
        &self.inner
    }
}

#[cfg(feature = "in-process-netcheck")]
impl<R: CommandRunner> CommandRunner for PassiveOnly<R> {
    fn run(&mut self, command: &CommandLine, limits: &RunLimits) -> Result<RunOutput, RunError> {
        let passive = command.program() == Program::Ethtool
            && command.args() == ["-S", self.interface.as_str()];
        if !passive {
            return Err(RunError::NotAllowed(command.program().name()));
        }
        self.inner.run(command, limits)
    }
}

/// The channel names a network check may serve: the two link readings and
/// the standard kernel network counters, as compiled constants. Anything
/// else `ethtool -S` prints is the driver's own text and is dropped (and
/// counted), so no driver-chosen name becomes a channel, a source id or an
/// outbox key.
pub const NET_CHANNELS: [&str; 24] = [
    "link_speed",
    "carrier",
    "rx_packets",
    "tx_packets",
    "rx_bytes",
    "tx_bytes",
    "rx_errors",
    "tx_errors",
    "rx_dropped",
    "tx_dropped",
    "multicast",
    "collisions",
    "rx_length_errors",
    "rx_over_errors",
    "rx_crc_errors",
    "rx_frame_errors",
    "rx_fifo_errors",
    "rx_missed_errors",
    "tx_aborted_errors",
    "tx_carrier_errors",
    "tx_fifo_errors",
    "tx_heartbeat_errors",
    "tx_window_errors",
    "rx_long_length_errors",
];

/// The channel that counts what was dropped.
pub const NET_DROPPED_CHANNEL: &str = "counters_dropped";

/// The passive network checks on `interface`, read under `net_root`, with
/// commands run by `runner`. Only the [`Instrument`]
/// side of the check is handed to the host, so the acting methods
/// (`cable_test`, `iperf`, an active `wifi_survey`) cannot be called, and
/// `runner` is wrapped in [`PassiveOnly`] besides.
///
/// # Errors
///
/// The reader's refusal of the id.
#[cfg(feature = "in-process-netcheck")]
pub fn netcheck<R: CommandRunner + 'static>(
    config: &InstrumentConfig,
    interface: &Interface,
    net_root: &Path,
    runner: R,
    clock: &Arc<dyn Clock>,
) -> Result<Driver, InstrumentError> {
    let check = NetCheck::new(
        config.id.clone(),
        config.label.as_str(),
        interface.clone(),
        PassiveOnly::new(runner, interface.clone()),
        Arc::clone(clock),
    )?
    .with_net_root(net_root);
    Ok(Driver::Plain(Box::new(MintedNames::new(check))))
}

/// The Pinecil's in-process reader over a Bluetooth `gatt` source. The endpoint
/// is the label; the address, if any, lives only inside `gatt`. Built only
/// with the `in-process-iron` feature (the simulated world and the tests); the
/// Pi build runs the iron as a driver.
///
/// # Errors
///
/// The reader's refusal of the id or the label.
#[cfg(feature = "in-process-iron")]
pub fn iron<G: GattSource + 'static>(
    config: &InstrumentConfig,
    gatt: G,
    clock: &Arc<dyn Clock>,
) -> Result<Driver, InstrumentError> {
    Ok(Driver::Facts(Box::new(InProcessIron {
        iron: Pinecil::new(
            config.id.clone(),
            config.label.as_str(),
            gatt,
            Arc::clone(clock),
        )?,
        caps: [crate::host::joint_capability()],
    })))
}

/// A sysfs or brain reader for `config`, its directory found afresh.
///
/// A sensor whose entry names a driver is a driver program ([`driver_sensor`]).
/// One that does not is built in process, which only the simulated world and
/// the tests can do (feature `in-process-sensors`); the Pi build refuses it
/// and says to add the `driver_*` keys. The brain follows the same rule
/// (feature `in-process-brain`).
///
/// # Errors
///
/// [`InstrumentError::Absent`] when discovery finds nothing, and the
/// reader's refusal of the id.
pub fn sysfs_reader(
    config: &InstrumentConfig,
    clock: &Arc<dyn Clock>,
) -> Result<Driver, InstrumentError> {
    if config.kind == Kind::Brain {
        let Endpoint::Roots { sys, proc } = &config.endpoint else {
            return Err(InstrumentError::Unsupported("not a roots endpoint"));
        };
        if let Some(entry) = &config.driver {
            return driver_brain(config, entry, sys, proc);
        }
        #[cfg(feature = "in-process-brain")]
        {
            return Ok(Driver::Plain(Box::new(BrainHealth::new(
                config.id.clone(),
                config.label.as_str(),
                BrainRoots::new(sys, proc),
                Arc::clone(clock),
            )?)));
        }
        #[cfg(not(feature = "in-process-brain"))]
        {
            let _ = clock;
            return Err(InstrumentError::Unsupported(
                "the brain runs as a driver: add the driver_* keys to the instrument",
            ));
        }
    }
    let discover_as = match config.kind {
        Kind::Km003c => HWMON_NAME_POWERZ,
        Kind::Sht45 => HWMON_NAME_SHT4X,
        Kind::Ds18b20 | Kind::Dht22 | Kind::Accel => "",
        Kind::Xdm1241 | Kind::Ld2410 | Kind::Pinecil | Kind::SerialTap | Kind::Netcheck => {
            return Err(InstrumentError::Unsupported("not a sysfs kind"))
        }
        Kind::Brain => return Err(InstrumentError::Unsupported("not a sensor kind")),
        // A third-party family has no built-in reader and no generic opener
        // yet (#534 step 9b.6): refused, never guessed at.
        Kind::Other => {
            return Err(InstrumentError::Unsupported(
                "a third-party family has no opener in this host yet",
            ))
        }
    };
    let dir = sysfs_dir(&config.endpoint, discover_as)?;
    if let Some(entry) = &config.driver {
        return driver_sensor(config, entry, &dir);
    }
    in_process_sensor(config, dir, clock)
}

/// The in-process reader of a sensor (see [`sysfs_reader`]).
#[cfg(feature = "in-process-sensors")]
fn in_process_sensor(
    config: &InstrumentConfig,
    dir: SysfsDir,
    clock: &Arc<dyn Clock>,
) -> Result<Driver, InstrumentError> {
    let id: sawbones_reading::Ident = config.id.clone();
    let label = config.label.as_str();
    let clock = Arc::clone(clock);
    Ok(Driver::Plain(match config.kind {
        Kind::Km003c => Box::new(Km003c::new(id, label, dir, clock)?),
        Kind::Sht45 => Box::new(Sht45::new(id, label, dir, clock)?),
        Kind::Ds18b20 => Box::new(Ds18b20::new(id, label, dir, clock)?),
        Kind::Dht22 => Box::new(Dht22::new(id, label, dir, clock)?),
        Kind::Accel => Box::new(KionixAccel::new(id, label, dir, clock)?),
        _ => return Err(InstrumentError::Unsupported("not a sensor kind")),
    }))
}

#[cfg(not(feature = "in-process-sensors"))]
fn in_process_sensor(
    _config: &InstrumentConfig,
    _dir: SysfsDir,
    _clock: &Arc<dyn Clock>,
) -> Result<Driver, InstrumentError> {
    Err(InstrumentError::Unsupported(
        "the sensor runs as a driver: add the driver_* keys to the instrument",
    ))
}

/// Builds the reader for one instrument on real hardware. Every call opens
/// afresh, so a replugged port or a renumbered directory is found again.
fn open(
    config: &InstrumentConfig,
    clock: &Arc<dyn Clock>,
    state: &mut TapState,
) -> Result<Driver, InstrumentError> {
    match (config.kind, &config.endpoint) {
        (Kind::SerialTap, Endpoint::Tap { port, .. }) => {
            let dir = state.dir.as_deref().ok_or(InstrumentError::Unsupported(
                "a serial tap needs --state-dir for its capture files",
            ))?;
            let line = SerialSettings::parse(&settings_text(&config.endpoint))
                .map_err(|_| InstrumentError::Unsupported("line settings"))?;
            // Every check that can refuse comes first: a refused tap never
            // opens the port. Then the port, then the file: no capture file
            // for a port that is absent.
            let capture_dir = taps::prepare_capture_dir(dir, state.files)?;
            let listen = ListenPort::open(port, &line)?.with_label(&config.label);
            let at = listen.endpoint().to_owned();
            let (file, _path) = taps::create_capture_file_in(&capture_dir, &config.id)?;
            state.files += 1;
            if let Some(entry) = &config.driver {
                return driver_tap(config, entry, &at, listen, file, clock);
            }
            #[cfg(feature = "in-process-taps")]
            {
                serial_tap(config, &at, listen, file, clock)
            }
            #[cfg(not(feature = "in-process-taps"))]
            {
                Err(InstrumentError::Unsupported(
                    "the tap runs as a driver: add the driver_* keys to the instrument",
                ))
            }
        }
        (
            Kind::Netcheck,
            Endpoint::Net {
                interface,
                net_root,
            },
        ) => {
            if let Some(entry) = &config.driver {
                return driver_netcheck(config, entry, interface, net_root);
            }
            #[cfg(feature = "in-process-netcheck")]
            {
                netcheck(
                    config,
                    interface,
                    net_root,
                    // Only ethtool is even allowed a path: iperf3 and iw cannot be
                    // started by this runner.
                    NetRunner::new()
                        .allow(Program::Ethtool, "/usr/sbin/ethtool")
                        .unwrap_or_default(),
                    clock,
                )
            }
            #[cfg(not(feature = "in-process-netcheck"))]
            {
                Err(InstrumentError::Unsupported(
                    "the network check runs as a driver: add the driver_* keys to the instrument",
                ))
            }
        }
        (Kind::Xdm1241, endpoint) => {
            let (path, settings) = serial(endpoint)?;
            let port = Port::open(&path, &settings)?.with_label(&config.label);
            let at = port.endpoint().to_owned();
            if let Some(entry) = &config.driver {
                return driver_meter(config, entry, &at, port, clock);
            }
            #[cfg(feature = "in-process-meter")]
            {
                meter(config, &at, port, clock)
            }
            #[cfg(not(feature = "in-process-meter"))]
            {
                Err(InstrumentError::Unsupported(
                    "the meter runs as a driver: add the driver_* keys to the instrument",
                ))
            }
        }
        (Kind::Ld2410, endpoint) => {
            let (path, settings) = serial(endpoint)?;
            let port = ListenPort::open(&path, &settings)?.with_label(&config.label);
            let at = port.endpoint().to_owned();
            if let Some(entry) = &config.driver {
                return driver_radar(config, entry, &at, port, clock);
            }
            #[cfg(feature = "in-process-radar")]
            {
                radar(config, &at, port, clock)
            }
            #[cfg(not(feature = "in-process-radar"))]
            {
                Err(InstrumentError::Unsupported(
                    "the radar runs as a driver: add the driver_* keys to the instrument",
                ))
            }
        }
        (Kind::Pinecil, Endpoint::Bluetooth { adapter, address }) => {
            if let Some(entry) = &config.driver {
                return driver_iron(config, entry, adapter, address);
            }
            #[cfg(feature = "in-process-iron")]
            {
                iron(
                    config,
                    BusctlGatt::new(ProcessRunner::debian(), adapter.clone(), *address),
                    clock,
                )
            }
            #[cfg(not(feature = "in-process-iron"))]
            {
                Err(InstrumentError::Unsupported(
                    "the iron runs as a driver: add the driver_* keys to the instrument",
                ))
            }
        }
        (Kind::Pinecil, _) => Err(InstrumentError::Unsupported("not a Bluetooth endpoint")),
        (Kind::Other, _) => {
            let entry = config.driver.as_ref().ok_or(InstrumentError::Unsupported(
                "the instrument names no driver",
            ))?;
            driver_generic(config, entry, clock)
        }
        _ => sysfs_reader(config, clock),
    }
}

/// What a tap's opener keeps between opens.
#[derive(Debug, Default)]
struct TapState {
    dir: Option<PathBuf>,
    files: u32,
}

fn settings_text(endpoint: &Endpoint) -> String {
    match endpoint {
        Endpoint::Tap { line, .. } | Endpoint::Serial { line, .. } => line.clone(),
        _ => String::new(),
    }
}

/// The opener for one instrument on real hardware, with no state
/// directory: a serial tap cannot open without one.
#[must_use]
pub fn real_opener(config: &InstrumentConfig, clock: Arc<dyn Clock>) -> Opener {
    real_opener_in(config, clock, None)
}

/// The opener for one instrument on real hardware. `state_dir` is where a
/// serial tap writes its capture files (`captures/`).
#[must_use]
pub fn real_opener_in(
    config: &InstrumentConfig,
    clock: Arc<dyn Clock>,
    state_dir: Option<PathBuf>,
) -> Opener {
    let config = config.clone();
    let mut state = TapState {
        dir: state_dir,
        files: 0,
    };
    Box::new(move || open(&config, &clock, &mut state))
}

#[cfg(test)]
mod tests {
    use super::*;
    use sawbones_instrument::ManualClock;
    use sawbones_reading::UtcNanos;

    fn scratch(tag: &str) -> PathBuf {
        let dir = std::env::temp_dir().join(format!(
            "sawbones-mvp-host-readers-{tag}-{}",
            std::process::id()
        ));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        dir
    }

    fn manifest_with(safety: Option<&str>, links: &str) -> Manifest {
        const OWON: &str = include_str!("../../saw-driver-owon-xdm/manifest.json");
        let mut text = OWON.to_owned();
        text = text.replace("\"safety\": \"scpi_meter\",", "");
        let links_at = text.find("\"links\": [").unwrap();
        let end = links_at + text[links_at..].find(']').unwrap() + 1;
        text.replace_range(links_at..end, &format!("\"links\": {links}"));
        if let Some(name) = safety {
            text = text.replacen(
                "\"links\"",
                &format!("\"safety\": \"{name}\", \"links\""),
                1,
            );
        }
        Manifest::parse(text.as_bytes()).unwrap()
    }

    fn denies_everything(check: &dyn WriteCheck) -> bool {
        check
            .check(&sawbones_driver_host::WriteRequest {
                family: "owon.xdm",
                frame: "f",
                bytes: b"*IDN?\n",
                claimed_effect: sawbones_instrument::ConfigEffect::InstrumentOnly,
            })
            .is_err()
    }

    #[test]
    fn regression_534_safety_table_absent_or_unknown_name_denies_all_writes_at_admission() {
        for safety in [None, Some("no_such_table"), Some("scpi_meter_v2")] {
            let m = manifest_with(safety, "[\"serial\"]");
            let check = write_check_for(&m).unwrap();
            assert!(denies_everything(check.as_ref()), "{safety:?}");
            assert!(check.dial_table().is_none());
        }
        // The named table, on its link, does allow the meter's own query.
        let m = manifest_with(Some("scpi_meter"), "[\"serial\"]");
        assert!(!denies_everything(write_check_for(&m).unwrap().as_ref()));
    }

    #[test]
    fn regression_534_safety_table_on_the_wrong_link_kind_is_refused() {
        // The SCPI table is for a serial link; a manifest that names it and
        // declares only a command link (or none) is not admitted.
        for links in ["[\"command\"]", "[\"sysfs\"]", "[\"none\"]"] {
            let m = manifest_with(Some("scpi_meter"), links);
            assert!(write_check_for(&m).is_err(), "{links}");
        }
        // The command tables on a serial link.
        for name in ["bluez_gatt", "passive_net"] {
            let m = manifest_with(Some(name), "[\"serial\"]");
            assert!(write_check_for(&m).is_err(), "{name}");
        }
    }

    fn clock() -> Arc<dyn Clock> {
        Arc::new(ManualClock::new(UtcNanos::from_unix_nanos(0)))
    }

    #[cfg(feature = "in-process-sensors")]
    #[test]
    fn the_names_the_host_relies_on_match_the_readers() {
        assert_eq!(CHANNEL_VBUS, sawbones_powerz::Channel::Vbus.name());
        assert_eq!(CHANNEL_IBUS, sawbones_powerz::Channel::Ibus.name());
        assert_eq!(sawbones_powerz::Channel::Vbus.unit_symbol(), UNIT_VOLT);
        assert_eq!(sawbones_powerz::Channel::Ibus.unit_symbol(), UNIT_AMP);
        assert_eq!(HWMON_NAME_POWERZ, sawbones_powerz::HWMON_NAME);
        assert_eq!(HWMON_NAME_SHT4X, sawbones_sysfs_sensors::SHT4X_DRIVER_NAME);
    }

    #[test]
    fn discovery_needs_exactly_one_match() {
        let root = scratch("discover");
        assert!(matches!(
            discover_one(&root, "powerz"),
            Err(InstrumentError::Absent(_))
        ));
        for n in ["hwmon0", "hwmon1"] {
            std::fs::create_dir_all(root.join(n)).unwrap();
        }
        std::fs::write(root.join("hwmon0/name"), "powerz\n").unwrap();
        std::fs::write(root.join("hwmon1/name"), "cpu_thermal\n").unwrap();
        assert_eq!(
            discover_one(&root, "powerz").unwrap().path(),
            root.join("hwmon0")
        );
        std::fs::write(root.join("hwmon1/name"), "powerz\n").unwrap();
        assert!(matches!(
            discover_one(&root, "powerz"),
            Err(InstrumentError::Unsupported(_))
        ));
        std::fs::remove_dir_all(root).unwrap();
    }

    /// #534 step 4: a sensor that names a driver is a driver program, not the
    /// in-process reader, whatever the build has: its opener admits the
    /// driver (here a file that is not there) and never reads the directory.
    #[test]
    fn a_sensor_with_driver_keys_is_built_as_a_driver_program() {
        let h = "a".repeat(64);
        for (kind, dir) in [
            ("km003c", "sysfs"),
            ("sht45", "sysfs"),
            ("ds18b20", "sysfs"),
            ("dht22", "sysfs"),
            ("accel", "sysfs"),
        ] {
            let text = format!(
                "[[instrument]]\nid = \"s\"\nkind = \"{kind}\"\n{dir} = \"/nonexistent/sawbones-test-dir\"\n\
                 driver = \"sysfs.sensors\"\ndriver_version = \"0.1.0\"\ndriver_exe = \"/nonexistent/exe\"\n\
                 driver_exe_sha256 = \"{h}\"\ndriver_manifest = \"/nonexistent/manifest.json\"\ndriver_manifest_sha256 = \"{h}\""
            );
            let config = crate::config::parse(&text).unwrap();
            let c = &config.instruments[0];
            let mut opener = real_opener(c, clock());
            match opener() {
                Err(InstrumentError::Io(why)) => {
                    assert!(why.contains("driver not admitted"), "{kind}: {why}");
                }
                other => panic!("{kind}: {:?}", other.map(|_| ())),
            }
        }
    }

    /// With no driver keys the same entry opens the in-process reader on the
    /// directory (the simulated world and the tests), and a missing directory
    /// is absent, as before.
    #[cfg(feature = "in-process-sensors")]
    #[test]
    fn a_sensor_without_driver_keys_is_the_in_process_reader() {
        let config = crate::config::parse(
            "[[instrument]]\nid = \"s\"\nkind = \"sht45\"\nsysfs = \"/nonexistent/sawbones-test-dir\"",
        )
        .unwrap();
        let mut opener = real_opener(&config.instruments[0], clock());
        assert!(matches!(
            opener().map(|d| matches!(d, Driver::Plain(_))),
            Ok(true)
        ));
    }

    /// #534 step 5: a radar entry that names a driver is admitted before the
    /// link is touched, and what is built is a driver program, whatever the
    /// build has.
    #[test]
    fn a_radar_with_driver_keys_is_admitted_before_anything_is_read() {
        let h = "a".repeat(64);
        let text = format!(
            "[[instrument]]\nid = \"r\"\nkind = \"ld2410\"\nport = \"/dev/x\"\nmark_set = \"2026-12-08\"\n\
             driver = \"ld2410.radar\"\ndriver_version = \"0.1.0\"\ndriver_exe = \"/nonexistent/exe\"\n\
             driver_exe_sha256 = \"{h}\"\ndriver_manifest = \"/nonexistent/manifest.json\"\ndriver_manifest_sha256 = \"{h}\""
        );
        let config = crate::config::parse(&text).unwrap();
        let c = &config.instruments[0];
        let entry = c.driver.as_ref().unwrap();
        let link = sawbones_instrument::ScriptedLink::new([]);
        match driver_radar(c, entry, "radar", link, &clock()) {
            Err(InstrumentError::Io(why)) => assert!(why.contains("driver not admitted"), "{why}"),
            other => panic!("{:?}", other.map(|_| ())),
        }
    }

    #[test]
    fn a_missing_serial_port_is_absent_not_a_panic() {
        let config = crate::config::parse(
            "[[instrument]]\nid = \"meter\"\nkind = \"xdm1241\"\nport = \"/nonexistent/sawbones-test-port\"\nmark_set = \"2026-12-01\"\n\
             [[instrument]]\nid = \"radar\"\nkind = \"ld2410\"\nport = \"/nonexistent/sawbones-test-port-2\"\nmark_set = \"2026-12-01\"",
        )
        .unwrap();
        for c in &config.instruments {
            let mut opener = real_opener(c, clock());
            assert!(matches!(opener(), Err(InstrumentError::Absent(_))));
        }
    }

    #[test]
    fn a_regular_file_is_never_opened_as_a_port() {
        let root = scratch("notaport");
        let file = root.join("ttyFAKE");
        std::fs::write(&file, b"").unwrap();
        let text = format!(
            "[[instrument]]\nid = \"meter\"\nkind = \"xdm1241\"\nport = \"{}\"\nmark_set = \"2026-12-01\"",
            file.display()
        );
        let config = crate::config::parse(&text).unwrap();
        let mut opener = real_opener(&config.instruments[0], clock());
        let err = opener().unwrap_err();
        assert!(matches!(err, InstrumentError::Io(_)), "{err:?}");
        std::fs::remove_dir_all(root).unwrap();
    }

    #[test]
    fn readers_are_built_without_reading_and_discovery_failures_are_absent() {
        let root = scratch("sysfs");
        let text = format!(
            "[[instrument]]\nid = \"p\"\nkind = \"km003c\"\ndiscover = \"{0}\"\n\
             [[instrument]]\nid = \"s\"\nkind = \"sht45\"\nsysfs = \"{0}/x\"\n\
             [[instrument]]\nid = \"d\"\nkind = \"ds18b20\"\nsysfs = \"{0}/y\"\n\
             [[instrument]]\nid = \"h\"\nkind = \"dht22\"\nsysfs = \"{0}/z\"\n\
             [[instrument]]\nid = \"a\"\nkind = \"accel\"\nsysfs = \"{0}/w\"\n\
             [[instrument]]\nid = \"b\"\nkind = \"brain\"\nsys_root = \"{0}\"\nproc_root = \"{0}\"\n\
             [[instrument]]\nid = \"iron\"\nkind = \"pinecil\"\naddress = \"00:11:22:33:44:55\"",
            root.display()
        );
        let config = crate::config::parse(&text).unwrap();
        let mut openers: Vec<Opener> = config
            .instruments
            .iter()
            .map(|c| real_opener(c, clock()))
            .collect();
        assert!(matches!(openers[0](), Err(InstrumentError::Absent(_))));
        for o in &mut openers[1..] {
            assert!(o().is_ok(), "a reader is built before anything is read");
        }
        std::fs::remove_dir_all(root).unwrap();
    }
}
