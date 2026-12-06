//! The Pinecil V2 driver (#534, step 7) under the daemon's supervisor: the
//! real driver code in its own process behind `saw-driver-launch`, both
//! sandbox stages, and the real `command` link broker with a scripted
//! `busctl` behind it (no process is ever started, no Bluetooth is touched).
//! These are the iron's behaviour tests through the driver, the regression
//! tests for what the daemon's table refuses, and the soldering-joint watch
//! running on the driver's observations in the daemon's host loop. Every
//! byte, address and object path here is synthetic.
#![cfg(target_os = "linux")]

use std::path::PathBuf;
use std::sync::Arc;
use std::time::Duration;

use saw_driver_pinecil::sim::SimGatt;
use saw_driver_pinecil::{LINK_NAME, MANIFEST};
use sawbones_driver_host::{
    sha256_hex, Admission, AdmittedDriver, CommandLink, CommandTable, ExecOutput, HostLink, Limits,
    LinkSet, RemoteConfig, RemoteInstrument, RemoteState, ScriptedExec, SpawnSpec,
};
use sawbones_instrument::{HealthState, Instrument, InstrumentKind};
use sawbones_reading::{Ident, Observation};

const DRIVER: &str = env!("CARGO_BIN_EXE_pinecil-under-test");
const LAUNCHER: &str = env!("CARGO_BIN_EXE_saw-driver-launch");

const ADDR: &str = "00:00:5E:00:53:01";
const DEV: &str = "/org/bluez/hci0/dev_00_00_5E_00_53_01";

const BULK_UUID: &str = "9eae1001-9d0d-48c5-aa55-33e27f9bc533";
const BUILD_UUID: &str = "9eae1003-9d0d-48c5-aa55-33e27f9bc533";
const SERIAL_UUID: &str = "9eae1004-9d0d-48c5-aa55-33e27f9bc533";
const ID_UUID: &str = "9eae1005-9d0d-48c5-aa55-33e27f9bc533";
const SERVICE_BULK: &str = "9eae1000-9d0d-48c5-aa55-33e27f9bc533";

struct TempDir(PathBuf);

impl TempDir {
    fn new() -> Self {
        use std::sync::atomic::{AtomicU32, Ordering};
        static N: AtomicU32 = AtomicU32::new(0);
        let dir = std::env::temp_dir().join(format!(
            "saw-iron-{}-{}",
            std::process::id(),
            N.fetch_add(1, Ordering::Relaxed)
        ));
        std::fs::create_dir_all(&dir).unwrap();
        TempDir(dir)
    }
}

impl Drop for TempDir {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.0);
    }
}

fn driver(dir: &TempDir) -> Arc<AdmittedDriver> {
    let manifest_path = dir.0.join("manifest.json");
    std::fs::write(&manifest_path, MANIFEST).unwrap();
    Arc::new(
        AdmittedDriver::load(&Admission {
            name: "pinecil.v2".into(),
            version: "0.1.0".into(),
            exe_path: PathBuf::from(DRIVER),
            exe_sha256: sha256_hex(&std::fs::read(DRIVER).unwrap()),
            manifest_path,
            manifest_sha256: sha256_hex(MANIFEST.as_bytes()),
        })
        .unwrap(),
    )
}

fn limits() -> Limits {
    Limits {
        startup_deadline: Duration::from_secs(10),
        request_deadline: Duration::from_secs(10),
        close_deadline: Duration::from_millis(500),
        restart_floor: Duration::from_millis(100),
        restart_cap: Duration::from_millis(400),
        ..Limits::default()
    }
}

fn chr(path: &str, uuid: &str) -> String {
    format!(
        r#""{path}":{{"org.bluez.GattCharacteristic1":{{"UUID":{{"type":"s","data":"{uuid}"}},"Service":{{"type":"o","data":"/x"}},"Flags":{{"type":"as","data":["read"]}}}}}}"#
    )
}

