//! #534 step 9b.6a: a family the host does not know is opened generically
//! from its admitted manifest's links and the generic endpoint keys (`port`
//! with `line`, `sysfs`) of the signed configuration. Every mismatch between
//! the two is refused, and nothing is opened that both do not name. The
//! manifests are the real ones of this repository's drivers; the ports are
//! scripted links, so no device is touched.

use std::path::PathBuf;
use std::sync::atomic::{AtomicU32, Ordering};
use std::sync::Arc;

use sawbones_driver_host::{sha256_hex, HostLink};
use sawbones_instrument::{Clock, InstrumentError, ManualClock, ScriptedLink};
use sawbones_mvp_host::canonical::canonical_with;
use sawbones_mvp_host::config::{self, Endpoint, InstrumentConfig};
use sawbones_mvp_host::host::{Attacher, Driver};
use sawbones_mvp_host::readers::{driver_generic, driver_generic_with, generic_plan, RealAttacher};
use sawbones_reading::UtcNanos;

const OWON: &str = include_str!("../../saw-driver-owon-xdm/manifest.json");
const RADAR: &str = include_str!("../../saw-driver-ld2410/manifest.json");
const SENSORS: &str = include_str!("../../saw-driver-sysfs-sensors/manifest.json");
const NETCHECK: &str = include_str!("../../saw-driver-netcheck/manifest.json");
const BRAIN: &str = include_str!("../../saw-driver-brain/manifest.json");

struct Scratch(PathBuf);

impl Drop for Scratch {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.0);
    }
}

fn scratch() -> Scratch {
    static N: AtomicU32 = AtomicU32::new(0);
    let dir = std::env::temp_dir().join(format!(
        "saw-generic-open-{}-{}",
        std::process::id(),
        N.fetch_add(1, Ordering::Relaxed)
    ));
    std::fs::create_dir_all(&dir).unwrap();
    Scratch(dir)
}

fn clock() -> Arc<dyn Clock> {
    Arc::new(ManualClock::new(UtcNanos::from_unix_nanos(0)))
}

/// A third-party instrument of family `acme.scope` whose driver is the one
/// with manifest text `manifest` (written under `dir`, hashed), and `extra`
/// endpoint keys.
fn configured(dir: &Scratch, manifest: &str, extra: &str) -> InstrumentConfig {
    let m: serde_json::Value = serde_json::from_str(manifest).unwrap();
    let name = m["driver"]["name"].as_str().unwrap();
    let version = m["driver"]["version"].as_str().unwrap();
    let exe = dir.0.join("exe");
    let manifest_path = dir.0.join("manifest.json");
    std::fs::write(&exe, b"not a real program").unwrap();
    std::fs::write(&manifest_path, manifest).unwrap();
    let text = format!(
        "[[instrument]]\nid = \"thing\"\nkind = \"acme.scope\"\n{extra}driver = \"{name}\"\ndriver_version = \"{version}\"\ndriver_exe = \"{}\"\ndriver_exe_sha256 = \"{}\"\ndriver_manifest = \"{}\"\ndriver_manifest_sha256 = \"{}\"\n",
        exe.display(),
        sha256_hex(b"not a real program"),
        manifest_path.display(),
        sha256_hex(manifest.as_bytes()),
    );
    config::parse(&text).unwrap().instruments.remove(0)
}

fn refusal(r: Result<Driver, InstrumentError>) -> String {
    match r {
        Err(InstrumentError::Io(why)) => why,
        Err(other) => panic!("a different error: {other:?}"),
        Ok(_) => panic!("opened"),
    }
}

#[test]
fn regression_534_generic_open_a_writable_serial_manifest_is_refused() {
    let dir = scratch();
    let c = configured(&dir, OWON, "port = \"/dev/ttyUSB9\"\nline = \"9600-8N1\"\n");
    let mut opened_port = false;
    let admitted = sawbones_mvp_host::readers::admit_driver(c.driver.as_ref().unwrap()).unwrap();
    let why = refusal(driver_generic_with(&c, admitted, &clock(), |_, _, _| {
        opened_port = true;
        Ok((
            HostLink::Serial(Box::new(ScriptedLink::new([]))),
            "fake-port".to_owned(),
        ))
    }));
    assert!(!opened_port, "the port must not be opened");
    assert!(why.contains("may only listen on a serial port"), "{why}");
    // The same through the attacher's admission (a hot attach or a swap).
    let why = RealAttacher::new(clock(), None).admit(&c).err().unwrap();
    assert!(why.contains("may only listen on a serial port"), "{why}");
}

