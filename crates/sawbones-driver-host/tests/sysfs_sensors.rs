//! The hwmon and IIO sensors driver (#534, step 4) under the daemon's
//! supervisor: the real driver code in its own process behind
//! `saw-driver-launch`, both sandbox stages, and the real `sysfs` link
//! broker reading a directory laid out like the kernel's. These are the
//! sensors' behaviour tests through the driver (normal mode, over the link,
//! and `--sim`), and the regression tests for what the broker refuses.
#![cfg(target_os = "linux")]

use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU32, Ordering};
use std::sync::Arc;
use std::time::Duration;

use saw_driver_sysfs_sensors::{LINK_NAME, MANIFEST};
use sawbones_driver_host::{
    sha256_hex, Admission, AdmittedDriver, HostLink, Limits, LinkSet, RemoteConfig,
    RemoteInstrument, RemoteState, SpawnSpec, SysfsLink,
};
use sawbones_instrument::{HealthState, Instrument, InstrumentError, InstrumentKind};
use sawbones_reading::{Ident, Observation};

const DRIVER: &str = env!("CARGO_BIN_EXE_sysfs-sensors-under-test");
const LAUNCHER: &str = env!("CARGO_BIN_EXE_saw-driver-launch");

struct TempDir(PathBuf);

impl TempDir {
    fn new() -> Self {
        static N: AtomicU32 = AtomicU32::new(0);
        let dir = std::env::temp_dir().join(format!(
            "saw-sensors-{}-{}",
            std::process::id(),
            N.fetch_add(1, Ordering::Relaxed)
        ));
        std::fs::create_dir_all(&dir).unwrap();
        TempDir(dir)
    }

    fn path(&self) -> &Path {
        &self.0
    }

    /// Writes `text` to `rel` under the device directory.
    fn put(&self, rel: &str, text: &str) {
        let path = self.0.join("dev").join(rel);
        std::fs::create_dir_all(path.parent().unwrap()).unwrap();
        std::fs::write(path, text).unwrap();
    }
}

impl Drop for TempDir {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.0);
    }
}

struct Rig {
    dir: TempDir,
    inst: RemoteInstrument,
}

