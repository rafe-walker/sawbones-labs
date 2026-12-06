//! The passive network-check driver (#534, step 8) under the daemon's
//! supervisor: the real driver code in its own process behind
//! `saw-driver-launch`, both sandbox stages, the real `sysfs` link broker on
//! an interface directory, and the real `command` link broker with a scripted
//! `ethtool` behind it (no process is started, no frame is sent). Every value
//! here is synthetic.
#![cfg(target_os = "linux")]

use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU32, Ordering};
use std::sync::Arc;
use std::time::Duration;

use saw_driver_netcheck::{ETHTOOL_LINK, MANIFEST, NET_LINK};
use sawbones_driver_host::{
    sha256_hex, Admission, AdmittedDriver, CommandLink, CommandTable, ExecOutput, HostLink, Limits,
    LinkSet, RemoteConfig, RemoteInstrument, RemoteState, ScriptedExec, SpawnSpec, SysfsLink,
};
use sawbones_instrument::{HealthState, Instrument, InstrumentKind};
use sawbones_reading::{Ident, Observation};

const DRIVER: &str = env!("CARGO_BIN_EXE_netcheck-under-test");
const LAUNCHER: &str = env!("CARGO_BIN_EXE_saw-driver-launch");

const STATS: &str = "NIC statistics:\n     rx_packets: 1000\n     tx_packets: 900\n     rx_bytes: 123456\n     tx_bytes: 654321\n     rx_crc_errors: 3\n     vendor_secret_counter: 7\n     rx_queue_0_packets: 500\n";

struct TempDir(PathBuf);

impl TempDir {
    fn new() -> Self {
        static N: AtomicU32 = AtomicU32::new(0);
        let dir = std::env::temp_dir().join(format!(
            "saw-net-{}-{}",
            std::process::id(),
            N.fetch_add(1, Ordering::Relaxed)
        ));
        std::fs::create_dir_all(&dir).unwrap();
        TempDir(dir)
    }

