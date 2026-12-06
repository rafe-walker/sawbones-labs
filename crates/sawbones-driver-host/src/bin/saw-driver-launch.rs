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

/// `close_range(2)`: the same number on every architecture (Linux 5.9).
#[cfg(target_os = "linux")]
const SYS_CLOSE_RANGE: libc::c_long = 436;

/// Closes every descriptor from 3 up except `keep` (the driver's executable,
/// which is opened close-on-exec and so goes at the exec). A driver in any
/// language then starts with only 0, 1 and 2 (#586): the sandbox's report of
/// leaked descriptors is a backstop, and a Rust driver's stage 2 makes them
/// inert, but a program in another language is not bound by that.
///
/// Returns false if the kernel refused (before 5.9, or a seccomp filter on
/// the unit): the start goes on, and stage 1 reports what is still open.
#[cfg(target_os = "linux")]
fn close_inherited(keep: Option<i32>) -> bool {
    let close = |first: u32, last: u32| -> bool {
        // SAFETY: close_range takes three integers and no pointer; it closes
        // only descriptors of this single-threaded process.
        let r = unsafe { libc::syscall(SYS_CLOSE_RANGE, first, last, 0u32) };
        r == 0
    };
    match keep.and_then(|k| u32::try_from(k).ok()).filter(|k| *k >= 3) {
        None => close(3, u32::MAX),
        Some(k) => (k == 3 || close(3, k - 1)) && close(k + 1, u32::MAX),
    }
}

/// Exit code for a launcher failure (EX_SOFTWARE).
const FAIL: u8 = 70;
// One code per step, so the spawner's journal (which sees only the exit
// status, not stderr) says where a start failed.
const FAIL_OPEN: u8 = 71;
const FAIL_CGROUP: u8 = 72;
// 73 (the check after the drop), 76 to 78 (one per call) and 79 (clearing
// the inherited capabilities) come from
// `launch::DropError::exit_code`.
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
        if !close_inherited(Some(fd.as_raw_fd())) {
            eprintln!("saw-driver-launch: close_range was refused; inherited descriptors are only reported");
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
            // 79 capabilities, 76 setgroups, 77 setgid, 78 setuid, 73 the check after.
            let code = e.exit_code();
            return ExitCode::from(code);
        }
        Some(fd)
    } else {
        None
    };
    // Without a user switch the executable (an inherited descriptor, named
    // by `--exec`) is opened here, before the others are closed.
    let fd = match fd {
        Some(fd) => fd,
        None => match opened(path) {
            Ok(fd) => {
                if !close_inherited(Some(fd.as_raw_fd())) {
                    eprintln!(
                        "saw-driver-launch: close_range was refused; inherited descriptors are only reported"
                    );
                }
                fd
            }
            Err(e) => {
                eprintln!("saw-driver-launch: cannot open the executable: {e}");
                return ExitCode::from(FAIL_OPEN);
            }
        },
    };
    // Stage 1; the executable's own descriptor is not reported.
    match sawbones_driver_host::sandbox::apply_stage1_listed(listed) {
        Ok(mut leaked) => {
            leaked.retain(|n| i64::from(*n) != i64::from(fd.as_raw_fd()));
            if !leaked.is_empty() {
                eprintln!("saw-driver-launch: descriptors {leaked:?} are open and inherited");
            }
        }
        Err(e) => {
            eprintln!("saw-driver-launch: sandbox: {e}");
            return ExitCode::from(FAIL_SANDBOX);
        }
    }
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