/// The object list of a connected iron with its services resolved.
fn tree(connected: bool) -> Vec<u8> {
    let parts = [
        r#""/org/bluez":{"org.bluez.AgentManager1":{}}"#.to_owned(),
        format!(
            r#""{DEV}":{{"org.bluez.Device1":{{"Address":{{"type":"s","data":"{ADDR}"}},"Name":{{"type":"s","data":"Pinecil-FAKE001"}},"Connected":{{"type":"b","data":{connected}}},"ServicesResolved":{{"type":"b","data":{connected}}},"UUIDs":{{"type":"as","data":["{SERVICE_BULK}"]}}}}}}"#
        ),
        chr(&format!("{DEV}/service0010/char0011"), BULK_UUID),
        chr(&format!("{DEV}/service0010/char0013"), BUILD_UUID),
        chr(&format!("{DEV}/service0010/char0015"), SERIAL_UUID),
        chr(&format!("{DEV}/service0010/char0017"), ID_UUID),
    ];
    format!(
        r#"{{"type":"a{{oa{{sa{{sv}}}}}}","data":[{{{}}}]}}"#,
        parts.join(",")
    )
    .into_bytes()
}

fn ay(bytes: &[u8]) -> Vec<u8> {
    let list = bytes
        .iter()
        .map(u8::to_string)
        .collect::<Vec<_>>()
        .join(",");
    format!(r#"{{"type":"ay","data":[[{list}]]}}"#).into_bytes()
}

/// A `busctl` that behaves like the one iron: it answers the object list and
/// each characteristic read, and nothing else.
fn busctl(connected: bool) -> ScriptedExec {
    ScriptedExec::new()
        .always(
            |a| a.iter().any(|w| w == "GetManagedObjects"),
            Ok(ExecOutput::ok(tree(connected))),
        )
        .always(
            |a| a.iter().any(|w| w.ends_with("/char0013")),
            Ok(ExecOutput::ok(ay(b"v2.22-synthetic"))),
        )
        .always(
            |a| a.iter().any(|w| w.ends_with("/char0015")),
            Ok(ExecOutput::ok(ay(&[0, 0, 0, 0, 0, 0, 0, 1]))),
        )
        .always(
            |a| a.iter().any(|w| w.ends_with("/char0017")),
            Ok(ExecOutput::ok(ay(&[0, 0, 0, 1]))),
        )
        .always(
            |a| a.iter().any(|w| w.ends_with("/char0011")),
            Ok(ExecOutput::ok(ay(&SimGatt::bulk(0)))),
        )
}

fn rig(args: &[&str], exec: ScriptedExec, with_link: bool) -> (TempDir, RemoteInstrument) {
    let dir = TempDir::new();
    let work = dir.0.join("work");
    std::fs::create_dir_all(&work).unwrap();
    let links = if with_link {
        LinkSet::new().with(
            LINK_NAME,
            HostLink::Command(
                CommandLink::new(exec)
                    .program("busctl", "/usr/bin/busctl")
                    .fixed("device", DEV),
            ),
        )
    } else {
        LinkSet::new()
    };
    let mut config = RemoteConfig::new(
        Ident::new("iron").unwrap(),
        InstrumentKind::IronTelemetry,
        driver(&dir),
        SpawnSpec {
            launcher: PathBuf::from(LAUNCHER),
            work_dir: work,
            args: args.iter().map(|a| (*a).to_owned()).collect(),
            spawner_socket: None,
        },
        links,
    );
    config.limits = limits();
    config.write_check = Box::new(CommandTable::bluez_gatt().unwrap());
    config.settings.insert("address".into(), ADDR.into());
    config
        .settings
        .insert("endpoint".into(), "pinecil-bench".into());
    let inst = RemoteInstrument::new(config).unwrap();
    (dir, inst)
}

fn find<'a>(obs: &'a [Observation], channel: &str) -> &'a Observation {
    obs.iter()
        .find(|o| o.source_id.as_str() == format!("iron/{channel}"))
        .unwrap_or_else(|| panic!("no {channel}"))
}

