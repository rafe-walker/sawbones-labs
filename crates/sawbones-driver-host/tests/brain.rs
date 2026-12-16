//! The unit-health driver (#534, step 8) under the daemon's supervisor: the
//! real driver code in its own process behind `saw-driver-launch`, both
//! sandbox stages, and the real `sysfs` link broker reading two directories
//! laid out like `/sys` and `/proc`. Every value here is synthetic.
#![cfg(target_os = "linux")]

use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU32, Ordering};
use std::sync::Arc;
use std::time::Duration;

use saw_driver_brain::{MANIFEST, PROC_LINK, SYS_LINK};
use sawbones_driver_host::{
    sha256_hex, Admission, AdmittedDriver, HostLink, Limits, LinkSet, RemoteConfig,
    RemoteInstrument, RemoteState, SpawnSpec, SysfsLink,
};
use sawbones_instrument::{HealthState, Instrument, InstrumentKind};
use sawbones_reading::{Ident, Observation};

const DRIVER: &str = env!("CARGO_BIN_EXE_brain-under-test");
const LAUNCHER: &str = env!("CARGO_BIN_EXE_saw-driver-launch");

struct TempDir(PathBuf);

impl TempDir {
    fn new() -> Self {
        static N: AtomicU32 = AtomicU32::new(0);
        let dir = std::env::temp_dir().join(format!(
            "saw-brain-{}-{}",
            std::process::id(),
            N.fetch_add(1, Ordering::Relaxed)
        ));
        std::fs::create_dir_all(&dir).unwrap();
        TempDir(dir)
    }

    fn path(&self) -> &Path {
        &self.0
    }

    /// Writes `text` to `rel` under `sys` or `proc`.
    fn put(&self, root: &str, rel: &str, text: &str) {
        let path = self.0.join(root).join(rel);
        std::fs::create_dir_all(path.parent().unwrap()).unwrap();
        std::fs::write(path, text).unwrap();
    }
}

impl Drop for TempDir {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.0);
    }
}

