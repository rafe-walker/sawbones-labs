//! The root spawner's logic (#534, step 2a; contract section 7, item 6).
//!
//! The daemon runs with `NoNewPrivileges`, so it cannot switch users. This
//! small service runs as root, listens on a Unix socket that only the
//! daemon's user can reach, takes a sealed executable descriptor plus limits,
//! and starts it as the fixed user `saw-driver` and nothing else. It does so
//! through `saw-driver-launch`, which drops the user and groups and applies
//! stage 1 of the sandbox, and it hands back the pipes.
//!
//! Defences, in the order a request meets them:
//!
//! 1. The peer's user id (`SO_PEERCRED`) must be the daemon's. Anyone else
//!    is dropped without a word.
//! 2. One `spawn` message with exactly one descriptor, which must be a sealed
//!    memory file (no write, grow or shrink) of regular-file kind and bounded
//!    size. Names and arguments are checked; limits over the ceiling are
//!    refused.
//! 3. The user to run as is fixed in the service's own arguments, never
//!    taken from a request. It must not be root or the daemon's user.
//! 4. A bounded number of processes at once.
//!
//! One connection serves one process. When the connection closes, or the
//! daemon sends `kill`, the process is killed and reaped.
//!
//! Not provable in CI (needs root, a delegated cgroup and the real user):
//! the user switch and the cgroup limits. See the PR description.

use std::os::fd::{AsRawFd, OwnedFd};
use std::os::unix::net::UnixStream;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::sync::atomic::{AtomicU64, AtomicUsize, Ordering};
use std::sync::{mpsc, Arc};
use std::time::Duration;

use rustix::fs::{fcntl_get_seals, fstat, FileType, SealFlags};

use crate::admit::MAX_EXECUTABLE_BYTES;
use crate::sandbox;
use crate::spawn_wire::{
    borrow_all, recv_msg, send_msg, valid_arg, ClientMsg, ProcLimits, ServerMsg,
};

/// The most a daemon may ask for.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Ceiling {
    /// Largest `memory.max`.
    pub memory_max_bytes: u64,
    /// Smallest `memory.max` (a driver needs room to start).
    pub memory_min_bytes: u64,
    /// Largest `pids.max`.
    pub pids_max: u32,
    /// Largest `cpu.max`, as a percentage of one core.
    pub cpu_percent: u32,
}

impl Default for Ceiling {
    fn default() -> Self {
        Self {
            memory_max_bytes: 512 * 1024 * 1024,
            memory_min_bytes: 8 * 1024 * 1024,
            pids_max: 64,
            cpu_percent: 400,
        }
    }
}

/// The user and group a driver runs as. No supplementary groups.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct RunAs {
    /// The user id.
    pub uid: u32,
    /// The primary group id.
    pub gid: u32,
}

/// What the spawner was started with.
#[derive(Debug, Clone)]
pub struct SpawnerConfig {
    /// The only user id allowed to connect: the daemon's.
    pub allowed_uid: u32,
    /// The user to run drivers as. `None` is for tests only (the same user,
    /// no cgroup): the binary refuses it when it runs as root.
    pub run_as: Option<RunAs>,
    /// The `saw-driver-launch` binary.
    pub launcher: PathBuf,
    /// The driver's working directory: an empty directory root owns.
    pub work_dir: PathBuf,
    /// A cgroup directory (cgroup v2) to make one child group in for each
    /// process. `None` is for tests only.
    pub cgroup_root: Option<PathBuf>,
    /// The ceiling for limits.
    pub ceiling: Ceiling,
    /// Most processes at once.
    pub max_children: usize,
}

impl SpawnerConfig {
    /// Checks what the service refuses to start without.
    ///
    /// # Errors
    ///
    /// Why the configuration is unsafe.
    pub fn validate(&self) -> Result<(), String> {
        if self.allowed_uid == 0 {
            return Err("the daemon's user must not be root".into());
        }
        if let Some(r) = self.run_as {
            if r.uid == 0 || r.gid == 0 {
                return Err("the driver user must not be root".into());
            }
            if r.uid == self.allowed_uid {
                return Err("the driver user must not be the daemon's user".into());
            }
            if self.cgroup_root.is_none() {
                return Err("a driver user needs a cgroup to hold its limits".into());
            }
        }
        for p in [&self.launcher, &self.work_dir] {
            if !p.is_absolute() {
                return Err("paths must be absolute".into());
            }
        }
        if self.max_children == 0 || self.max_children > 256 {
            return Err("max_children must be 1 to 256".into());
        }
        Ok(())
    }
}

/// Why a peer was not accepted.
#[derive(Debug, Clone, Copy, PartialEq, Eq, thiserror::Error)]
pub enum PeerRefusal {
    /// The kernel could not say who is on the other end.
    #[error("the peer's credentials could not be read")]
    Unknown,
    /// Another user.
    #[error("the peer is not the daemon's user")]
    WrongUser,
}

/// Whether `peer_uid` may use the spawner. Pure, for tests.
pub fn peer_allowed(peer_uid: u32, allowed_uid: u32) -> bool {
    peer_uid == allowed_uid
}

/// Checks the user id of the process on the other end of `stream`, as the
/// kernel recorded it when the socket was connected.
///
/// # Errors
///
/// [`PeerRefusal`].
pub fn check_peer(stream: &UnixStream, allowed_uid: u32) -> Result<(), PeerRefusal> {
    let cred = rustix::net::sockopt::socket_peercred(stream).map_err(|_| PeerRefusal::Unknown)?;
    if peer_allowed(cred.uid.as_raw(), allowed_uid) {
        Ok(())
    } else {
        Err(PeerRefusal::WrongUser)
    }
}

