//! The driver conformance suite (#534) run against every first-party driver
//! and against deliberately bad sim behaviours. The drivers are the
//! `*-under-test` binaries of this package (the real driver code, built here
//! because cargo gives a test only its own package's binaries), started as
//! plain children in their `--sim` mode: no device, no sandbox launcher.
#![cfg(target_os = "linux")]

use std::path::Path;

use sawbones_driver_host::conformance::{run, Report, Rig, CHECK_NAMES};
use sawbones_driver_host::simkit::SIM_MANIFEST;
use sawbones_driver_host::HostLink;
use sawbones_instrument::ScriptedLink;

const SIM: &str = env!("CARGO_BIN_EXE_saw-driver-sim");

fn assert_conforms(report: &Report) {
    assert_eq!(report.checks.len(), CHECK_NAMES.len());
    assert!(report.all_passed(), "{report}");
}

fn first_party(bin: &str, manifest: &str, rig: Rig) -> Report {
    run(Path::new(bin), manifest.as_bytes(), rig.arg("--sim"))
}

#[test]
fn regression_534_conformance_owon_xdm() {
    let report = first_party(
        env!("CARGO_BIN_EXE_owon-xdm-under-test"),
        saw_driver_owon_xdm::MANIFEST,
        Rig::new(),
    );
    assert_conforms(&report);
}

#[test]
fn regression_534_conformance_sysfs_sensors() {
    let report = first_party(
        env!("CARGO_BIN_EXE_sysfs-sensors-under-test"),
        saw_driver_sysfs_sensors::MANIFEST,
        Rig::new().setting("family", "km003c"),
    );
    assert_conforms(&report);
}

#[test]
fn regression_534_conformance_ld2410() {
    let report = first_party(
        env!("CARGO_BIN_EXE_ld2410-under-test"),
        saw_driver_ld2410::MANIFEST,
        Rig::new(),
    );
    assert_conforms(&report);
}

#[test]
fn regression_534_conformance_serial_tap() {
    let report = first_party(
        env!("CARGO_BIN_EXE_serial-tap-under-test"),
        saw_driver_serial_tap::MANIFEST,
        Rig::new(),
    );
    assert_conforms(&report);
}

#[test]
fn regression_534_conformance_pinecil() {
    let report = first_party(
        env!("CARGO_BIN_EXE_pinecil-under-test"),
        saw_driver_pinecil::MANIFEST,
        Rig::new().setting("address", "00:00:5E:00:53:01"),
    );
    assert_conforms(&report);
}

#[test]
fn regression_534_conformance_netcheck() {
    let report = first_party(
        env!("CARGO_BIN_EXE_netcheck-under-test"),
        saw_driver_netcheck::MANIFEST,
        Rig::new().setting("interface", "eth0"),
    );
    assert_conforms(&report);
}

#[test]
fn regression_534_conformance_brain() {
    let report = first_party(
        env!("CARGO_BIN_EXE_brain-under-test"),
        saw_driver_brain::MANIFEST,
        Rig::new(),
    );
    assert_conforms(&report);
}

#[test]
fn regression_534_conformance_sim_driver() {
    let report = run(Path::new(SIM), SIM_MANIFEST.as_bytes(), Rig::new());
    assert_conforms(&report);
}

fn sim_with(mode: &str, rig: Rig) -> Report {
    run(
        Path::new(SIM),
        SIM_MANIFEST.as_bytes(),
        rig.arg("--mode").arg(mode),
    )
}

/// The suite must say which check caught it, and the handshake before it must
/// still have passed (so the failure is the violation, not a broken rig).
fn assert_caught(report: &Report, check: &str) {
    assert!(!report.all_passed(), "{report}");
    assert!(!report.passed(check), "{check} passed:\n{report}");
    assert!(report.passed("handshake_hello"), "{report}");
}

#[test]
fn regression_534_conformance_catches_an_out_of_range_observation() {
    let report = sim_with("bad_observation", Rig::new());
    assert_caught(&report, "channels_declared");
}

#[test]
fn regression_534_conformance_catches_a_manifest_that_is_not_the_file() {
    let report = sim_with("wrong_manifest", Rig::new());
    assert_caught(&report, "handshake_manifest");
}

#[test]
fn regression_534_conformance_catches_a_write_outside_an_invoke() {
    let link = HostLink::Serial(Box::new(ScriptedLink::new(Vec::new())));
    let report = sim_with("unsolicited_write", Rig::new().link("port", link));
    assert_caught(&report, "link_ops_declared");
}

#[test]
fn regression_534_conformance_catches_an_oversized_frame() {
    let report = sim_with("oversized", Rig::new());
    assert_caught(&report, "stdout_framed");
}

#[test]
fn regression_534_conformance_catches_a_missing_second_sandbox_stage() {
    let report = sim_with("no_stage2", Rig::new());
    assert_caught(&report, "stage2_sandbox");
}

#[test]
fn regression_534_conformance_catches_a_poll_that_never_answers() {
    let report = sim_with("hang", Rig::new());
    assert_caught(&report, "poll_deadline");
}

#[test]
fn regression_534_conformance_fails_a_driver_that_is_not_there() {
    let report = run(
        Path::new("/nonexistent/saw-driver"),
        SIM_MANIFEST.as_bytes(),
        Rig::new(),
    );
    assert!(!report.passed("driver_starts"), "{report}");
    assert!(!report.all_passed());
}