fn driver(dir: &TempDir) -> Arc<AdmittedDriver> {
    let manifest_path = dir.path().join("manifest.json");
    std::fs::write(&manifest_path, MANIFEST).unwrap();
    Arc::new(
        AdmittedDriver::load(&Admission {
            name: "brain.health".into(),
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

fn rig_with(
    args: &[&str],
    with_links: bool,
    fill: impl FnOnce(&TempDir),
) -> (TempDir, RemoteInstrument) {
    let dir = TempDir::new();
    std::fs::create_dir_all(dir.path().join("sys")).unwrap();
    std::fs::create_dir_all(dir.path().join("proc")).unwrap();
    fill(&dir);
    let work = dir.path().join("work");
    std::fs::create_dir_all(&work).unwrap();
    let links = if with_links {
        LinkSet::new()
            .with(
                SYS_LINK,
                HostLink::Sysfs(SysfsLink::tree(dir.path().join("sys"))),
            )
            .with(
                PROC_LINK,
                HostLink::Sysfs(SysfsLink::tree(dir.path().join("proc"))),
            )
    } else {
        LinkSet::new()
    };
    let mut config = RemoteConfig::new(
        Ident::new("brain").unwrap(),
        InstrumentKind::BrainHealth,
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
    config
        .settings
        .insert("endpoint".into(), "unit computer".into());
    let inst = RemoteInstrument::new(config).unwrap();
    (dir, inst)
}

fn board(d: &TempDir) {
    d.put(
        "sys",
        "devices/virtual/thermal/thermal_zone0/temp",
        "48312\n",
    );
    d.put(
        "sys",
        "devices/virtual/thermal/thermal_zone0/type",
        "cpu-thermal\n",
    );
    d.put(
        "sys",
        "devices/platform/emc2305/hwmon/hwmon1/name",
        "emc2305\n",
    );
    d.put(
        "sys",
        "devices/platform/emc2305/hwmon/hwmon1/fan1_input",
        "3120\n",
    );
    d.put("sys", "devices/platform/emc2305/hwmon/hwmon1/pwm1", "128\n");
    d.put(
        "sys",
        "devices/platform/emc2305/hwmon/hwmon1/fan1_fault",
        "0\n",
    );
    d.put(
        "sys",
        "devices/platform/rpi_volt/hwmon/hwmon2/name",
        "rpi_volt\n",
    );
    d.put(
        "sys",
        "devices/platform/rpi_volt/hwmon/hwmon2/in0_lcrit_alarm",
        "1\n",
    );
    d.put(
        "sys",
        "devices/platform/rtc/rtc0/name",
        "rtc-pcf85063 1-0051\n",
    );
    d.put("proc", "sys/kernel/osrelease", "6.12.0-synthetic\n");
    d.put("proc", "device-tree/model", "Synthetic Compute Module 4\n");
    #[cfg(unix)]
    {
        use std::os::unix::fs::symlink;
        let sys = d.path().join("sys");
        std::fs::create_dir_all(sys.join("class/thermal")).unwrap();
        std::fs::create_dir_all(sys.join("class/hwmon")).unwrap();
        std::fs::create_dir_all(sys.join("class/rtc")).unwrap();
        // The kernel's own shape: relative links from class/ into devices/.
        symlink(
            "../../devices/virtual/thermal/thermal_zone0",
            sys.join("class/thermal/thermal_zone0"),
        )
        .unwrap();
        symlink(
            "../../devices/platform/emc2305/hwmon/hwmon1",
            sys.join("class/hwmon/hwmon1"),
        )
        .unwrap();
        symlink(
            "../../devices/platform/rpi_volt/hwmon/hwmon2",
            sys.join("class/hwmon/hwmon2"),
        )
        .unwrap();
        symlink(
            "../../devices/platform/rtc/rtc0",
            sys.join("class/rtc/rtc0"),
        )
        .unwrap();
    }
}

fn find<'a>(obs: &'a [Observation], channel: &str) -> &'a Observation {
    obs.iter()
        .find(|o| o.source_id.as_str() == format!("brain/{channel}"))
        .unwrap_or_else(|| {
            panic!(
                "no {channel} in {:?}",
                obs.iter().map(|o| o.source_id.as_str()).collect::<Vec<_>>()
            )
        })
}

#[test]
fn the_board_is_identified_and_read_through_the_two_tree_links() {
    let (_dir, mut inst) = rig_with(&[], true, board);
    let id = inst.identify().unwrap();
    assert_eq!(id.kind, InstrumentKind::BrainHealth);
    assert_eq!(id.endpoint, "unit computer");
    assert!(id.model.is_some());
    assert_eq!(inst.state(), RemoteState::Serving);
    let obs = inst.poll().unwrap();
    assert_eq!(find(&obs, "soc").value.text(), "48.312");
    assert_eq!(find(&obs, "soc").unit.as_ref().unwrap().as_str(), "°C");
    assert_eq!(find(&obs, "fan").value.text(), "3120");
    assert_eq!(find(&obs, "fan_pwm").value.text(), "128");
    assert_eq!(find(&obs, "fan_present").value.text(), "1");
    assert_eq!(find(&obs, "fan_fault").value.text(), "0");
    assert_eq!(find(&obs, "rtc_present").value.text(), "1");
    assert_eq!(find(&obs, "undervoltage_occurred").value.text(), "1");
    assert_eq!(inst.health().state, HealthState::Ok);
    let stats = inst.stats();
    assert_eq!((stats.refused_writes, stats.dropped_observations), (0, 0));
    // Provenance names the file relative to the root, never the daemon's
    // directory.
    let raw = format!("{:?}", find(&obs, "soc").provenance);
    assert!(!raw.contains(_dir.path().to_str().unwrap()), "{raw}");
}

#[test]
fn a_board_with_no_fan_and_no_rtc_is_still_read() {
    let (_dir, mut inst) = rig_with(&[], true, |d| {
        d.put(
            "sys",
            "devices/virtual/thermal/thermal_zone0/temp",
            "40000\n",
        );
        std::fs::create_dir_all(d.path().join("sys/class/thermal")).unwrap();
        #[cfg(unix)]
        std::os::unix::fs::symlink(
            "../../devices/virtual/thermal/thermal_zone0",
            d.path().join("sys/class/thermal/thermal_zone0"),
        )
        .unwrap();
    });
    inst.identify().unwrap();
    let obs = inst.poll().unwrap();
    assert_eq!(find(&obs, "soc").value.text(), "40.000");
    assert_eq!(find(&obs, "fan_present").value.text(), "0");
    assert_eq!(find(&obs, "rtc_present").value.text(), "0");
    assert_eq!(inst.stats().refused_writes, 0);
}

#[test]
fn the_sim_board_runs_with_no_link_at_all() {
    let (_dir, mut inst) = rig_with(&["--sim"], false, |_| {});
    inst.identify().unwrap();
    let obs = inst.poll().unwrap();
    assert_eq!(find(&obs, "soc").value.text(), "48.312");
    assert_eq!(inst.stats().dropped_observations, 0);
}

#[test]
fn a_driver_with_no_links_does_not_open() {
    let (_dir, mut inst) = rig_with(&[], false, |_| {});
    assert!(inst.identify().is_err());
}

#[cfg(unix)]
#[test]
fn regression_534_a_brain_file_that_links_out_of_the_root_is_refused_and_leaks_nothing() {
    let (dir, mut inst) = rig_with(&[], true, |d| {
        board(d);
        // The temperature file becomes a link to a file outside `sys`.
        std::fs::write(d.path().join("secret"), "99000\n").unwrap();
        let temp = d
            .path()
            .join("sys/devices/virtual/thermal/thermal_zone0/temp");
        std::fs::remove_file(&temp).unwrap();
        std::os::unix::fs::symlink("../../../../../secret", &temp).unwrap();
    });
    inst.identify().unwrap();
    // The one required file is refused: no reading, and never the secret.
    assert!(inst.poll().is_err());
    assert_eq!(inst.stats().refused_writes, 1);
    drop(dir);
}

/// #666: on the real board `/proc/device-tree` is an absolute symlink to
/// `/sys/firmware/devicetree/base`. The `proc` link opens with
/// `RESOLVE_BENEATH`, so a model read through it left the root and was
/// refused; three refusals withheld the driver and the daemon killed it. The
/// model is now read under `sys`, and nothing is refused.
#[test]
fn regression_666_board_model_is_read_when_proc_device_tree_links_into_sys() {
    let (_dir, mut inst) = rig_with(&[], true, |d| {
        board(d);
        std::fs::remove_dir_all(d.path().join("proc/device-tree")).unwrap();
        d.put(
            "sys",
            "firmware/devicetree/base/model",
            "Synthetic Compute Module 4\0",
        );
        std::os::unix::fs::symlink(
            d.path().join("sys/firmware/devicetree/base"),
            d.path().join("proc/device-tree"),
        )
        .unwrap();
    });
    let id = inst.identify().unwrap();
    let model = id.model.expect("the board model is read");
    assert!(model.fenced().contains("Synthetic Compute Module 4"));
    // More polls than the three-refusal limit: none may be refused.
    for _ in 0..4 {
        let obs = inst.poll().unwrap();
        assert_eq!(find(&obs, "soc").value.text(), "48.312");
    }
    assert_eq!(inst.state(), RemoteState::Serving);
    assert_eq!(inst.health().state, HealthState::Ok);
    assert_eq!(inst.stats().refused_writes, 0);
}