/// Checks a request's name, arguments and limits. The text is ours, never
/// the daemon's words back.
///
/// # Errors
///
/// A fixed refusal reason.
pub fn validate_request(
    name: &str,
    args: &[String],
    limits: &ProcLimits,
    ceiling: &Ceiling,
) -> Result<(), &'static str> {
    if !sawbones_driver_protocol::valid_name(name) {
        return Err("the name is not [a-z0-9_.]{1,32}");
    }
    if args.len() > 16 || !args.iter().all(|a| valid_arg(a)) {
        return Err("the arguments are too many or not plain words");
    }
    if limits.memory_max_bytes < ceiling.memory_min_bytes
        || limits.memory_max_bytes > ceiling.memory_max_bytes
    {
        return Err("memory limit is outside what the spawner allows");
    }
    if limits.pids_max == 0 || limits.pids_max > ceiling.pids_max {
        return Err("process limit is outside what the spawner allows");
    }
    if limits.cpu_percent == 0 || limits.cpu_percent > ceiling.cpu_percent {
        return Err("cpu limit is outside what the spawner allows");
    }
    Ok(())
}

/// Checks that `fd` is a sealed memory file: a regular file of bounded size
/// with the seals that stop any later write, growth or shrinking, so what is
/// run is what the daemon hashed.
///
/// # Errors
///
/// A fixed refusal reason.
pub fn check_sealed(fd: &OwnedFd) -> Result<(), &'static str> {
    let st = fstat(fd).map_err(|_| "the descriptor cannot be examined")?;
    if FileType::from_raw_mode(st.st_mode) != FileType::RegularFile {
        return Err("the descriptor is not a regular file");
    }
    if st.st_size <= 0 || st.st_size as u64 > MAX_EXECUTABLE_BYTES {
        return Err("the executable is empty or over the limit");
    }
    let want = SealFlags::SEAL | SealFlags::SHRINK | SealFlags::GROW | SealFlags::WRITE;
    match fcntl_get_seals(fd) {
        Ok(have) if have.contains(want) => Ok(()),
        _ => Err("the descriptor is not a sealed memory file"),
    }
}

/// Counts the processes running, so the cap holds. A slot is held until the
/// process's cgroup is actually gone, not just until the process is.
#[derive(Debug, Default)]
pub struct Live(Arc<AtomicUsize>);

impl Live {
    fn try_take(&self, max: usize) -> Option<LiveGuard> {
        let mut cur = self.0.load(Ordering::SeqCst);
        loop {
            if cur >= max {
                return None;
            }
            match self
                .0
                .compare_exchange(cur, cur + 1, Ordering::SeqCst, Ordering::SeqCst)
            {
                Ok(_) => return Some(LiveGuard(Arc::clone(&self.0))),
                Err(now) => cur = now,
            }
        }
    }

    /// How many are running.
    pub fn count(&self) -> usize {
        self.0.load(Ordering::SeqCst)
    }
}

/// One slot of [`Live`], given back when dropped.
#[derive(Debug)]
struct LiveGuard(Arc<AtomicUsize>);

impl Drop for LiveGuard {
    fn drop(&mut self) {
        self.0.fetch_sub(1, Ordering::SeqCst);
    }
}

/// How long a cgroup's removal is retried in line, and how often.
const REMOVE_TRIES: u32 = 20;
const REMOVE_DELAY: Duration = Duration::from_millis(50);
/// How often the background reaper retries a cgroup that would not go.
const REAP_INTERVAL: Duration = Duration::from_millis(250);

/// Kills every process in the cgroup at `dir`, descendants included:
/// `cgroup.kill` (Linux 5.14 and later), or `SIGKILL` to each listed process
/// where that file is not there. Killing only the driver would leave what it
/// forked running.
fn kill_group(dir: &Path) {
    if write_existing(&dir.join("cgroup.kill"), "1").is_ok() {
        return;
    }
    if let Ok(list) = std::fs::read_to_string(dir.join("cgroup.procs")) {
        for pid in list.lines().filter_map(|l| l.trim().parse::<i32>().ok()) {
            if let Some(pid) = rustix::process::Pid::from_raw(pid) {
                let _ = rustix::process::kill_process(pid, rustix::process::Signal::KILL);
            }
        }
    }
}

/// Removes the (empty) directory, retrying while processes are still dying
/// (`EBUSY`). True once it is gone.
fn remove_dir_retry(dir: &Path, tries: u32, delay: Duration) -> bool {
    for i in 0..tries.max(1) {
        match std::fs::remove_dir(dir) {
            Ok(()) => return true,
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => return true,
            Err(_) => {}
        }
        if i + 1 < tries {
            std::thread::sleep(delay);
        }
    }
    false
}

/// Whether `name` is a driver cgroup this spawner makes: `driver-<pid>-<n>`.
fn is_driver_group_name(name: &str) -> bool {
    let Some(rest) = name.strip_prefix("driver-") else {
        return false;
    };
    let mut parts = rest.split('-');
    let digits =
        |p: Option<&str>| p.is_some_and(|p| !p.is_empty() && p.bytes().all(|b| b.is_ascii_digit()));
    digits(parts.next()) && digits(parts.next()) && parts.next().is_none()
}

/// Kills and removes the driver cgroups an earlier spawner left in `root`
/// (it crashed, or was killed, before it could clean up), and returns how
/// many are gone. Call it once at start, before the first connection: the
/// spawner is the only maker of `driver-<pid>-<n>` groups in its delegated
/// cgroup, so none of them can be live then. Anything else in `root` stays.
pub fn clean_stale_groups(root: &Path) -> usize {
    let Ok(entries) = std::fs::read_dir(root) else {
        return 0;
    };
    let mut cleaned = 0;
    for entry in entries.flatten() {
        let Some(name) = entry.file_name().to_str().map(str::to_owned) else {
            continue;
        };
        let is_dir = entry.file_type().is_ok_and(|t| t.is_dir());
        if !is_dir || !is_driver_group_name(&name) {
            continue;
        }
        let dir = entry.path();
        kill_group(&dir);
        if remove_dir_retry(&dir, REMOVE_TRIES, REMOVE_DELAY) {
            cleaned += 1;
        }
    }
    cleaned
}

/// A cgroup for one process. Dropping it kills everything in it and removes
/// it; if the removal does not succeed in a second, a background thread keeps
/// trying and takes the cgroup's [`Live`] slot with it, so the cap on
/// children counts a cgroup that is still there.
struct Cgroup {
    dir: PathBuf,
    leaf: String,
    slot: Option<LiveGuard>,
}

static NEXT_GROUP: AtomicU64 = AtomicU64::new(0);