#[test]
fn the_iron_is_identified_and_read_through_the_command_link() {
    let exec = busctl(true);
    let (_dir, mut inst) = rig(&[], exec.clone(), true);
    let id = inst.identify().unwrap();
    assert_eq!(id.kind, InstrumentKind::IronTelemetry);
    assert_eq!(id.endpoint, "pinecil-bench");
    assert_eq!(inst.state(), RemoteState::Serving);
    let obs = inst.poll().unwrap();
    assert_eq!(obs.len(), 8);
    assert_eq!(find(&obs, "tip").value.text(), "350");
    assert_eq!(find(&obs, "setpoint").value.text(), "350");
    assert_eq!(find(&obs, "heater").value.text(), "5.0");
    assert_eq!(inst.health().state, HealthState::Ok);
    let stats = inst.stats();
    assert_eq!((stats.refused_writes, stats.dropped_observations), (0, 0));
    // Everything the daemon ran was the one program, with the daemon's own
    // object path, and only the two read-only methods.
    let calls = exec.calls();
    assert!(!calls.is_empty());
    for c in &calls {
        assert_eq!(c.program, PathBuf::from("/usr/bin/busctl"));
        assert!(
            c.argv.iter().any(|w| w == "GetManagedObjects")
                || c.argv.iter().any(|w| w == "ReadValue"),
            "{:?}",
            c.argv
        );
    }
    assert!(calls
        .iter()
        .any(|c| c.argv.iter().any(|w| w.starts_with(DEV))));
}

#[test]
fn a_disconnected_iron_is_connected_with_the_one_link_class_call() {
    // Not connected at first: the reader asks for a Connect, which the table
    // allows only as a `link` call on the configured device.
    let exec = ScriptedExec::new()
        .once(
            |a| a.iter().any(|w| w == "GetManagedObjects"),
            Ok(ExecOutput::ok(tree(false))),
        )
        .once(
            |a| a.iter().any(|w| w == "Connect"),
            Ok(ExecOutput::ok(b"{\"type\":\"\",\"data\":[]}".to_vec())),
        );
    let exec = {
        // Later object lists show the connected iron.
        exec.always(
            |a| a.iter().any(|w| w == "GetManagedObjects"),
            Ok(ExecOutput::ok(tree(true))),
        )
        .always(
            |a| a.iter().any(|w| w.ends_with("/char0013")),
            Ok(ExecOutput::ok(ay(b"v2.22-synthetic"))),
        )
        .always(
            |a| a.iter().any(|w| w.ends_with("/char0015")),
            Ok(ExecOutput::ok(ay(&[0, 0, 0, 0, 0, 0, 0, 1]))),
        )
        .always(
            |a| a.iter().any(|w| w.ends_with("/char0017")),
            Ok(ExecOutput::ok(ay(&[0, 0, 0, 1]))),
        )
        .always(
            |a| a.iter().any(|w| w.ends_with("/char0011")),
            Ok(ExecOutput::ok(ay(&SimGatt::bulk(0)))),
        )
    };
    let (_dir, mut inst) = rig(&[], exec.clone(), true);
    inst.identify().unwrap();
    assert_eq!(inst.poll().unwrap().len(), 8);
    let connects: Vec<_> = exec
        .calls()
        .into_iter()
        .filter(|c| c.argv.iter().any(|w| w == "Connect"))
        .collect();
    assert_eq!(connects.len(), 1);
    assert!(connects[0].argv.iter().any(|w| w == DEV));
    assert_eq!(inst.stats().refused_writes, 0);
}

#[test]
fn the_sim_iron_runs_with_no_link_at_all() {
    let (_dir, mut inst) = rig(&["--sim"], ScriptedExec::new(), false);
    inst.identify().unwrap();
    let obs = inst.poll().unwrap();
    assert_eq!(obs.len(), 8);
    assert_eq!(find(&obs, "tip").value.text(), "350");
    assert_eq!(inst.stats().dropped_observations, 0);
}