    fn path(&self) -> &Path {
        &self.0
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
            name: "netcheck.passive".into(),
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

fn eth0(dir: &TempDir) {
    let d = dir.path().join("net/eth0");
    std::fs::create_dir_all(&d).unwrap();
    for (name, text) in [
        ("operstate", "up\n"),
        ("carrier", "1\n"),
        ("speed", "1000\n"),
        ("duplex", "full\n"),
    ] {
        std::fs::write(d.join(name), text).unwrap();
    }
}

fn rig(
    args: &[&str],
    exec: ScriptedExec,
    with_links: bool,
    fill: impl FnOnce(&TempDir),
) -> (TempDir, RemoteInstrument) {
    let dir = TempDir::new();
    fill(&dir);
    let work = dir.path().join("work");
    std::fs::create_dir_all(&work).unwrap();
    let links = if with_links {
        LinkSet::new()
            .with(
                NET_LINK,
                HostLink::Sysfs(SysfsLink::new(dir.path().join("net/eth0"))),
            )
            .with(
                ETHTOOL_LINK,
                HostLink::Command(
                    CommandLink::new(exec)
                        .program("ethtool", "/usr/sbin/ethtool")
                        .fixed("interface", "eth0"),
                ),
            )
    } else {
        LinkSet::new()
    };
    let mut config = RemoteConfig::new(
        Ident::new("net").unwrap(),
        InstrumentKind::NetworkCheck,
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
    config.write_check = Box::new(CommandTable::passive_net().unwrap());
    config.settings.insert("interface".into(), "eth0".into());
    config.settings.insert("endpoint".into(), "lan".into());
    let inst = RemoteInstrument::new(config).unwrap();
    (dir, inst)
}

fn scripted() -> ScriptedExec {
    ScriptedExec::new().always(
        |a| a == ["-S", "eth0"],
        Ok(ExecOutput::ok(STATS.as_bytes().to_vec())),
    )
}

fn find<'a>(obs: &'a [Observation], channel: &str) -> &'a Observation {
    obs.iter()
        .find(|o| o.source_id.as_str() == format!("net/{channel}"))
        .unwrap_or_else(|| {
            panic!(
                "no {channel} in {:?}",
                obs.iter().map(|o| o.source_id.as_str()).collect::<Vec<_>>()
            )
        })
}

#[test]
fn the_link_and_the_counters_are_read_and_only_the_statistics_read_is_run() {
    let exec = scripted();
    let (_dir, mut inst) = rig(&[], exec.clone(), true, eth0);
    let id = inst.identify().unwrap();
    assert_eq!(id.kind, InstrumentKind::NetworkCheck);
    assert_eq!(id.endpoint, "lan");
    assert_eq!(inst.state(), RemoteState::Serving);
    let obs = inst.poll().unwrap();
    assert_eq!(find(&obs, "link_speed").value.text(), "1000");
    assert_eq!(find(&obs, "carrier").value.text(), "1");
    assert_eq!(find(&obs, "rx_packets").value.text(), "1000");
    assert_eq!(find(&obs, "rx_crc_errors").value.text(), "3");
    // A counter off the list is dropped and counted, not served.
    assert!(obs
        .iter()
        .all(|o| !o.source_id.as_str().contains("vendor_secret")));
    assert_eq!(find(&obs, "counters_dropped").value.text(), "0");
    assert_eq!(inst.health().state, HealthState::Ok);
    let stats = inst.stats();
    assert_eq!((stats.refused_writes, stats.dropped_observations), (0, 0));
    // The only thing ever run: ethtool -S on the daemon's own interface.
    let calls = exec.calls();
    assert!(!calls.is_empty());
    for c in calls {
        assert_eq!(c.program, PathBuf::from("/usr/sbin/ethtool"));
        assert_eq!(c.argv, ["-S", "eth0"]);
    }
}

#[test]
fn an_interface_that_does_not_exist_is_absent() {
    let (_dir, mut inst) = rig(&[], scripted(), true, |d| {
        std::fs::create_dir_all(d.path().join("net/eth0")).unwrap();
    });
    assert!(inst.identify().is_err());
}

#[test]
fn a_tool_that_fails_still_leaves_the_link_state() {
    let exec = ScriptedExec::new().always(
        |_| true,
        Ok(ExecOutput::failed(b"ethtool: not found".to_vec())),
    );
    let (_dir, mut inst) = rig(&[], exec, true, eth0);
    inst.identify().unwrap();
    let obs = inst.poll().unwrap();
    assert_eq!(find(&obs, "link_speed").value.text(), "1000");
    assert!(obs.iter().all(|o| o.source_id.as_str() != "net/rx_packets"));
}

#[test]
fn the_sim_interface_runs_with_no_link_at_all() {
    let (_dir, mut inst) = rig(&["--sim"], ScriptedExec::new(), false, |_| {});
    inst.identify().unwrap();
    let obs = inst.poll().unwrap();
    assert_eq!(find(&obs, "link_speed").value.text(), "1000");
    assert_eq!(find(&obs, "rx_packets").value.text(), "1000");
    assert_eq!(inst.stats().dropped_observations, 0);
}

#[test]
fn regression_534_the_network_check_driver_runs_nothing_but_the_statistics_read() {
    // The manifest names one command and the table allows one shape: with a
    // script that would answer anything, every call that reached the program
    // is `-S eth0`, and no option that sends a frame or changes a setting
    // ever appears.
    let exec = ScriptedExec::new().always(|_| true, Ok(ExecOutput::ok(STATS.as_bytes().to_vec())));
    let (_dir, mut inst) = rig(&[], exec.clone(), true, eth0);
    inst.identify().unwrap();
    for _ in 0..3 {
        inst.poll().unwrap();
    }
    for c in exec.calls() {
        assert_eq!(c.argv, ["-S", "eth0"], "{:?}", c.argv);
        for bad in [
            "--cable-test",
            "--cable-test-tdr",
            "-t",
            "-s",
            "-r",
            "-A",
            "-K",
            "-G",
        ] {
            assert!(!c.argv.iter().any(|w| w == bad), "{:?}", c.argv);
        }
    }
    assert_eq!(inst.stats().refused_writes, 0);
}