impl Cgroup {
    /// Makes the driver's cgroup and writes its limits. The error names the
    /// step that failed (fixed text, for the refusal and the journal).
    fn create(root: &Path, limits: &ProcLimits) -> Result<Self, String> {
        let leaf = format!(
            "driver-{}-{}",
            std::process::id(),
            NEXT_GROUP.fetch_add(1, Ordering::Relaxed)
        );
        // systemd can rewrite the delegated group's controllers after we
        // started (a daemon-reload, a unit restart): turn them on again for
        // every new group, so its limit files exist.
        write_existing(&root.join("cgroup.subtree_control"), "+memory +pids +cpu")
            .map_err(|e| cgroup_step("cgroup.subtree_control", &e))?;
        let dir = root.join(&leaf);
        make_group_dir(&dir)?;
        let made = Cgroup {
            dir,
            leaf,
            slot: None,
        };
        let put = |file: &str, text: String| write_existing(&made.dir.join(file), &text);
        put("memory.max", limits.memory_max_bytes.to_string()).map_err(|e| {
            format!(
                "{}; {}",
                cgroup_step("memory.max", &e),
                ownership(&made.dir, "memory.max")
            )
        })?;
        // No swap: a driver over its memory is killed, not slowed. A kernel
        // without swap accounting has no such file, and then no swap to give.
        match put("memory.swap.max", "0".into()) {
            Ok(()) => {}
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => {}
            Err(e) => return Err(cgroup_step("memory.swap.max", &e)),
        }
        put("memory.oom.group", "1".into()).map_err(|e| cgroup_step("memory.oom.group", &e))?;
        put("pids.max", limits.pids_max.to_string()).map_err(|e| cgroup_step("pids.max", &e))?;
        // cpu.max is "quota period" in microseconds.
        put(
            "cpu.max",
            format!("{} 100000", u64::from(limits.cpu_percent) * 1000),
        )
        .map_err(|e| cgroup_step("cpu.max", &e))?;
        Ok(made)
    }

    fn add(&self, pid: u32) -> std::io::Result<()> {
        std::fs::write(self.dir.join("cgroup.procs"), pid.to_string())
    }

    /// Kills the driver and everything it started.
    fn kill_all(&self) {
        kill_group(&self.dir);
    }

    /// Takes the slot that counts this cgroup against the cap.
    fn hold(&mut self, slot: LiveGuard) {
        self.slot = Some(slot);
    }
}

impl Drop for Cgroup {
    fn drop(&mut self) {
        // Descendants of a reaped driver may still run: kill them all first.
        kill_group(&self.dir);
        if remove_dir_retry(&self.dir, REMOVE_TRIES, REMOVE_DELAY) {
            return;
        }
        let dir = std::mem::take(&mut self.dir);
        let slot = self.slot.take();
        reap_in_background(dir, slot);
    }
}

/// Keeps trying to remove `dir`, holding `slot` until it is gone.
fn reap_in_background(dir: PathBuf, slot: Option<LiveGuard>) {
    let reaper = std::thread::Builder::new()
        .name("saw-spawn-reap".into())
        .spawn(move || {
            while !remove_dir_retry(&dir, 1, REAP_INTERVAL) {
                std::thread::sleep(REAP_INTERVAL);
            }
            drop(slot);
        });
    // If no thread can be made, the closure (and the slot) is dropped: the
    // cap loses one count, but the cgroup is already killed and empty.
    drop(reaper);
}

/// Why the spawner killed a driver: the `reason` of its `driver.exit` line.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum KillWhy {
    /// The daemon sent a kill.
    ClientAsked,
    /// The daemon's connection closed or faulted.
    ConnectionClosed,
    /// The start did not complete (cgroup, hand-over of the pipes).
    StartFailed,
    /// The process could not be watched (a thread, a clone, a wait).
    WatchFailed,
}

impl KillWhy {
    const fn as_str(self) -> &'static str {
        match self {
            KillWhy::ClientAsked => "client_asked_kill",
            KillWhy::ConnectionClosed => "connection_closed",
            KillWhy::StartFailed => "start_failed",
            KillWhy::WatchFailed => "watch_failed",
        }
    }
}

/// The driver a connection is about, for its log lines.
#[derive(Clone, Copy)]
struct Who<'a> {
    /// The driver's name, as the daemon asked for it.
    drv: &'a str,
    /// Its process id.
    pid: u32,
}

/// Kills the child, and its cgroup's other processes first, reaps it, and
/// logs how it ended, with the reason it was killed. Returns its status.
fn kill_and_reap(
    child: &mut std::process::Child,
    cgroup: Option<&Cgroup>,
    who: Who<'_>,
    why: KillWhy,
) -> Option<std::process::ExitStatus> {
    if let Some(c) = cgroup {
        c.kill_all();
    }
    let _ = child.kill();
    let status = child.wait().ok();
    if let Some(st) = status {
        emit(&exit_line(who, st, Some(why)));
    }
    status
}

/// Outside text as one printable ASCII value: 0x20 to 0x7E kept, every other
/// character (all non-ASCII included) becomes `?`, cut to 160 bytes.
fn sanitize_outside(text: &str) -> String {
    text.chars()
        .map(|c| if (' '..='~').contains(&c) { c } else { '?' })
        .take(160)
        .collect()
}

/// Writes one log line to stderr; a closed stderr is not an error.
fn emit(line: &str) {
    use std::io::Write as _;
    let _ = writeln!(std::io::stderr().lock(), "{line}");
}

/// One `saw1` log line: `saw1 lvl=.. comp=.. ev=..` then `fields`. A value
/// with a space, `=`, `"` or `\` is double-quoted with `"` and `\`
/// escaped; each value is made printable ASCII and cut to 160 bytes (see
/// [`sanitize_outside`]). A field with an empty value is skipped, not quoted.
fn saw1_line(lvl: &str, comp: &str, ev: &str, fields: &[(&str, &str)]) -> String {
    use std::fmt::Write as _;
    let mut line = format!("saw1 lvl={lvl} comp={comp} ev={ev}");
    for (key, value) in fields {
        if value.is_empty() {
            continue;
        }
        let v = sanitize_outside(value);
        let _ = write!(line, " {key}=");
        if v.contains([' ', '=', '"', '\\']) {
            line.push('"');
            for c in v.chars() {
                if c == '"' || c == '\\' {
                    line.push('\\');
                }
                line.push(c);
            }
            line.push('"');
        } else {
            line.push_str(&v);
        }
    }
    line
}