#[test]
fn regression_534_generic_open_a_serial_safety_table_is_refused() {
    let dir = scratch();
    // A listen-only manifest that names the meter's table.
    let mut m: serde_json::Value = serde_json::from_str(RADAR).unwrap();
    m["safety"] = serde_json::json!("scpi_meter");
    let borrowed = m.to_string();
    let c = configured(&dir, &borrowed, "port = \"/dev/ttyUSB9\"\n");
    let why = refusal(driver_generic(&c, c.driver.as_ref().unwrap(), &clock()));
    // Admission already refuses a table for a link the manifest does not
    // declare; the plan refuses a serial table too, as a second wall.
    assert!(why.contains("scpi_meter"), "{why}");
}

#[test]
fn regression_534_generic_open_a_sysfs_directory_outside_sys_is_refused() {
    let base = "[[instrument]]\nid = \"thing\"\nkind = \"acme.scope\"\n";
    let keys = "driver = \"drv.thing\"\ndriver_version = \"1.0.0\"\ndriver_exe = \"/opt/e\"\ndriver_exe_sha256 = \"aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa\"\ndriver_manifest = \"/opt/m\"\ndriver_manifest_sha256 = \"bbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbb\"\n";
    for dir in ["/etc", "/home/user/x", "/sys", "/sysfs/x", "/tmp/sys/x"] {
        let m = config::parse(&format!("{base}sysfs = \"{dir}\"\n{keys}"))
            .expect_err(dir)
            .to_string();
        assert!(m.contains("under /sys/"), "{dir}: {m}");
    }
    // The plan refuses it too, whatever built the endpoint.
    let dir = scratch();
    let c = configured(&dir, SENSORS, "sysfs = \"/sys/class/hwmon/hwmon0\"\n");
    let admitted = sawbones_mvp_host::readers::admit_driver(c.driver.as_ref().unwrap()).unwrap();
    let outside = Endpoint::Generic {
        port: None,
        line: None,
        sysfs: Some(PathBuf::from("/etc")),
    };
    let why = generic_plan(&admitted.driver.manifest, &outside).unwrap_err();
    assert!(why.contains("under /sys/"), "{why}");
}

#[test]
fn regression_534_generic_open_a_shared_port_is_refused() {
    let keys = "driver = \"drv.thing\"\ndriver_version = \"1.0.0\"\ndriver_exe = \"/opt/e\"\ndriver_exe_sha256 = \"aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa\"\ndriver_manifest = \"/opt/m\"\ndriver_manifest_sha256 = \"bbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbb\"\n";
    let generic = |id: &str, port: &str| {
        format!("[[instrument]]\nid = \"{id}\"\nkind = \"acme.scope\"\nport = \"{port}\"\n{keys}")
    };
    // Against a tap, the meter, and another third-party instrument.
    for other in [
        "[[instrument]]\nid = \"tap\"\nkind = \"serial_tap\"\nport = \"/dev/ttyUSB9\"\nmark_set = \"2026-12-08\"\n".to_owned(),
        "[[instrument]]\nid = \"meter\"\nkind = \"xdm1241\"\nport = \"/dev/ttyUSB9\"\nmark_set = \"2026-12-08\"\n".to_owned(),
        generic("other", "/dev/ttyUSB9"),
    ] {
        for text in [
            format!("{}{other}", generic("thing", "/dev/ttyUSB9")),
            format!("{other}{}", generic("thing", "/dev/ttyUSB9")),
        ] {
            let why = config::parse(&text).unwrap_err().to_string();
            assert!(why.contains("same serial port"), "{why}");
        }
    }
    // Different ports are fine.
    let ok = format!(
        "{}{}",
        generic("a", "/dev/ttyUSB1"),
        generic("b", "/dev/ttyUSB2")
    );
    assert!(config::parse(&ok).is_ok());
}

#[test]
fn regression_534_generic_open_a_listen_manifest_opens_a_listen_only_port() {
    let dir = scratch();
    let c = configured(&dir, RADAR, "port = \"/dev/ttyUSB9\"\n");
    let mut listen_seen = None;
    let opened = driver_generic_with(
        &c,
        sawbones_mvp_host::readers::admit_driver(c.driver.as_ref().unwrap()).unwrap(),
        &clock(),
        |_, settings, listen| {
            // The default line when the file gave none.
            assert!(format!("{settings:?}").contains("115200"));
            listen_seen = Some(listen);
            Ok((
                HostLink::Listen(Box::new(ScriptedLink::new([]))),
                "fake-port".to_owned(),
            ))
        },
    );
    assert!(opened.is_ok());
    assert_eq!(listen_seen, Some(true));
}

