//! The first-power configuration in `deploy/brain/saw.toml.first-power` is
//! what the owner copies to the brain. It must parse once the six driver
//! lines from `deploy/brain/install-drivers.sh` are pasted in, with the
//! driver paths that script installs to. (Without the lines, the Pi build of
//! `sawd` refuses the meter when it builds the reader: it has no in-process
//! meter.)

use sawbones_mvp_host::{config, daemon_config};

const FIRST_POWER: &str = include_str!("../../../deploy/brain/saw.toml.first-power");

/// The lines install-drivers.sh prints for the meter, with made-up hashes of
/// the right shape.
const DRIVER_LINES: &str = r#"driver = "owon.xdm"
driver_version = "0.1.0"
driver_exe = "/usr/local/lib/sawbones/drivers/owon.xdm/0.1.0/saw-driver-owon-xdm"
driver_exe_sha256 = "93ce3a2ee0e45d51053d663adb3da3019a110b0f131d6fe7d0e308d33ca8197e"
driver_manifest = "/usr/local/lib/sawbones/drivers/owon.xdm/0.1.0/manifest.json"
driver_manifest_sha256 = "8eec229ed32d59b18a7b4fcf8eff6182ca798516507cec14138fbcacc2b00020"
"#;

#[test]
fn the_first_power_config_parses_with_the_driver_lines() {
    let text = format!("{FIRST_POWER}{DRIVER_LINES}");
    let host = config::parse(&text).expect("host part of saw.toml.first-power");
    assert_eq!(host.instruments.len(), 1);
    let d = daemon_config::parse(&text).expect("daemon part of saw.toml.first-power");
    assert_eq!(d.principals.len(), 1);
}

#[test]
fn the_driver_paths_match_install_drivers() {
    let script = include_str!("../../../deploy/brain/install-drivers.sh");
    assert!(script.contains("DRIVERS_ROOT=/usr/local/lib/sawbones/drivers"));
    assert!(DRIVER_LINES.contains("/usr/local/lib/sawbones/drivers/owon.xdm/0.1.0/"));
}