/// The line for a refusal: `drv` when the request got far enough to name one.
fn refuse_line(drv: Option<&str>, reason: &str) -> String {
    saw1_line(
        "warn",
        "spawner",
        "spawn.refused",
        &[
            ("drv", drv.unwrap_or("")),
            ("decision", "refuse"),
            ("reason", reason),
        ],
    )
}

/// The line for a spawned driver.
fn spawn_line(who: Who<'_>) -> String {
    saw1_line(
        "info",
        "spawner",
        "driver.spawn",
        &[("drv", who.drv), ("pid", &who.pid.to_string())],
    )
}

/// The line for a driver's end: `warn` when a signal ended it. When the
/// spawner killed it, `decision=kill` and the reason say who and why.
fn exit_line(who: Who<'_>, status: std::process::ExitStatus, killed: Option<KillWhy>) -> String {
    use std::os::unix::process::ExitStatusExt;
    let pid = who.pid.to_string();
    let code = status.code().map(|c| c.to_string()).unwrap_or_default();
    let signal = status.signal().map(|s| s.to_string()).unwrap_or_default();
    let mut fields = vec![
        ("drv", who.drv),
        ("pid", pid.as_str()),
        ("code", code.as_str()),
        ("signal", signal.as_str()),
    ];
    if let Some(why) = killed {
        fields.push(("decision", "kill"));
        fields.push(("reason", why.as_str()));
    }
    let lvl = if status.signal().is_some() {
        "warn"
    } else {
        "info"
    };
    saw1_line(lvl, "spawner", "driver.exit", &fields)
}

fn refuse(stream: &UnixStream, drv: Option<&str>, reason: &str) {
    // The reasons are our own fixed text; the journal is where the operator
    // looks when a driver does not start.
    emit(&refuse_line(drv, reason));
    let _ = send_msg(
        stream,
        &ServerMsg::Refused {
            reason: reason.to_owned(),
        },
        &[],
    );
}

fn exit_info(status: std::process::ExitStatus) -> ServerMsg {
    use std::os::unix::process::ExitStatusExt;
    ServerMsg::Exited {
        code: status.code(),
        signal: status.signal(),
    }
}

/// How long a peer has to send its first message, in all. A per-read timeout
/// alone would let a peer drip one byte at a time.
const FIRST_MESSAGE_DEADLINE: Duration = Duration::from_secs(5);

/// Most status questions answered for one process.
const MAX_STATUS_QUESTIONS: u32 = 8;

/// How long the spawner waits for the driver's second filter to show.
const STAGE2_WAIT: Duration = Duration::from_secs(1);

/// Serves one connection: checks the peer, takes one spawn request, starts
/// the process, hands back the pipes and watches until the process ends or
/// the daemon goes. Returns when the connection is done.
pub fn serve_connection(stream: UnixStream, config: &SpawnerConfig, live: &Live) {
    serve_connection_within(stream, config, live, FIRST_MESSAGE_DEADLINE);
}

/// [`serve_connection`] with the first-message deadline given, for tests.
pub fn serve_connection_within(
    stream: UnixStream,
    config: &SpawnerConfig,
    live: &Live,
    first_message: Duration,
) {
    if check_peer(&stream, config.allowed_uid).is_err() {
        // Nothing is said to another user.
        return;
    }
    let _ = stream.set_read_timeout(Some(Duration::from_secs(5)));
    // A watchdog ends the connection if the first message is not whole by
    // the deadline; dropping `got_first` tells it to stand down.
    let (got_first, waiting) = mpsc::channel::<()>();
    if let Ok(cut) = stream.try_clone() {
        let _ = std::thread::Builder::new()
            .name("saw-spawn-first".into())
            .spawn(move || {
                if matches!(
                    waiting.recv_timeout(first_message),
                    Err(mpsc::RecvTimeoutError::Timeout)
                ) {
                    let _ = cut.shutdown(std::net::Shutdown::Both);
                }
            });
    }
    let first = recv_msg::<ClientMsg>(&stream, 1);
    drop(got_first);
    let (msg, mut fds) = match first {
        Ok(Some(x)) => x,
        Ok(None) => return,
        Err(_) => return refuse(&stream, None, "the request is not valid"),
    };
    let ClientMsg::Spawn { name, args, limits } = msg else {
        return refuse(&stream, None, "the first message must be a spawn request");
    };
    let Some(sealed) = (fds.len() == 1).then(|| fds.remove(0)) else {
        return refuse(
            &stream,
            Some(&name),
            "a spawn request carries exactly one descriptor",
        );
    };
    if let Err(why) = validate_request(&name, &args, &limits, &config.ceiling) {
        return refuse(&stream, Some(&name), why);
    }
    if let Err(why) = check_sealed(&sealed) {
        return refuse(&stream, Some(&name), why);
    }
    let Some(slot) = live.try_take(config.max_children) else {
        return refuse(&stream, Some(&name), "too many drivers are running");
    };
    // The slot stays counted until the cgroup is gone (it moves into the
    // cgroup), or, with no cgroup, until this function returns.
    let mut bare_slot = None;
    let mut cgroup = match &config.cgroup_root {
        Some(root) => match Cgroup::create(root, &limits) {
            Ok(mut c) => {
                c.hold(slot);
                Some(c)
            }
            Err(why) => return refuse(&stream, Some(&name), &why),
        },
        None => {
            bare_slot = Some(slot);
            None
        }
    };
    let _bare_slot = bare_slot;
    let Ok((child_in, daemon_in)) = rustix::pipe::pipe_with(rustix::pipe::PipeFlags::CLOEXEC)
    else {
        return refuse(&stream, Some(&name), "pipes could not be made");
    };
    let Ok((daemon_out, child_out)) = rustix::pipe::pipe_with(rustix::pipe::PipeFlags::CLOEXEC)
    else {
        return refuse(&stream, Some(&name), "pipes could not be made");
    };
    let Ok((daemon_err, child_err)) = rustix::pipe::pipe_with(rustix::pipe::PipeFlags::CLOEXEC)
    else {
        return refuse(&stream, Some(&name), "pipes could not be made");
    };
    let mut cmd = Command::new(&config.launcher);
    cmd.arg("--exec")
        .arg(format!(
            "/proc/{}/fd/{}",
            std::process::id(),
            sealed.as_raw_fd()
        ))
        .arg("--name")
        .arg(&name);
    if let Some(r) = config.run_as {
        cmd.arg("--uid")
            .arg(r.uid.to_string())
            .arg("--gid")
            .arg(r.gid.to_string());
    }
    if let Some(c) = &cgroup {
        cmd.arg("--cgroup-leaf").arg(&c.leaf);
    }
    cmd.arg("--")
        .args(&args)
        .env_clear()
        .current_dir(&config.work_dir)
        .stdin(Stdio::from(child_in))
        .stdout(Stdio::from(child_out))
        .stderr(Stdio::from(child_err));
    // The filters this thread has, and so the child inherits before stage 1.
    let baseline = sandbox::own_filter_count();
    // Spawned from this thread, which lives as long as the process: the
    // launcher's parent-death signal follows it.
    let mut child = match cmd.spawn() {
        Ok(c) => c,
        Err(_) => return refuse(&stream, Some(&name), "the driver could not be started"),
    };
    // `cmd` holds the pipe ends the child has; drop it so the daemon sees
    // end-of-file when the child goes.
    drop(cmd);
    let who = Who {
        drv: &name,
        pid: child.id(),
    };
    emit(&spawn_line(who));
    if let Some(c) = &cgroup {
        if c.add(child.id()).is_err() {
            kill_and_reap(&mut child, cgroup.as_ref(), who, KillWhy::StartFailed);
            return refuse(
                &stream,
                Some(&name),
                "the process could not be put in its cgroup",
            );
        }
    }
    let handed = [daemon_in, daemon_out, daemon_err];
    if send_msg(
        &stream,
        &ServerMsg::Started { pid: child.id() },
        &borrow_all(&handed),
    )
    .is_err()
    {
        kill_and_reap(&mut child, cgroup.as_ref(), who, KillWhy::StartFailed);
        return;
    }
    drop(handed);
    // `sealed` stays open until the child is gone: the launcher opens it
    // through /proc/<spawner>/fd/<n> after it starts, and a close before
    // that would leave it with nothing to run.
    watch(stream, child, cgroup.as_ref(), baseline, who);
    drop(sealed);
    // Kills what is left in the cgroup, removes it, and gives the slot back
    // only once it is gone.
    drop(cgroup.take());
}

