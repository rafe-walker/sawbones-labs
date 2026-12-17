//! The root spawner service (#534, step 2a; contract section 7, item 6).
//!
//! ```text
//! saw-driver-spawn --socket PATH --daemon-user NAME --driver-user NAME
//!                  --launcher PATH [--work-dir DIR] [--cgroup-root auto|PATH]
//!                  [--max-children N] [--same-user-for-tests]
//! ```
//!
//! Runs as root under `deploy/brain/saw-driver-spawn.service`. Listens on a
//! Unix socket that only the daemon's user can reach, and starts sealed
//! executables the daemon hands it as the fixed user `--driver-user` and
//! nothing else. All the logic is in `sawbones_driver_host::spawner`.
//!
//! `--same-user-for-tests` runs drivers as the user the spawner already is,
//! with no cgroup; it is refused when the spawner is root.

use std::os::unix::fs::{FileTypeExt, PermissionsExt};
use std::os::unix::net::UnixListener;
use std::path::PathBuf;
use std::process::ExitCode;
use std::sync::Arc;

use sawbones_driver_host::spawner::{
    lookup_user, serve_connection, Ceiling, Live, RunAs, SpawnerConfig,
};
use sawbones_telemetry::{Event, Level};

/// Writes one `saw1` line (comp `spawner`) through the telemetry crate.
fn log(level: Level, ev: &str, reason: &str) {
    let line = Event::new(level, "spawner", ev)
        .field("reason", reason)
        .line();
    sawbones_telemetry::emit_line(sawbones_telemetry::global_filter(), &line);
}

/// The `ev=ready` line: each item of `/proc/self/status` the launcher
/// inherits (`Uid`, `Cap*`, `NoNewPrivs`, `SecBits`) is its own field, so no
/// one value is cut by the 160-byte bound. Numbers only.
fn ready_line(status: &str) -> String {
    let mut e = Event::new(Level::Info, "spawner", "ready");
    for l in status.lines() {
        let Some((name, rest)) = l.split_once(':') else {
            continue;
        };
        let key = match name {
            "Uid" => "uid",
            "CapInh" => "cap_inh",
            "CapPrm" => "cap_prm",
            "CapEff" => "cap_eff",
            "CapBnd" => "cap_bnd",
            "CapAmb" => "cap_amb",
            "NoNewPrivs" => "no_new_privs",
            "SecBits" => "secbits",
            _ => continue,
        };
        e = e.field(key, rest.split_whitespace().collect::<Vec<_>>().join(" "));
    }
    e.line()
}

fn emit(line: &str) {
    sawbones_telemetry::emit_line(sawbones_telemetry::global_filter(), line);
}

fn fail(msg: &str) -> ExitCode {
    log(Level::Error, "start.failed", msg);
    ExitCode::from(2)
}

/// The cgroup this process is in, minus its last component: the directory
/// systemd delegated to the service, in which each driver gets a child.
fn auto_cgroup_root() -> Option<PathBuf> {
    let text = std::fs::read_to_string("/proc/self/cgroup").ok()?;
    let path = text.lines().find_map(|l| l.strip_prefix("0::"))?.trim();
    let parent = path.rsplit_once('/')?.0;
    Some(PathBuf::from("/sys/fs/cgroup").join(parent.trim_start_matches('/')))
}