#[test]
fn regression_534_generic_open_a_serial_manifest_without_a_port_is_refused() {
    let dir = scratch();
    // A listen-only serial manifest (a sending one is refused before this).
    let c = configured(&dir, RADAR, "");
    let why = refusal(driver_generic(&c, c.driver.as_ref().unwrap(), &clock()));
    assert!(
        why.contains("driver not admitted") && why.contains("no 'port'"),
        "{why}"
    );
    // The same through the attacher's admission (a hot attach or a swap).
    let why = RealAttacher::new(clock(), None).admit(&c).err().unwrap();
    assert!(why.contains("no 'port'"), "{why}");
}

#[test]
fn regression_534_generic_open_a_port_with_no_serial_link_is_refused() {
    let dir = scratch();
    for manifest in [SENSORS, BRAIN, NETCHECK] {
        let c = configured(&dir, manifest, "port = \"/dev/ttyUSB9\"\n");
        let why = refusal(driver_generic(&c, c.driver.as_ref().unwrap(), &clock()));
        assert!(why.contains("declares no serial link"), "{why}");
    }
}

#[test]
fn regression_534_generic_open_a_sysfs_manifest_with_a_directory_opens() {
    let dir = scratch();
    let c = configured(
        &dir,
        SENSORS,
        "sysfs = \"/sys/class/sawbones-generic-dir\"\n",
    );
    // No serial link: nothing is opened, and the sysfs link is only a path.
    assert!(driver_generic(&c, c.driver.as_ref().unwrap(), &clock()).is_ok());
    let admitted = sawbones_mvp_host::readers::admit_driver(c.driver.as_ref().unwrap()).unwrap();
    let plan = generic_plan(&admitted.driver.manifest, &c.endpoint).unwrap();
    assert!(plan.serial.is_none() && !plan.command);
    assert_eq!(
        plan.sysfs,
        Some(PathBuf::from("/sys/class/sawbones-generic-dir"))
    );
}

#[test]
fn regression_534_generic_open_a_sysfs_manifest_without_a_directory_is_refused() {
    let dir = scratch();
    let c = configured(&dir, SENSORS, "");
    let why = refusal(driver_generic(&c, c.driver.as_ref().unwrap(), &clock()));
    assert!(why.contains("no 'sysfs'"), "{why}");
}

#[test]
fn regression_534_generic_open_a_directory_with_no_sysfs_link_is_refused() {
    let dir = scratch();
    let extra = "port = \"/dev/ttyUSB9\"\nsysfs = \"/sys/x\"\n";
    let c = configured(&dir, RADAR, extra);
    let why = refusal(driver_generic(&c, c.driver.as_ref().unwrap(), &clock()));
    assert!(why.contains("declares no sysfs link"), "{why}");
    // A sending serial manifest is refused for that, before the directory.
    let dir2 = scratch();
    let c = configured(&dir2, OWON, extra);
    let why = refusal(driver_generic(&c, c.driver.as_ref().unwrap(), &clock()));
    assert!(why.contains("may only listen on a serial port"), "{why}");
}

#[test]
fn regression_534_generic_open_a_command_link_needs_a_command_table() {
    let dir = scratch();
    let sys = "sysfs = \"/sys/class/sawbones-generic-dir\"\n";
    // The net check's own table is a command table: allowed.
    let c = configured(&dir, NETCHECK, sys);
    let admitted = sawbones_mvp_host::readers::admit_driver(c.driver.as_ref().unwrap()).unwrap();
    let plan = generic_plan(&admitted.driver.manifest, &c.endpoint).unwrap();
    assert!(plan.command);
    assert!(driver_generic(&c, c.driver.as_ref().unwrap(), &clock()).is_ok());
    // The same manifest with an unknown table (no writes, no commands) is not.
    let unknown = NETCHECK.replace("\"safety\": \"passive_net\"", "\"safety\": \"nothing\"");
    assert_ne!(unknown, NETCHECK);
    let dir2 = scratch();
    let c = configured(&dir2, &unknown, sys);
    let why = refusal(driver_generic(&c, c.driver.as_ref().unwrap(), &clock()));
    assert!(why.contains("no command safety table"), "{why}");
    // And with no table at all.
    let none = NETCHECK.replace("\"safety\": \"passive_net\",", "");
    assert_ne!(none, NETCHECK);
    let dir3 = scratch();
    let c = configured(&dir3, &none, sys);
    let why = refusal(driver_generic(&c, c.driver.as_ref().unwrap(), &clock()));
    assert!(why.contains("no command safety table"), "{why}");
}