enum FromDaemon {
    Kill,
    Status,
    Gone,
}

/// Waits for the process to end or the daemon to say kill or go, and answers
/// status questions.
fn watch(
    stream: UnixStream,
    mut child: std::process::Child,
    cgroup: Option<&Cgroup>,
    baseline: Option<u32>,
    who: Who<'_>,
) {
    let _ = stream.set_read_timeout(None);
    let (tx, rx) = mpsc::channel();
    if let Ok(reader) = stream.try_clone() {
        let spawned = std::thread::Builder::new()
            .name("saw-spawn-conn".into())
            .spawn(move || {
                // Kill and status questions matter after the start. Anything
                // else, a closed connection or a fault, is "gone".
                let mut questions = 0;
                loop {
                    let msg = match recv_msg::<ClientMsg>(&reader, 0) {
                        Ok(Some((ClientMsg::Kill {}, _))) => FromDaemon::Kill,
                        Ok(Some((ClientMsg::Status {}, _))) if questions < MAX_STATUS_QUESTIONS => {
                            questions += 1;
                            FromDaemon::Status
                        }
                        Ok(Some(_)) | Ok(None) | Err(_) => FromDaemon::Gone,
                    };
                    let more = matches!(msg, FromDaemon::Status);
                    let _ = tx.send(msg);
                    if !more {
                        return;
                    }
                }
            });
        if spawned.is_err() {
            kill_and_reap(&mut child, cgroup, who, KillWhy::WatchFailed);
            return;
        }
    } else {
        kill_and_reap(&mut child, cgroup, who, KillWhy::WatchFailed);
        return;
    }
    loop {
        match child.try_wait() {
            Ok(Some(status)) => {
                // The driver is gone; what it started must go too.
                if let Some(c) = cgroup {
                    c.kill_all();
                }
                emit(&exit_line(who, status, None));
                let _ = send_msg(&stream, &exit_info(status), &[]);
                return;
            }
            Ok(None) => {}
            Err(_) => {
                kill_and_reap(&mut child, cgroup, who, KillWhy::WatchFailed);
                return;
            }
        }
        match rx.recv_timeout(Duration::from_millis(20)) {
            Ok(FromDaemon::Status) => {
                let stage2 = sandbox::wait_stage2(child.id(), baseline, STAGE2_WAIT);
                let _ = send_msg(&stream, &ServerMsg::Sandbox { stage2 }, &[]);
            }
            ended @ (Ok(FromDaemon::Kill | FromDaemon::Gone)
            | Err(mpsc::RecvTimeoutError::Disconnected)) => {
                let why = if matches!(ended, Ok(FromDaemon::Kill)) {
                    KillWhy::ClientAsked
                } else {
                    KillWhy::ConnectionClosed
                };
                if let Some(status) = kill_and_reap(&mut child, cgroup, who, why) {
                    let _ = send_msg(&stream, &exit_info(status), &[]);
                }
                return;
            }
            Err(mpsc::RecvTimeoutError::Timeout) => {}
        }
    }
}

/// Numbers only, for a refusal: who owns the group and the file, and who
/// we are, so a permission refusal can be read from the journal.
fn ownership(dir: &Path, file: &str) -> String {
    use std::os::unix::fs::MetadataExt;
    let stat = |p: &Path| {
        std::fs::metadata(p).map_or_else(
            |e| format!("missing ({})", e.raw_os_error().unwrap_or(0)),
            |m| {
                format!(
                    "uid {} gid {} mode {:o}",
                    m.uid(),
                    m.gid(),
                    m.mode() & 0o7777
                )
            },
        )
    };
    let me = std::fs::read_to_string("/proc/thread-self/status").unwrap_or_default();
    let field = |name: &str| {
        me.lines()
            .find_map(|l| l.strip_prefix(name))
            .map(|v| v.split_whitespace().collect::<Vec<_>>().join(" "))
            .unwrap_or_default()
    };
    format!(
        "group {}; file {}; Uid {}; CapEff {}",
        stat(dir),
        stat(&dir.join(file)),
        field("Uid:"),
        field("CapEff:")
    )
}