fn main() -> ExitCode {
    let mut socket: Option<PathBuf> = None;
    let mut daemon_user: Option<String> = None;
    let mut driver_user: Option<String> = None;
    let mut launcher: Option<PathBuf> = None;
    let mut work_dir = PathBuf::from("/run/saw-driver-spawn/empty");
    let mut cgroup: Option<String> = None;
    let mut max_children = 16usize;
    let mut same_user = false;
    let mut args = std::env::args().skip(1);
    while let Some(a) = args.next() {
        let mut value = || args.next();
        match a.as_str() {
            "--socket" => socket = value().map(PathBuf::from),
            "--daemon-user" => daemon_user = value(),
            "--driver-user" => driver_user = value(),
            "--launcher" => launcher = value().map(PathBuf::from),
            "--work-dir" => work_dir = value().map(PathBuf::from).unwrap_or_default(),
            "--cgroup-root" => cgroup = value(),
            "--max-children" => max_children = value().and_then(|v| v.parse().ok()).unwrap_or(0),
            "--same-user-for-tests" => same_user = true,
            _ => return fail("unknown argument"),
        }
    }
    let (Some(socket), Some(daemon_user), Some(launcher)) = (socket, daemon_user, launcher) else {
        return fail("--socket, --daemon-user and --launcher are required");
    };
    let is_root = rustix::process::geteuid().is_root();
    if same_user && is_root {
        return fail("--same-user-for-tests is refused when running as root");
    }
    if !same_user && !is_root {
        return fail("must run as root (the user switch needs it)");
    }
    let passwd = std::fs::read_to_string("/etc/passwd").unwrap_or_default();
    let Some((daemon_uid, _)) = lookup_user(&passwd, &daemon_user) else {
        return fail("the daemon's user does not exist");
    };
    let (run_as, cgroup_root) = if same_user {
        (None, None)
    } else {
        let Some(name) = driver_user else {
            return fail("--driver-user is required");
        };
        let Some((uid, gid)) = lookup_user(&passwd, &name) else {
            return fail("the driver user does not exist");
        };
        let root = match cgroup.as_deref() {
            Some("auto") | None => auto_cgroup_root(),
            Some(p) => Some(PathBuf::from(p)),
        };
        let Some(root) = root else {
            return fail("no cgroup to put drivers in");
        };
        // Children get memory, pids and cpu limits; the controllers must be
        // on for the group they are made in. Needs a delegated cgroup.
        if std::fs::write(root.join("cgroup.subtree_control"), "+memory +pids +cpu").is_err() {
            return fail("cannot enable the cgroup controllers (is the cgroup delegated?)");
        }
        (Some(RunAs { uid, gid }), Some(root))
    };
    let config = SpawnerConfig {
        allowed_uid: daemon_uid,
        run_as,
        launcher,
        work_dir,
        cgroup_root,
        ceiling: Ceiling::default(),
        max_children,
    };
    if let Err(why) = config.validate() {
        return fail(&why);
    }
    // Every driver starts in this folder: say now if it is missing.
    if let Err(why) = sawbones_driver_host::spawner::check_work_dir(&config.work_dir) {
        return fail(why);
    }
    // A spawner that crashed left its driver groups behind: kill and remove
    // them now, before the first connection (#586).
    if let Some(root) = &config.cgroup_root {
        let n = sawbones_driver_host::spawner::clean_stale_groups(root);
        if n > 0 {
            let line = Event::new(Level::Info, "spawner", "stale.cleaned")
                .field("n", n)
                .field(
                    "reason",
                    format!("removed {n} stale driver cgroup(s) left by an earlier run"),
                )
                .line();
            sawbones_telemetry::emit_line(sawbones_telemetry::global_filter(), &line);
        }
    }
    // Our own supplementary groups go before any thread starts: every
    // thread, and the launcher it starts, begins with none.
    if is_root && rustix::thread::set_thread_groups(&[]).is_err() {
        return fail("cannot drop supplementary groups");
    }
    // A stale socket of ours is replaced; anything else in the way is not.
    if let Ok(meta) = std::fs::symlink_metadata(&socket) {
        if meta.file_type().is_socket() {
            let _ = std::fs::remove_file(&socket);
        } else {
            return fail("the socket path is taken by something that is not a socket");
        }
    }
    // Made 0600 and root's; handed to the daemon's user below.
    rustix::process::umask(rustix::fs::Mode::from_raw_mode(0o177));
    let listener = match UnixListener::bind(&socket) {
        Ok(l) => l,
        Err(e) => return fail(&format!("cannot bind the socket: {e}")),
    };
    if is_root {
        let uid = rustix::process::Uid::from_raw(daemon_uid);
        if rustix::fs::chown(&socket, Some(uid), None).is_err() {
            return fail("cannot hand the socket to the daemon's user");
        }
    }
    let _ = std::fs::set_permissions(&socket, std::fs::Permissions::from_mode(0o600));
    let config = Arc::new(config);
    let live = Arc::new(Live::default());
    // Numbers only: what the launcher inherits, for the operator.
    let me = std::fs::read_to_string("/proc/self/status").unwrap_or_default();
    emit(&ready_line(&me));
    for conn in listener.incoming() {
        let Ok(conn) = conn else { continue };
        let (config, live) = (Arc::clone(&config), Arc::clone(&live));
        // One thread per connection, which is also the thread that starts the
        // process, so the launcher's parent-death signal follows it. A thread
        // that cannot be made drops the connection.
        let _ = std::thread::Builder::new()
            .name("saw-spawn-conn".into())
            .spawn(move || serve_connection(conn, &config, &live));
    }
    ExitCode::SUCCESS
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_ready_line_has_one_field_per_status_item() {
        let status = "Name:\tx\nUid:\t990\t990\t990\t990\nCapInh:\t0000000000000000\n\
                      CapPrm:\t0000000000000001\nCapEff:\t0000000000000001\n\
                      CapBnd:\t000001ffffffffff\nCapAmb:\t0000000000000000\n\
                      NoNewPrivs:\t1\nSecBits:\t0\n";
        assert_eq!(
            ready_line(status),
            "saw1 lvl=info comp=spawner ev=ready uid=\"990 990 990 990\" cap_inh=0000000000000000 \
             cap_prm=0000000000000001 cap_eff=0000000000000001 cap_bnd=000001ffffffffff \
             cap_amb=0000000000000000 no_new_privs=1 secbits=0"
        );
    }
}