#[test]
fn regression_534_generic_open_canonical_text_of_the_generic_keys_is_pinned() {
    let text = "[[instrument]]\nid = \"thing\"\nkind = \"acme.scope\"\nsysfs = \"/sys/bus/x/devices/1\"\nport = \"/dev/ttyUSB3\"\nline = \"9600-8N1\"\ndriver = \"drv.thing\"\ndriver_version = \"1.0.0\"\ndriver_exe = \"/opt/e\"\ndriver_exe_sha256 = \"aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa\"\ndriver_manifest = \"/opt/m\"\ndriver_manifest_sha256 = \"bbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbb\"\n";
    let c = config::parse(text).unwrap();
    assert_eq!(
        c.instruments[0].endpoint,
        Endpoint::Generic {
            port: Some(PathBuf::from("/dev/ttyUSB3")),
            line: Some("9600-8N1".to_owned()),
            sysfs: Some(PathBuf::from("/sys/bus/x/devices/1")),
        }
    );
    assert!(c.instruments[0].port_mark.is_none());
    let canon = canonical_with(&c, &[]);
    let tail: Vec<&str> = canon
        .lines()
        .filter(|l| l.starts_with("instrument thing "))
        .collect();
    let at = |key: &str| {
        tail.iter()
            .position(|l| l.contains(&format!(" {key} ")))
            .unwrap()
    };
    // Fixed order, after the driver lines and before the mark.
    assert_eq!(
        &tail[at("port")..],
        [
            "instrument thing port /dev/ttyUSB3",
            "instrument thing line 9600-8N1",
            "instrument thing sysfs /sys/bus/x/devices/1",
            "instrument thing mark none",
        ]
    );
    assert!(at("driver_manifest_sha256") < at("port"));
    // The line defaults to the common one and is written out; the keys only
    // appear when present.
    let only_port = text
        .replace("sysfs = \"/sys/bus/x/devices/1\"\n", "")
        .replace("line = \"9600-8N1\"\n", "");
    let canon = canonical_with(&config::parse(&only_port).unwrap(), &[]);
    assert!(canon.contains("instrument thing port /dev/ttyUSB3\ninstrument thing line 115200-8N1\ninstrument thing mark none\n"));
    assert!(!canon.contains(" sysfs "));
    // Key order in the file does not matter.
    let a = canonical_with(&config::parse(text).unwrap(), &[]);
    let swapped = text.replace(
        "sysfs = \"/sys/bus/x/devices/1\"\nport = \"/dev/ttyUSB3\"\nline = \"9600-8N1\"\n",
        "line = \"9600-8N1\"\nport = \"/dev/ttyUSB3\"\nsysfs = \"/sys/bus/x/devices/1\"\n",
    );
    assert_eq!(a, canonical_with(&config::parse(&swapped).unwrap(), &[]));
}

#[test]
fn regression_534_generic_open_only_the_generic_keys_are_accepted() {
    let base = "[[instrument]]\nid = \"thing\"\nkind = \"acme.scope\"\n";
    let keys = "driver = \"drv.thing\"\ndriver_version = \"1.0.0\"\ndriver_exe = \"/opt/e\"\ndriver_exe_sha256 = \"aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa\"\ndriver_manifest = \"/opt/m\"\ndriver_manifest_sha256 = \"bbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbb\"\n";
    // A line without a port, and a bad path or line, are refused.
    for (extra, want) in [
        ("line = \"9600-8N1\"\n", "goes with 'port'"),
        ("port = \"relative\"\n", "absolute path"),
        ("port = \"/dev/x\"\nline = \"fast\"\n", "115200-8N1"),
        ("sysfs = \"/sys/../x\"\n", "absolute path"),
        ("discover = \"/sys/class/hwmon\"\n", "does not apply"),
        ("mark = \"never\"\nport = \"/dev/x\"\n", "does not apply"),
    ] {
        let m = config::parse(&format!("{base}{extra}{keys}"))
            .expect_err(extra)
            .to_string();
        assert!(m.contains(want), "{extra}: {m}");
    }
}