/// Makes the folder for a driver's cgroup and sets it to 0700. The spawner's
/// umask (0177, for its socket) leaves a new folder at 0600, and root without
/// CAP_DAC_OVERRIDE cannot enter that: its limit files then refuse with
/// EACCES. chmod ignores the umask. A folder that cannot be set is removed.
/// Takes any path, so a test can use a temporary folder (#634).
///
/// # Errors
///
/// Our own fixed text naming the step and the OS error.
pub fn make_group_dir(dir: &Path) -> Result<(), String> {
    use std::os::unix::fs::PermissionsExt;
    std::fs::create_dir(dir).map_err(|e| cgroup_step("mkdir", &e))?;
    std::fs::set_permissions(dir, std::fs::Permissions::from_mode(0o700)).map_err(|e| {
        let _ = std::fs::remove_dir(dir);
        cgroup_step("chmod", &e)
    })
}

/// Every driver starts in the work folder: one that is missing makes every
/// start fail (Debian and Ubuntu have no /var/empty), so the spawner checks
/// it when it starts.
///
/// # Errors
///
/// Our own fixed text, when `dir` is not a folder.
pub fn check_work_dir(dir: &Path) -> Result<(), &'static str> {
    if dir.is_dir() {
        Ok(())
    } else {
        Err("the work folder (--work-dir) is not a folder")
    }
}

/// Writes to a file that must already exist (cgroup files cannot be made:
/// `std::fs::write` asks to create and gets EACCES for a missing one, which
/// hides the real cause, a controller that is off).
fn write_existing(path: &Path, text: &str) -> std::io::Result<()> {
    use std::io::Write;
    std::fs::OpenOptions::new()
        .write(true)
        .open(path)?
        .write_all(text.as_bytes())
}

/// "the cgroup could not be made (<step>, os error <n>)": our own words and
/// a number, never outside text.
fn cgroup_step(what: &str, e: &std::io::Error) -> String {
    match e.raw_os_error() {
        Some(n) => format!("the cgroup could not be made ({what}, os error {n})"),
        None => format!("the cgroup could not be made ({what})"),
    }
}

