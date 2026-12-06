//! The launcher: applies stage 1 of the driver sandbox to itself, then
//! executes the driver from the sealed copy the daemon made.
//!
//! `saw-driver-launch --exec /proc/<daemon pid>/fd/<n> --name <argv0>
//!   [--uid U --gid G] [--cgroup-leaf NAME] [-- args]`
//!
//! With `--uid` and `--gid` (given only by the root spawner, #534 step 2a) the
//! launcher runs as root: it opens the executable first, waits until it is in
//! its cgroup (`--cgroup-leaf`), then drops every supplementary group, the
//! group and the user, checks that it really did, and only then applies stage
//! 1. Without them it stays the user it is (CI, tests, the direct mode).
//!
//! The daemon cannot run code between `fork` and `exec` (the workspace
//! forbids `unsafe`, so no `pre_exec`), so the sandbox is applied by this
//! small program, which then replaces itself with the driver. The driver is
//! opened through the daemon's memory file, never by a path on disk.

use std::ffi::OsString;
use std::os::fd::AsRawFd;
use std::process::ExitCode;

/// Exit code for a launcher failure (EX_SOFTWARE).
const FAIL: u8 = 70;
// One code per step, so the spawner's journal (which sees only the exit
// status, not stderr) says where a start failed.
const FAIL_OPEN: u8 = 71;
const FAIL_CGROUP: u8 = 72;
const FAIL_DROP: u8 = 73;
const FAIL_SANDBOX: u8 = 74;
const FAIL_EXEC: u8 = 75;

#[cfg(target_os = "linux")]
fn main() -> ExitCode {
    use std::os::unix::process::CommandExt;

    use rustix::fs::{Mode, OFlags};

    let mut args = std::env::args_os().skip(1);
    let mut exec: Option<OsString> = None;
    let mut name: Option<OsString> = None;
    let mut uid: Option<u32> = None;
    let mut gid: Option<u32> = None;
    let mut leaf: Option<String> = None;
    let mut rest: Vec<OsString> = Vec::new();
    while let Some(a) = args.next() {
        match a.to_str() {
            Some("--exec") => exec = args.next(),
            Some("--name") => name = args.next(),
            Some("--uid") => uid = args.next().and_then(|v| v.to_str()?.parse().ok()),
            Some("--gid") => gid = args.next().and_then(|v| v.to_str()?.parse().ok()),
            Some("--cgroup-leaf") => leaf = args.next().and_then(|v| v.into_string().ok()),
            Some("--") => {
                rest.extend(args.by_ref());
            }
            _ => {
                eprintln!("saw-driver-launch: unexpected argument");
                return ExitCode::from(FAIL);
            }
        }
    }
    let (Some(exec), Some(name)) = (exec, name) else {
        eprintln!("saw-driver-launch: --exec and --name are required");
        return ExitCode::from(FAIL);
    };
    // Only the daemon's sealed memory file, never a file on disk.
    let Some(path) = exec.to_str().filter(|p| p.starts_with("/proc/")) else {
        eprintln!("saw-driver-launch: --exec must be a /proc/<pid>/fd/<n> path");
        return ExitCode::from(FAIL);
    };
    let switch = match (uid, gid) {
        (None, None) => None,
        (Some(u), Some(g)) if u != 0 && g != 0 => Some((u, g)),
        _ => {
            eprintln!("saw-driver-launch: --uid and --gid go together and are not root");
            return ExitCode::from(FAIL);
        }
    };
    let opened =
        |path: &str| rustix::fs::open(path, OFlags::RDONLY | OFlags::CLOEXEC, Mode::empty());
    let mut listed: Option<Vec<u32>> = None;
    let fd = if let Some((u, g)) = switch {
        // The executable is the spawner's memory file, which only root may
        // open: do it before the user changes.
        let fd = match opened(path) {
            Ok(fd) => fd,
            Err(e) => {
                eprintln!("saw-driver-launch: cannot open the executable: {e}");
                return ExitCode::from(FAIL_OPEN);
            }
        };
        if let Some(leaf) = &leaf {
            if !sawbones_driver_host::launch::wait_for_cgroup(leaf) {
                eprintln!("saw-driver-launch: not in the cgroup in time");
                return ExitCode::from(FAIL_CGROUP);
            }
        }
        // Listed as root, before the switch: afterwards /proc/self/fd is
        // root's and the driver user cannot read it.
        listed = match sawbones_driver_host::sandbox::extra_descriptors() {
            Ok(l) => Some(l),
            Err(e) => {
                eprintln!("saw-driver-launch: sandbox: {e}");
                return ExitCode::from(FAIL_SANDBOX);
            }
        };
        if let Err(e) = sawbones_driver_host::launch::drop_to(u, g) {
            eprintln!("saw-driver-launch: cannot drop privileges: {e}");
            // 76 setgroups, 77 setgid, 78 setuid, 73 the check after.
            let code = if e.starts_with("setgroups") {
                76
            } else if e.starts_with("setgid") {
                77
            } else if e.starts_with("setuid") {
                78
            } else {
                FAIL_DROP
            };
            return ExitCode::from(code);
        }
        Some(fd)
    } else {
        None
    };
    // Stage 1; without a user switch the executable is opened after it, so
    // it is not among the descriptors it reports.
    match sawbones_driver_host::sandbox::apply_stage1_listed(listed) {
        Ok(mut leaked) => {
            if let Some(fd) = &fd {
                leaked.retain(|n| i64::from(*n) != i64::from(fd.as_raw_fd()));
            }
            if !leaked.is_empty() {
                eprintln!("saw-driver-launch: descriptors {leaked:?} are open and inherited");
            }
        }
        Err(e) => {
            eprintln!("saw-driver-launch: sandbox: {e}");
            return ExitCode::from(FAIL_SANDBOX);
        }
    }
    let fd = match fd {
        Some(fd) => fd,
        None => match opened(path) {
            Ok(fd) => fd,
            Err(e) => {
                eprintln!("saw-driver-launch: cannot open the executable: {e}");
                return ExitCode::from(FAIL_OPEN);
            }
        },
    };
    let target = format!("/proc/self/fd/{}", fd.as_raw_fd());
    let error = std::process::Command::new(target)
        .arg0(name)
        .args(rest)
        .exec();
    eprintln!("saw-driver-launch: exec failed: {error}");
    ExitCode::from(FAIL_EXEC)
}

#[cfg(not(target_os = "linux"))]
fn main() -> ExitCode {
    eprintln!("saw-driver-launch: drivers run on Linux only");
    ExitCode::from(FAIL)
}