#[test]
fn a_driver_with_no_command_link_does_not_open() {
    let (_dir, mut inst) = rig(&[], ScriptedExec::new(), false);
    assert!(inst.identify().is_err());
}

#[test]
fn the_honest_iron_driver_only_ever_asks_for_the_two_reads() {
    // The honest driver, with a script that would answer anything, asks only
    // for the two reads. Refusal of a write by the table is covered in
    // commands.rs and broker.rs (the regression_534 tests named in 534.md).
    let exec = busctl(true);
    let (_dir, mut inst) = rig(&[], exec.clone(), true);
    inst.identify().unwrap();
    inst.poll().unwrap();
    for c in exec.calls() {
        for bad in ["WriteValue", "Set", "Pair", "StartDiscovery", "Disconnect"] {
            assert!(!c.argv.iter().any(|w| w == bad), "{:?}", c.argv);
        }
    }
}

// ---- the daemon's host loop over a driver-backed iron -------------------------

mod host_loop {
    use super::*;
    use sawbones_instrument::{Clock, ManualClock};
    use sawbones_mvp_host::config;
    use sawbones_mvp_host::host::{Driver, DriverRun, Host};
    use sawbones_mvp_host::readers::NoSettings;
    use sawbones_reading::UtcNanos;

    const SECOND: i64 = 1_000_000_000;

    #[test]
    fn a_joint_is_found_from_the_drivers_observations_in_the_host_loop() {
        let dir = TempDir::new();
        let admitted = driver(&dir);
        let exe_hash = sha256_hex(&std::fs::read(DRIVER).unwrap());
        let text = format!(
            "[host]\npoll_ms = 1000\nhistory = 16\nmax_volts = \"12\"\n\n[[instrument]]\nid = \"iron\"\nkind = \"pinecil\"\naddress = \"{ADDR}\"\ndriver = \"pinecil.v2\"\ndriver_version = \"0.1.0\"\ndriver_exe = \"{DRIVER}\"\ndriver_exe_sha256 = \"{exe_hash}\"\ndriver_manifest = \"{}\"\ndriver_manifest_sha256 = \"{}\"\n",
            dir.0.join("manifest.json").display(),
            sha256_hex(MANIFEST.as_bytes()),
        );
        let configuration = config::parse(&text).unwrap();
        let work = dir.0.join("work");
        std::fs::create_dir_all(&work).unwrap();
        let clock = ManualClock::new(UtcNanos::from_unix_nanos(1_800_000_000 * SECOND));
        let host_clock: Arc<dyn Clock> = Arc::new(clock.clone());
        let for_driver = clock.clone();
        let mut host = Host::new(configuration, host_clock, move |c| {
            let (admitted, work, clock) = (Arc::clone(&admitted), work.clone(), for_driver.clone());
            let id = c.id.clone();
            Box::new(move || {
                let mut remote = RemoteConfig::new(
                    id.clone(),
                    InstrumentKind::IronTelemetry,
                    Arc::clone(&admitted),
                    SpawnSpec {
                        launcher: PathBuf::from(LAUNCHER),
                        work_dir: work.clone(),
                        args: vec!["--sim".to_owned()],
                        spawner_socket: None,
                    },
                    LinkSet::new(),
                );
                remote.limits = limits();
                remote.clock = Arc::new(clock.clone());
                remote.settings.insert("address".into(), ADDR.into());
                remote.settings.insert("endpoint".into(), "iron".into());
                Ok(Driver::Facts(Box::new(NoSettings(RemoteInstrument::new(
                    remote,
                )?))))
            })
        });
        for _ in 0..40 {
            host.tick();
            clock.advance_nanos(SECOND);
        }
        let slot = host.slot("iron").unwrap();
        assert_eq!(slot.driver_run(), Some(DriverRun::Serving));
        assert!(!host.joints().is_empty(), "no joint after 40 ticks");
        assert_eq!(host.joint_samples_refused(), 0);
    }
}
