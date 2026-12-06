//! The driver conformance suite as a program, for driver authors.
//!
//! ```text
//! saw-driver-conformance --driver <path> --manifest <path>
//!     [--arg <driver argument>]...      e.g. --arg --sim
//!     [--setting <key>=<value>]...      operator settings given at `open`
//!     [--link <name>:<kind>]...         kind: command | sysfs | serial_listen
//!     [--serial-bytes <file>]           bytes fed to every serial_listen link
//! ```
//!
//! Prints one `PASS` or `FAIL` line per check and exits 0 only if every check
//! passed (1 if one failed, 2 for a usage error). Limits: the program can only
//! offer links that need no device. With no `--link` the driver is offered none (a driver that only computes). `command` is a
//! command link with no program allowed (every run is refused); `sysfs` is a
//! temporary directory holding every attribute the manifest lists, each
//! empty; `serial_listen` reads the bytes of `--serial-bytes` once (empty if
//! not given). A writable `serial` link cannot be scripted from here, so a
//! driver that needs one is run with its own simulation flag (`--arg --sim`)
//! or through the library (`sawbones_driver_host::conformance::run`) with a
//! scripted link. The driver runs as a plain child with an empty environment.

use std::io;
use std::path::PathBuf;
use std::process::ExitCode;
use std::time::Duration;

use sawbones_driver_host::conformance::{run, Rig};
use sawbones_driver_host::{CommandLink, HostLink, ScriptedExec, SysfsLink};
use sawbones_driver_protocol::Manifest;
use sawbones_instrument::ListenLink;

/// A listen link that yields its bytes once and then nothing.
struct Bytes(Vec<u8>);

impl ListenLink for Bytes {
    fn read(&mut self, buf: &mut [u8], _timeout: Duration) -> io::Result<usize> {
        let n = self.0.len().min(buf.len());
        buf[..n].copy_from_slice(&self.0[..n]);
        self.0.drain(..n);
        Ok(n)
    }
}

fn usage(why: &str) -> ExitCode {
    eprintln!("saw-driver-conformance: {why}");
    eprintln!(
        "usage: saw-driver-conformance --driver <path> --manifest <path> [--arg A]... \
         [--setting K=V]... [--link NAME:KIND]... [--serial-bytes FILE]"
    );
    ExitCode::from(2)
}

fn main() -> ExitCode {
    let mut driver: Option<PathBuf> = None;
    let mut manifest: Option<PathBuf> = None;
    let mut serial_bytes: Option<PathBuf> = None;
    let mut driver_args: Vec<String> = Vec::new();
    let mut settings: Vec<(String, String)> = Vec::new();
    let mut links: Vec<(String, String)> = Vec::new();
    let mut args = std::env::args().skip(1);
    while let Some(a) = args.next() {
        let Some(value) = args.next() else {
            return usage(&format!("{a} needs a value"));
        };
        match a.as_str() {
            "--driver" => driver = Some(PathBuf::from(value)),
            "--manifest" => manifest = Some(PathBuf::from(value)),
            "--serial-bytes" => serial_bytes = Some(PathBuf::from(value)),
            "--arg" => driver_args.push(value),
            "--setting" => match value.split_once('=') {
                Some((k, v)) => settings.push((k.to_owned(), v.to_owned())),
                None => return usage("--setting wants key=value"),
            },
            "--link" => match value.split_once(':') {
                Some((n, k)) => links.push((n.to_owned(), k.to_owned())),
                None => return usage("--link wants name:kind"),
            },
            _ => return usage(&format!("unknown argument {a}")),
        }
    }
    let (Some(driver), Some(manifest_path)) = (driver, manifest) else {
        return usage("--driver and --manifest are required");
    };
    let manifest_bytes = match std::fs::read(&manifest_path) {
        Ok(b) => b,
        Err(e) => return usage(&format!("cannot read the manifest: {e}")),
    };
    let serial = match serial_bytes.map(std::fs::read).transpose() {
        Ok(b) => b.unwrap_or_default(),
        Err(e) => return usage(&format!("cannot read the serial bytes: {e}")),
    };
    let temp = std::env::temp_dir().join(format!("saw-conformance-sysfs-{}", std::process::id()));
    let mut rig = Rig::new();
    for a in driver_args {
        rig = rig.arg(&a);
    }
    for (k, v) in &settings {
        rig = rig.setting(k, v);
    }
    for (name, kind) in &links {
        let link = match kind.as_str() {
            "serial_listen" => HostLink::Listen(Box::new(Bytes(serial.clone()))),
            "command" => HostLink::Command(CommandLink::new(ScriptedExec::new())),
            "sysfs" => {
                let attrs = Manifest::parse(&manifest_bytes)
                    .map(|m| m.sysfs)
                    .unwrap_or_default();
                for attr in attrs {
                    let path = temp.join(&attr);
                    if let Some(parent) = path.parent() {
                        let _ = std::fs::create_dir_all(parent);
                    }
                    let _ = std::fs::write(path, b"");
                }
                HostLink::Sysfs(SysfsLink::tree(&temp))
            }
            other => return usage(&format!("unknown link kind {other}")),
        };
        rig = rig.link(name, link);
    }
    let report = run(&driver, &manifest_bytes, rig);
    let _ = std::fs::remove_dir_all(&temp);
    println!("{report}");
    if report.all_passed() {
        ExitCode::SUCCESS
    } else {
        ExitCode::from(1)
    }
}