fn driver(dir: &TempDir) -> Arc<AdmittedDriver> {
    let manifest_path = dir.path().join("manifest.json");
    std::fs::write(&manifest_path, MANIFEST).unwrap();
    Arc::new(
        AdmittedDriver::load(&Admission {
            name: "sysfs.sensors".into(),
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

/// A sensor driver over the device directory `dir/dev`, which `fill` lays
/// out before the driver starts.
fn rig_with(
    args: &[&str],
    settings: &[(&str, &str)],
    with_link: bool,
    fill: impl FnOnce(&TempDir),
) -> Rig {
    let dir = TempDir::new();
    std::fs::create_dir_all(dir.path().join("dev")).unwrap();
    fill(&dir);
    let work = dir.path().join("work");
    std::fs::create_dir_all(&work).unwrap();
    let links = if with_link {
        LinkSet::new().with(
            LINK_NAME,
            HostLink::Sysfs(SysfsLink::new(dir.path().join("dev"))),
        )
    } else {
        LinkSet::new()
    };
    let mut config = RemoteConfig::new(
        Ident::new("s1").unwrap(),
        InstrumentKind::SysfsSensor,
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
    config.settings = settings
        .iter()
        .map(|(k, v)| ((*k).to_owned(), (*v).to_owned()))
        .collect();
    let inst = RemoteInstrument::new(config).unwrap();
    Rig { dir, inst }
}

fn sht45(dir: &TempDir) {
    dir.put("name", "sht4x\n");
    dir.put("temp1_input", "25100\n");
    dir.put("humidity1_input", "41000\n");
}

fn km003c(dir: &TempDir) {
    dir.put("name", "powerz\n");
    for (n, label, value) in [
        ("in0", "VBUS", "5012"),
        ("in1", "VCC1", "1650"),
        ("in2", "VCC2", "0"),
        ("in3", "VDP", "612"),
        ("in4", "VDM", "598"),
        ("in5", "VDD", "3300"),
    ] {
        dir.put(&format!("{n}_input"), &format!("{value}\n"));
        dir.put(&format!("{n}_label"), &format!("{label}\n"));
    }
    dir.put("curr1_input", "-250\n");
    dir.put("curr1_label", "IBUS\n");
    dir.put("temp1_input", "27500\n");
    dir.put("temp1_label", "TEMP\n");
}

fn values(obs: &[Observation]) -> Vec<(String, String)> {
    obs.iter()
        .map(|o| (o.source_id.as_str().to_owned(), o.value.text().to_owned()))
        .collect()
}

fn find<'a>(obs: &'a [Observation], source: &str) -> &'a Observation {
    obs.iter()
        .find(|o| o.source_id.as_str() == source)
        .unwrap_or_else(|| panic!("no {source} in {:?}", values(obs)))
}

#[test]
fn the_sht45_is_identified_and_read_through_the_sysfs_link() {
    let mut r = rig_with(
        &[],
        &[("family", "sht45"), ("endpoint", "bench air")],
        true,
        sht45,
    );
    let id = r.inst.identify().unwrap();
    assert_eq!(id.kind, InstrumentKind::SysfsSensor);
    assert_eq!(id.endpoint, "bench air");
    assert_eq!(r.inst.state(), RemoteState::Serving);
    let obs = r.inst.poll().unwrap();
    assert_eq!(find(&obs, "s1/temp").value.text(), "25.100");
    assert_eq!(find(&obs, "s1/temp").unit.as_ref().unwrap().as_str(), "°C");
    assert_eq!(find(&obs, "s1/humidity_relative").value.text(), "41.000");
    assert_eq!(r.inst.health().state, HealthState::Ok);
    let stats = r.inst.stats();
    assert_eq!(stats.refused_writes, 0);
    assert_eq!(stats.dropped_observations, 0);
    // Every reading is from the host's clock, and a provenance names the
    // attribute but never the directory.
    let raw = format!("{:?}", find(&obs, "s1/temp").provenance);
    assert!(!raw.contains(r.dir.path().to_str().unwrap()), "{raw}");
}

#[test]
fn the_power_meter_gives_all_its_channels_and_a_missing_attribute_is_not_an_error() {
    let mut r = rig_with(&[], &[("family", "km003c")], true, km003c);
    let id = r.inst.identify().unwrap();
    // The reader says what it is; the daemon's configuration says the same.
    assert_eq!(id.kind, InstrumentKind::UsbPowerMeter);
    let obs = r.inst.poll().unwrap();
    assert_eq!(find(&obs, "s1/vbus").value.text(), "5.012");
    assert_eq!(find(&obs, "s1/ibus").value.text(), "-0.250");
    assert_eq!(obs.len(), 8, "{:?}", values(&obs));
    // The reader asked for indexes the meter does not have; the broker
    // answered "absent" each time, which is neither a refusal nor a drop.
    let stats = r.inst.stats();
    assert_eq!(stats.refused_writes, 0);
    assert_eq!(stats.dropped_observations, 0);
    assert_eq!(r.inst.health().state, HealthState::Ok);
}

#[test]
fn the_probe_the_dht22_and_the_accelerometer_are_read() {
    let mut r = rig_with(
        &[],
        &[("family", "ds18b20"), ("dir_name", "28-00000000abcd")],
        true,
        |d| {
            d.put("name", "28-00000000abcd\n");
            d.put("temperature", "25300\n");
        },
    );
    let id = r.inst.identify().unwrap();
    assert!(id
        .serial
        .as_ref()
        .unwrap()
        .fenced()
        .contains("28-00000000abcd"));
    assert_eq!(
        find(&r.inst.poll().unwrap(), "s1/probe").value.text(),
        "25.300"
    );

    let mut r = rig_with(&[], &[("family", "dht22")], true, |d| {
        d.put("name", "dht11\n");
        d.put("in_temp_input", "31000\n");
        d.put("in_humidityrelative_input", "40000\n");
    });
    r.inst.identify().unwrap();
    assert_eq!(
        find(&r.inst.poll().unwrap(), "s1/temp").value.text(),
        "31.000"
    );

    let mut r = rig_with(&[], &[("family", "accel")], true, |d| {
        d.put("name", "kxcjk1013\n");
        d.put("in_accel_scale", "0.038326\n");
        d.put("in_accel_x_raw", "0\n");
        d.put("in_accel_y_raw", "0\n");
        d.put("in_accel_z_raw", "256\n");
    });
    r.inst.identify().unwrap();
    let obs = r.inst.poll().unwrap();
    assert_eq!(find(&obs, "s1/z").value.text(), "9.811456");
    assert_eq!(r.inst.stats().dropped_observations, 0);
}

#[test]
fn every_family_runs_in_sim_mode_with_no_link_at_all() {
    for (family, source, value) in [
        ("km003c", "s1/vbus", "5.012"),
        ("sht45", "s1/temp", "25.100"),
        ("ds18b20", "s1/probe", "25.300"),
        ("dht22", "s1/temp", "31.000"),
        ("accel", "s1/z", "9.811456"),
    ] {
        let mut r = rig_with(&["--sim"], &[("family", family)], false, |_| {});
        r.inst
            .identify()
            .unwrap_or_else(|e| panic!("{family}: {e}"));
        let obs = r.inst.poll().unwrap_or_else(|e| panic!("{family}: {e}"));
        assert_eq!(find(&obs, source).value.text(), value, "{family}");
        assert_eq!(r.inst.stats().dropped_observations, 0, "{family}");
    }
}

#[test]
fn a_driver_with_no_family_setting_does_not_open() {
    let mut r = rig_with(&[], &[], true, sht45);
    assert!(r.inst.identify().is_err());
}

#[test]
fn a_swapped_sensor_latches_an_identity_change_and_withholds_the_instrument() {
    let mut r = rig_with(&[], &[("family", "sht45")], true, sht45);
    r.inst.identify().unwrap();
    r.inst.poll().unwrap();
    // The directory number now belongs to another device.
    r.dir.put("name", "cpu_thermal\n");
    let err = r.inst.poll().unwrap_err();
    assert!(matches!(err, InstrumentError::IdentityChanged), "{err:?}");
    assert!(matches!(
        r.inst.poll(),
        Err(InstrumentError::IdentityChanged | InstrumentError::Rejected(_))
    ));
}

#[test]
fn an_attribute_that_stops_answering_makes_a_partial_poll_not_a_crash() {
    let mut r = rig_with(&[], &[("family", "sht45")], true, sht45);
    r.inst.identify().unwrap();
    std::fs::remove_file(r.dir.path().join("dev/humidity1_input")).unwrap();
    let obs = r.inst.poll().unwrap();
    assert_eq!(obs.len(), 1);
    assert_eq!(find(&obs, "s1/temp").value.text(), "25.100");
    assert_eq!(r.inst.stats().refused_writes, 0);
}

#[test]
fn regression_534_an_oversized_attribute_is_a_failed_read_not_a_value() {
    // A file longer than the limit is not cut short: a number cut short still
    // parses as a number.
    let mut r = rig_with(&[], &[("family", "sht45")], true, |d| {
        sht45(d);
        d.put("temp1_input", &format!("1{}\n", "0".repeat(5000)));
    });
    r.inst.identify().unwrap();
    let obs = r.inst.poll().unwrap();
    assert!(obs.iter().all(|o| o.source_id.as_str() != "s1/temp"));
    assert_eq!(find(&obs, "s1/humidity_relative").value.text(), "41.000");
    assert_eq!(r.inst.stats().refused_writes, 0);
}

#[test]
fn regression_534_a_link_out_of_the_directory_is_refused_and_leaks_nothing() {
    use std::os::unix::fs::symlink;
    let mut r = rig_with(&[], &[("family", "sht45")], true, |d| {
        d.put("name", "sht4x\n");
        d.put("humidity1_input", "41000\n");
        // The kernel's own `device` links look like this: out of the
        // directory. Here one stands in for an attribute.
        std::fs::write(d.path().join("secret"), "99000\n").unwrap();
        symlink("../secret", d.path().join("dev/temp1_input")).unwrap();
    });
    r.inst.identify().unwrap();
    let obs = r.inst.poll().unwrap();
    // The refused read is one refusal; the rest of the poll goes on.
    assert!(obs.iter().all(|o| o.source_id.as_str() != "s1/temp"));
    assert!(obs.iter().all(|o| o.value.text() != "99.000"));
    assert_eq!(r.inst.stats().refused_writes, 1);
}

#[test]
fn regression_534_a_driver_that_asks_for_paths_names_off_the_list_or_a_link_out_is_refused_and_withheld(
) {
    // `--ask` is a hostile driver. None of these may be read; three refusals
    // withhold the instrument and kill the process.
    let mut r = rig_with(
        &["--ask", "../secret,/etc/passwd,heater_enable,name"],
        &[],
        true,
        |d| {
            d.put("name", "x\n");
            d.put("heater_enable", "0\n");
            std::fs::write(d.path().join("secret"), "outside\n").unwrap();
        },
    );
    r.inst.identify().unwrap();
    assert!(r.inst.poll().is_err());
    assert_eq!(r.inst.stats().refused_writes, 3);
    assert!(matches!(r.inst.state(), RemoteState::Withheld(_)));
    assert!(r.inst.pid().is_none(), "the process was killed");
}

#[test]
fn a_hostile_driver_reading_listed_names_is_not_refused() {
    // The control for the test above: names on the list, in the directory,
    // are read, and the loop of reads costs the instrument nothing.
    let mut r = rig_with(
        &["--ask", "name,temp1_input,humidity1_input"],
        &[],
        true,
        sht45,
    );
    r.inst.identify().unwrap();
    assert!(r.inst.poll().unwrap().is_empty());
    assert_eq!(r.inst.stats().refused_writes, 0);
    assert!(matches!(r.inst.state(), RemoteState::Serving));
}

// ---- the daemon's host loop over a driver-backed sensor ---------------------

mod host_loop {
    use super::*;
    use sawbones_instrument::{Clock, ManualClock};
    use sawbones_mvp_host::config;
    use sawbones_mvp_host::host::{Driver, DriverRun, Host};
    use sawbones_mvp_host::readers::NoSettings;
    use sawbones_reading::UtcNanos;

    const SECOND: i64 = 1_000_000_000;

    /// A host with one power meter whose reader is the driver program, over
    /// the directory the test laid out. The host's energy totals come from
    /// the driver's `vbus` and `ibus` observations: the host links no reader.
    fn host_with_driver_meter(dir: &TempDir, clock: &ManualClock) -> Host {
        let exe_hash = sha256_hex(&std::fs::read(DRIVER).unwrap());
        let manifest = dir.path().join("manifest.json");
        let text = format!(
            "[host]\npoll_ms = 1000\nhistory = 16\nmax_volts = \"12\"\n\n[[instrument]]\nid = \"usbpower\"\nkind = \"km003c\"\nsysfs = \"{}\"\ndriver = \"sysfs.sensors\"\ndriver_version = \"0.1.0\"\ndriver_exe = \"{DRIVER}\"\ndriver_exe_sha256 = \"{exe_hash}\"\ndriver_manifest = \"{}\"\ndriver_manifest_sha256 = \"{}\"\n",
            dir.path().join("dev").display(),
            manifest.display(),
            sha256_hex(MANIFEST.as_bytes()),
        );
        let configuration = config::parse(&text).unwrap();
        assert!(configuration.instruments[0].driver.is_some());
        let work = dir.path().join("work");
        std::fs::create_dir_all(&work).unwrap();
        let admitted = driver(dir);
        let sysfs = dir.path().join("dev");
        let host_clock: Arc<dyn Clock> = Arc::new(clock.clone());
        let for_driver = clock.clone();
        Host::new(configuration, host_clock, move |c| {
            let (admitted, work, sysfs, clock) = (
                Arc::clone(&admitted),
                work.clone(),
                sysfs.clone(),
                for_driver.clone(),
            );
            let id = c.id.clone();
            Box::new(move || {
                let mut remote = RemoteConfig::new(
                    id.clone(),
                    InstrumentKind::UsbPowerMeter,
                    Arc::clone(&admitted),
                    SpawnSpec {
                        launcher: PathBuf::from(LAUNCHER),
                        work_dir: work.clone(),
                        args: Vec::new(),
                        spawner_socket: None,
                    },
                    LinkSet::new().with(LINK_NAME, HostLink::Sysfs(SysfsLink::new(&sysfs))),
                );
                remote.limits = limits();
                remote.clock = Arc::new(clock.clone());
                remote.settings.insert("family".into(), "km003c".into());
                remote.settings.insert("endpoint".into(), "usbpower".into());
                Ok(Driver::Facts(Box::new(NoSettings(RemoteInstrument::new(
                    remote,
                )?))))
            })
        })
    }

    #[test]
    fn a_driver_backed_power_meter_feeds_the_hosts_energy_totals_from_observations() {
        let dir = TempDir::new();
        std::fs::create_dir_all(dir.path().join("dev")).unwrap();
        std::fs::write(dir.path().join("manifest.json"), MANIFEST).unwrap();
        // 5.012 V at +0.250 A, steady.
        km003c(&dir);
        dir.put("curr1_input", "250\n");
        let clock = ManualClock::new(UtcNanos::from_unix_nanos(1_800_000_000 * SECOND));
        let mut host = host_with_driver_meter(&dir, &clock);
        for _ in 0..3 {
            host.tick();
            clock.advance_nanos(SECOND);
        }
        let slot = host.slot("usbpower").unwrap();
        assert_eq!(slot.driver_run(), Some(DriverRun::Serving));
        assert!(slot.channels().len() >= 8, "{:?}", slot.channels());
        let (id, e) = host.energy().next().expect("a power meter has energy");
        assert_eq!(id.as_str(), "usbpower");
        let t = e.totals();
        assert_eq!(t.samples, 3);
        // Two seconds between the first and the last sample.
        assert_eq!(t.import_energy_fj, 5_012 * 250 * 2_000_000_000);
        assert_eq!(t.import_charge_pc, 250 * 2_000_000_000);
        assert_eq!((t.export_energy_fj, e.refused()), (0, 0));
    }
}