/// Finds a user's `(uid, gid)` in `/etc/passwd` text. Safe Rust has no
/// `getpwnam`, and the service reads the file once at start.
pub fn lookup_user(passwd: &str, name: &str) -> Option<(u32, u32)> {
    passwd.lines().find_map(|line| {
        let mut f = line.split(':');
        if f.next()? != name {
            return None;
        }
        let _password = f.next()?;
        let uid = f.next()?.parse().ok()?;
        let gid = f.next()?.parse().ok()?;
        Some((uid, gid))
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::fs::File;
    use std::os::fd::AsFd;

    fn config() -> SpawnerConfig {
        SpawnerConfig {
            allowed_uid: 1000,
            run_as: Some(RunAs { uid: 990, gid: 990 }),
            launcher: "/usr/local/bin/saw-driver-launch".into(),
            work_dir: "/var/empty".into(),
            cgroup_root: Some("/sys/fs/cgroup/x".into()),
            ceiling: Ceiling::default(),
            max_children: 8,
        }
    }

    fn status_of(raw: i32) -> std::process::ExitStatus {
        use std::os::unix::process::ExitStatusExt;
        std::process::ExitStatus::from_raw(raw)
    }

    #[test]
    fn a_signalled_exit_after_a_kill_carries_drv_pid_signal_and_reason() {
        let who = Who {
            drv: "powerz",
            pid: 4242,
        };
        // A wait status of 9 is "killed by signal 9".
        let line = exit_line(who, status_of(9), Some(KillWhy::ClientAsked));
        assert_eq!(
            line,
            "saw1 lvl=warn comp=spawner ev=driver.exit drv=powerz pid=4242 signal=9 decision=kill reason=client_asked_kill"
        );
    }

    #[test]
    fn a_clean_exit_is_info_with_its_code_and_no_kill() {
        let who = Who { drv: "d", pid: 7 };
        let line = exit_line(who, status_of(3 << 8), None);
        assert_eq!(
            line,
            "saw1 lvl=info comp=spawner ev=driver.exit drv=d pid=7 code=3"
        );
    }

    #[test]
    fn refusal_and_spawn_lines() {
        assert_eq!(
            refuse_line(Some("powerz"), "too many drivers are running"),
            "saw1 lvl=warn comp=spawner ev=spawn.refused drv=powerz decision=refuse reason=\"too many drivers are running\""
        );
        assert_eq!(
            refuse_line(None, "the request is not valid"),
            "saw1 lvl=warn comp=spawner ev=spawn.refused decision=refuse reason=\"the request is not valid\""
        );
        assert_eq!(
            spawn_line(Who { drv: "d", pid: 9 }),
            "saw1 lvl=info comp=spawner ev=driver.spawn drv=d pid=9"
        );
    }

    #[test]
    fn saw1_line_quotes_escapes_and_bounds() {
        let l = saw1_line(
            "info",
            "spawner",
            "x.y",
            &[("a", "p q"), ("b", "x\"y\\z"), ("c", "t\nu")],
        );
        assert_eq!(
            l,
            "saw1 lvl=info comp=spawner ev=x.y a=\"p q\" b=\"x\\\"y\\\\z\" c=t?u"
        );
        let long = "\u{e9}".repeat(200);
        let l = saw1_line("info", "spawner", "x.y", &[("v", &long)]);
        assert_eq!(l.rsplit("v=").next().unwrap_or("").len(), 160);
        // Outside text is printable ASCII only, so a request name cannot
        // carry anything else into the journal.
        assert_eq!(sanitize_outside("a\u{e9}\u{202e}b\u{7f}c"), "a??b?c");
    }

    #[test]
    fn regression_586_stale_driver_groups_are_removed_at_start_and_nothing_else() {
        let dir = std::env::temp_dir().join(format!("saw-spawn-stale-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        for name in [
            "driver-12-0",
            "driver-7-31",
            "driver-x-1",
            "driver-1",
            "driver-1-2-3",
            "other",
            "driver--1",
        ] {
            std::fs::create_dir(dir.join(name)).unwrap();
        }
        std::fs::write(dir.join("driver-9-9"), "a file").unwrap();
        assert_eq!(clean_stale_groups(&dir), 2);
        for gone in ["driver-12-0", "driver-7-31"] {
            assert!(!dir.join(gone).exists(), "{gone}");
        }
        for kept in [
            "driver-x-1",
            "driver-1",
            "driver-1-2-3",
            "other",
            "driver--1",
            "driver-9-9",
        ] {
            assert!(dir.join(kept).exists(), "{kept}");
        }
        assert_eq!(clean_stale_groups(&dir.join("missing")), 0);
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn the_configuration_refuses_root_and_the_daemons_own_user() {
        assert!(config().validate().is_ok());
        let mut c = config();
        c.allowed_uid = 0;
        assert!(c.validate().is_err());
        let mut c = config();
        c.run_as = Some(RunAs { uid: 0, gid: 990 });
        assert!(c.validate().is_err());
        let mut c = config();
        c.run_as = Some(RunAs { uid: 990, gid: 0 });
        assert!(c.validate().is_err());
        let mut c = config();
        c.run_as = Some(RunAs {
            uid: 1000,
            gid: 990,
        });
        assert!(c.validate().is_err());
        let mut c = config();
        c.cgroup_root = None;
        assert!(c.validate().is_err(), "a driver user without limits");
        let mut c = config();
        c.launcher = "saw-driver-launch".into();
        assert!(c.validate().is_err());
        let mut c = config();
        c.max_children = 0;
        assert!(c.validate().is_err());
    }

    #[test]
    fn only_the_daemons_user_is_let_in() {
        assert!(peer_allowed(1000, 1000));
        assert!(!peer_allowed(0, 1000), "not even root");
        assert!(!peer_allowed(999, 1000));
        // The real check, against this very process.
        let (a, _b) = UnixStream::pair().unwrap();
        let me = rustix::process::getuid().as_raw();
        assert_eq!(check_peer(&a, me), Ok(()));
        assert_eq!(
            check_peer(&a, me.wrapping_add(1)),
            Err(PeerRefusal::WrongUser)
        );
    }

    #[test]
    fn requests_are_checked_against_the_ceiling() {
        let c = Ceiling::default();
        let ok = ProcLimits::default();
        let args = vec!["--sim".to_owned()];
        assert_eq!(validate_request("owon.xdm", &args, &ok, &c), Ok(()));
        assert!(validate_request("../etc", &args, &ok, &c).is_err());
        assert!(validate_request("Owon", &args, &ok, &c).is_err());
        assert!(validate_request("owon.xdm", &["a b".into()], &ok, &c).is_err());
        assert!(validate_request("owon.xdm", &vec!["a".to_owned(); 17], &ok, &c).is_err());
        for bad in [
            ProcLimits {
                memory_max_bytes: c.memory_max_bytes + 1,
                ..ok
            },
            ProcLimits {
                memory_max_bytes: 1,
                ..ok
            },
            ProcLimits { pids_max: 0, ..ok },
            ProcLimits {
                pids_max: c.pids_max + 1,
                ..ok
            },
            ProcLimits {
                cpu_percent: 0,
                ..ok
            },
            ProcLimits {
                cpu_percent: c.cpu_percent + 1,
                ..ok
            },
        ] {
            assert!(
                validate_request("owon.xdm", &args, &bad, &c).is_err(),
                "{bad:?}"
            );
        }
    }

    #[test]
    fn only_a_sealed_memory_file_is_taken() {
        use rustix::fs::{fcntl_add_seals, memfd_create, MemfdFlags};
        use std::io::Write;
        // A plain pipe end, a plain file and an unsealed memory file.
        let (r, _w) = rustix::pipe::pipe().unwrap();
        assert!(check_sealed(&r).is_err());
        let tmp = std::env::temp_dir().join(format!("saw-spawn-seal-{}", std::process::id()));
        std::fs::write(&tmp, b"x").unwrap();
        let plain = OwnedFd::from(File::open(&tmp).unwrap());
        assert!(check_sealed(&plain).is_err());
        let _ = std::fs::remove_file(&tmp);
        let fd = memfd_create("t", MemfdFlags::CLOEXEC | MemfdFlags::ALLOW_SEALING).unwrap();
        let mut f = File::from(fd);
        f.write_all(b"abc").unwrap();
        let fd = OwnedFd::from(f);
        assert!(check_sealed(&fd).is_err(), "not sealed yet");
        // Only some seals: still refused.
        fcntl_add_seals(&fd, SealFlags::WRITE).unwrap();
        assert!(check_sealed(&fd).is_err());
        fcntl_add_seals(&fd, SealFlags::SEAL | SealFlags::SHRINK | SealFlags::GROW).unwrap();
        assert_eq!(check_sealed(&fd), Ok(()));
    }

    #[test]
    fn the_process_cap_holds() {
        let live = Live::default();
        let a = live.try_take(2).unwrap();
        let _b = live.try_take(2).unwrap();
        assert!(live.try_take(2).is_none());
        drop(a);
        assert_eq!(live.count(), 1);
        assert!(live.try_take(2).is_some());
    }

    fn scratch(tag: &str) -> PathBuf {
        static N: AtomicU64 = AtomicU64::new(0);
        let dir = std::env::temp_dir().join(format!(
            "saw-spawner-unit-{tag}-{}-{}",
            std::process::id(),
            N.fetch_add(1, Ordering::Relaxed)
        ));
        std::fs::create_dir_all(&dir).unwrap();
        dir
    }

    #[test]
    fn an_empty_executable_is_refused() {
        use rustix::fs::{fcntl_add_seals, memfd_create, MemfdFlags};
        let fd = memfd_create("t", MemfdFlags::CLOEXEC | MemfdFlags::ALLOW_SEALING).unwrap();
        fcntl_add_seals(
            &fd,
            SealFlags::SEAL | SealFlags::SHRINK | SealFlags::GROW | SealFlags::WRITE,
        )
        .unwrap();
        assert!(check_sealed(&fd).is_err(), "sealed but zero bytes");
    }

    #[test]
    fn killing_a_group_writes_one_to_cgroup_kill() {
        // A plain directory stands in for the cgroup: the file is just a file.
        // A real cgroup has `cgroup.kill` already and the spawner never
        // creates it (#586), so the test makes it first.
        let dir = scratch("kill");
        std::fs::write(dir.join("cgroup.kill"), "").unwrap();
        kill_group(&dir);
        assert_eq!(
            std::fs::read_to_string(dir.join("cgroup.kill")).unwrap(),
            "1"
        );
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn removal_is_retried_while_the_group_is_busy() {
        // A directory that is not empty fails like a cgroup with processes.
        let dir = scratch("retry");
        std::fs::write(dir.join("busy"), b"x").unwrap();
        assert!(!remove_dir_retry(&dir, 2, Duration::from_millis(1)));
        let busy = dir.join("busy");
        let helper = std::thread::spawn(move || {
            std::thread::sleep(Duration::from_millis(150));
            std::fs::remove_file(busy).unwrap();
        });
        assert!(remove_dir_retry(&dir, 40, Duration::from_millis(20)));
        helper.join().unwrap();
        // Already gone counts as gone.
        assert!(remove_dir_retry(&dir, 1, Duration::ZERO));
    }

    #[test]
    fn the_slot_is_held_until_the_cgroup_is_gone() {
        let live = Live::default();
        let dir = scratch("slot");
        let busy = dir.join("busy");
        std::fs::write(&busy, b"x").unwrap();
        let mut group = Cgroup {
            dir: dir.clone(),
            leaf: "x".into(),
            slot: None,
        };
        group.hold(live.try_take(1).unwrap());
        assert!(live.try_take(1).is_none(), "the cap is full");
        // The "processes" leave only after the in-line retries are over.
        let helper = std::thread::spawn(move || {
            std::thread::sleep(Duration::from_millis(1_800));
            let _ = std::fs::remove_file(busy);
            let _ = std::fs::remove_file(dir_of_kill(&dir));
        });
        drop(group);
        assert_eq!(live.count(), 1, "still counted: the group would not go");
        assert!(live.try_take(1).is_none());
        let end = std::time::Instant::now() + Duration::from_secs(10);
        while live.count() > 0 && std::time::Instant::now() < end {
            std::thread::sleep(Duration::from_millis(20));
        }
        helper.join().unwrap();
        assert_eq!(live.count(), 0, "given back once the group is gone");
        assert!(live.try_take(1).is_some());
    }

    fn dir_of_kill(dir: &Path) -> PathBuf {
        dir.join("cgroup.kill")
    }

    #[test]
    fn a_peer_that_drips_its_first_message_is_cut_off() {
        use std::io::Write as _;
        let me = rustix::process::getuid().as_raw();
        let mut c = config();
        c.allowed_uid = me;
        let live = Live::default();
        let (mut a, b) = UnixStream::pair().unwrap();
        // Two bytes of a header, then silence.
        a.write_all(&[0, 0]).unwrap();
        let start = std::time::Instant::now();
        serve_connection_within(b, &c, &live, Duration::from_millis(200));
        assert!(
            start.elapsed() < Duration::from_secs(4),
            "the overall deadline, not the per-read timeout, ended it"
        );
        assert_eq!(live.count(), 0);
    }

    #[test]
    fn users_are_found_by_name() {
        let text = "root:x:0:0:root:/root:/bin/bash\nsaw-driver:x:990:989::/nonexistent:/usr/sbin/nologin\nsawbones:x:991:988::/:/usr/sbin/nologin\n# c\nbroken\n";
        assert_eq!(lookup_user(text, "saw-driver"), Some((990, 989)));
        assert_eq!(lookup_user(text, "sawbones"), Some((991, 988)));
        assert_eq!(lookup_user(text, "saw"), None);
        assert_eq!(lookup_user(text, "broken"), None);
    }

    #[test]
    fn a_stranger_gets_no_answer_and_a_bad_first_message_is_refused() {
        let me = rustix::process::getuid().as_raw();
        let live = Live::default();
        // A peer that is not the allowed user: the connection just ends.
        let mut c = config();
        c.allowed_uid = me.wrapping_add(1);
        let (a, b) = UnixStream::pair().unwrap();
        serve_connection(b, &c, &live);
        assert!(recv_msg::<ServerMsg>(&a, 0).unwrap().is_none());
        // Allowed user, but the first message is a kill: refused.
        let mut c = config();
        c.allowed_uid = me;
        let (a, b) = UnixStream::pair().unwrap();
        send_msg(&a, &ClientMsg::Kill {}, &[]).unwrap();
        serve_connection(b, &c, &live);
        let (m, _): (ServerMsg, _) = recv_msg(&a, 0).unwrap().unwrap();
        assert!(matches!(m, ServerMsg::Refused { .. }));
        // A spawn with no descriptor: refused.
        let (a, b) = UnixStream::pair().unwrap();
        send_msg(
            &a,
            &ClientMsg::Spawn {
                name: "owon.xdm".into(),
                args: vec![],
                limits: ProcLimits::default(),
            },
            &[],
        )
        .unwrap();
        serve_connection(b, &c, &live);
        let (m, _): (ServerMsg, _) = recv_msg(&a, 0).unwrap().unwrap();
        assert!(matches!(m, ServerMsg::Refused { .. }));
        // A spawn whose descriptor is not a sealed memory file: refused, and
        // nothing was started.
        let (a, b) = UnixStream::pair().unwrap();
        let (r, _w) = rustix::pipe::pipe().unwrap();
        send_msg(
            &a,
            &ClientMsg::Spawn {
                name: "owon.xdm".into(),
                args: vec![],
                limits: ProcLimits::default(),
            },
            &[r.as_fd()],
        )
        .unwrap();
        serve_connection(b, &c, &live);
        let (m, _): (ServerMsg, _) = recv_msg(&a, 0).unwrap().unwrap();
        assert!(matches!(m, ServerMsg::Refused { .. }));
        assert_eq!(live.count(), 0);
    }
}
