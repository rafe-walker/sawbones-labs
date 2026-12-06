//! The driver conformance suite (#534, `docs/driver-contract.md` section 8).
//!
//! [`run`] starts a driver executable as a plain child process (no sandbox
//! launcher, no root spawner, an empty environment and an empty working
//! directory), speaks the driver protocol to it from this side exactly as the
//! supervisor does (`sawbones-driver-protocol` frames, the real link broker
//! of [`crate::broker`] answering the driver's link calls), and judges what
//! the driver does. Each judgement is a named [`Check`] that passes or fails
//! with a reason; [`Report::all_passed`] is the verdict. First-party drivers
//! run through it in `tests/conformance.rs`, and a driver author runs it with
//! the `saw-driver-conformance` program.
//!
//! The checks, in report order (see [`CHECK_NAMES`]):
//!
//! - `manifest_valid`: the manifest bytes parse as a manifest.
//! - `driver_starts`: the executable starts.
//! - `handshake_hello`: the first request, `hello`, is answered with a
//!   `hello` reply of the protocol's major version, naming the manifest's
//!   driver name and version.
//! - `handshake_manifest`: `describe` answers with the manifest file's bytes,
//!   byte for byte (what admission compares by hash).
//! - `stage2_sandbox`: the driver installed its own seccomp filter (the
//!   second stage of the sandbox) on top of what it inherited. Linux only.
//! - `probe_and_open`: `probe` says present and `open` gives an identity for
//!   the instrument id it was asked to open.
//! - `poll_deadline`: three `read` requests are each answered with a `read`
//!   reply (or an `error` reply) inside the deadline the request carried.
//! - `channels_declared`: every observation is `<instrument>/<channel>`
//!   for a channel the manifest declares, with a declared quantity and unit
//!   and a value in the declared range, as the supervisor checks it.
//! - `link_ops_declared`: every link call the driver made is one the
//!   manifest declares (a write frame on its write list, a sysfs attribute on
//!   its list, a command on its command list), on a link of the matching
//!   kind, with the link kind declared in the manifest, and no state-changing
//!   write or command outside an `invoke`.
//! - `health_answers`: `health` is answered with a `health` reply.
//! - `close_verb`: `close` is acknowledged and the driver exits promptly.
//! - `exits_on_stdin_close`: a driver whose input pipe is closed exits
//!   within [`EXIT_BOUND`].
//! - `malformed_length`: a frame whose length prefix is over the protocol
//!   limit makes the driver exit within [`EXIT_BOUND`].
//! - `malformed_json`: a frame with a body that is not a message makes the
//!   driver exit, or refuse it and still answer the next request, within
//!   [`EXIT_BOUND`]; it does not hang.
//! - `stdout_framed`: everything the driver wrote to standard output, in
//!   every run above, was a whole frame that decodes as a driver message, and
//!   every reply answered a request that was outstanding. Standard error is
//!   free.
//!
//! What it does not do: it never sends `invoke` or `subscribe` (a setting
//! change needs a safety table, which belongs to the family and is judged by
//! the supervisor's own tests), and it does not run the sandbox launcher, so
//! stage 1 of the sandbox is not judged here. A check that cannot run
//! because an earlier one failed is reported as failed ("not run").

use std::collections::BTreeMap;
use std::io::{Read, Write};
use std::path::{Path, PathBuf};
use std::process::{Child, ChildStdin, Command, ExitStatus, Stdio};
use std::sync::atomic::{AtomicU32, Ordering};
use std::sync::mpsc::{self, Receiver, RecvTimeoutError};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use sawbones_driver_protocol::{
    decode_body, read_frame_bytes, write_frame, DriverFrame, HostFrame, LinkKind, LinkRequest,
    LinkResult, LinkSpec, Manifest, ProbeResult, Reply, Request, Version, PROTOCOL_MAJOR,
};
use sawbones_reading::Ident;

use crate::broker::{
    CommandClass, CommandRequest, HostLink, LinkSet, WriteCheck, WriteClass, WriteRequest,
};

/// How long `hello` may take: the driver has to start.
pub const START_DEADLINE: Duration = Duration::from_secs(5);
/// The deadline every other request carries, and the bound on its answer.
pub const REPLY_DEADLINE: Duration = Duration::from_secs(2);
/// How long a driver has to exit after `close`, after its input closes or
/// after a malformed frame.
pub const EXIT_BOUND: Duration = Duration::from_secs(2);
/// The instrument id the suite opens.
pub const INSTRUMENT_ID: &str = "conformance";

/// Most bytes of the driver's standard error kept, for failure reasons.
const STDERR_KEEP: usize = 1024;
/// Reads sent to judge the polls.
const POLLS: usize = 3;

/// The checks, in the order a [`Report`] lists them.
pub const CHECK_NAMES: &[&str] = &[
    "manifest_valid",
    "driver_starts",
    "handshake_hello",
    "handshake_manifest",
    "stage2_sandbox",
    "probe_and_open",
    "poll_deadline",
    "channels_declared",
    "link_ops_declared",
    "health_answers",
    "close_verb",
    "exits_on_stdin_close",
    "malformed_length",
    "malformed_json",
    "stdout_framed",
];

/// The result of one check.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Outcome {
    /// The driver did what the contract says; the text says what was seen.
    Pass(String),
    /// It did not; the text says why.
    Fail(String),
}

impl Outcome {
    /// Whether the check passed.
    pub fn passed(&self) -> bool {
        matches!(self, Outcome::Pass(_))
    }

    /// The reason, whichever way it went.
    pub fn reason(&self) -> &str {
        match self {
            Outcome::Pass(r) | Outcome::Fail(r) => r,
        }
    }
}

/// One named check and how it went.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Check {
    /// The check's name, one of [`CHECK_NAMES`].
    pub name: &'static str,
    /// How it went.
    pub outcome: Outcome,
}

/// Everything [`run`] found.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Report {
    /// One entry per name in [`CHECK_NAMES`], in that order.
    pub checks: Vec<Check>,
}

impl Report {
    /// True if every check passed.
    pub fn all_passed(&self) -> bool {
        self.checks.iter().all(|c| c.outcome.passed())
    }

    /// The checks that failed.
    pub fn failures(&self) -> Vec<&Check> {
        self.checks.iter().filter(|c| !c.outcome.passed()).collect()
    }

    /// The outcome of the check called `name`.
    pub fn get(&self, name: &str) -> Option<&Outcome> {
        self.checks
            .iter()
            .find(|c| c.name == name)
            .map(|c| &c.outcome)
    }

    /// Whether the check called `name` passed (false if there is none).
    pub fn passed(&self, name: &str) -> bool {
        self.get(name).is_some_and(Outcome::passed)
    }
}

impl std::fmt::Display for Report {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        for c in &self.checks {
            let word = if c.outcome.passed() { "PASS" } else { "FAIL" };
            writeln!(f, "{word} {}: {}", c.name, c.outcome.reason())?;
        }
        let failed = self.failures().len();
        if failed == 0 {
            write!(f, "all {} checks passed", self.checks.len())
        } else {
            write!(f, "{failed} of {} checks failed", self.checks.len())
        }
    }
}

/// What the suite gives the driver to run against: its arguments (the sim
/// flag a driver uses to need no device), the operator settings of `open`,
/// and the links, which the real broker answers.
#[derive(Default)]
pub struct Rig {
    /// Arguments after the executable's name.
    pub args: Vec<String>,
    /// Operator settings for `open`.
    pub settings: BTreeMap<String, String>,
    /// The links the driver is offered, by the names it expects.
    pub links: LinkSet,
}

impl Rig {
    /// No arguments, no settings, no links.
    pub fn new() -> Self {
        Self::default()
    }

    /// Adds an argument.
    #[must_use]
    pub fn arg(mut self, arg: &str) -> Self {
        self.args.push(arg.to_owned());
        self
    }

    /// Adds an operator setting.
    #[must_use]
    pub fn setting(mut self, key: &str, value: &str) -> Self {
        self.settings.insert(key.to_owned(), value.to_owned());
        self
    }

    /// Adds a link under `name`.
    #[must_use]
    pub fn link(mut self, name: &str, link: HostLink) -> Self {
        self.links = self.links.with(name, link);
        self
    }
}

/// Answers every write as allowed. The suite judges what the driver asked
/// for against its manifest; the safety table of the family is not its
/// business, and a refusal here would hide the driver's behaviour.
struct AllowAll;

impl WriteCheck for AllowAll {
    fn check(&self, _request: &WriteRequest<'_>) -> Result<WriteClass, String> {
        Ok(WriteClass::PureQuery)
    }

    fn check_command(&self, _request: &CommandRequest<'_>) -> Result<CommandClass, String> {
        Ok(CommandClass::Query)
    }
}

enum Msg {
    Frame(Box<DriverFrame>),
    Violation(String),
    Eof,
}

/// One link call the driver made.
struct Call {
    link: String,
    invoke: Option<u64>,
    request: LinkRequest,
}

/// A driver process and the host side of its pipes.
struct Session {
    child: Child,
    stdin: Option<ChildStdin>,
    rx: Receiver<Msg>,
    stderr: Arc<Mutex<Vec<u8>>>,
    next_id: u64,
    /// Ids of requests sent and not yet answered.
    outstanding: Vec<u64>,
    /// Everything wrong with the driver's standard output.
    violations: Vec<String>,
    calls: Vec<Call>,
    manifest: Option<Manifest>,
    specs: Vec<LinkSpec>,
    links: LinkSet,
    /// The driver wrote a frame that is not valid; nothing more is read.
    stream_dead: bool,
}

impl Drop for Session {
    fn drop(&mut self) {
        self.stdin = None;
        let _ = self.child.kill();
        let _ = self.child.wait();
    }
}

fn scratch_dir() -> std::io::Result<PathBuf> {
    static N: AtomicU32 = AtomicU32::new(0);
    let dir = std::env::temp_dir().join(format!(
        "saw-conformance-{}-{}",
        std::process::id(),
        N.fetch_add(1, Ordering::Relaxed)
    ));
    std::fs::create_dir_all(&dir)?;
    Ok(dir)
}

impl Session {
    fn spawn(
        driver: &Path,
        args: &[String],
        work: &Path,
        manifest: Option<Manifest>,
        links: LinkSet,
    ) -> std::io::Result<Session> {
        let mut child = Command::new(driver)
            .args(args)
            .env_clear()
            .current_dir(work)
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .spawn()?;
        let stdin = child.stdin.take();
        let stdout = child.stdout.take();
        let stderr_pipe = child.stderr.take();
        let (tx, rx) = mpsc::channel();
        if let Some(mut out) = stdout {
            std::thread::spawn(move || loop {
                let msg = match read_frame_bytes(&mut out) {
                    Ok(Some(body)) => match decode_body::<DriverFrame>(&body) {
                        Ok(f) => Msg::Frame(Box::new(f)),
                        Err(e) => Msg::Violation(format!("a frame is not a driver message: {e}")),
                    },
                    Ok(None) => Msg::Eof,
                    Err(e) => Msg::Violation(format!("standard output is not framed: {e}")),
                };
                let last = !matches!(msg, Msg::Frame(_));
                if tx.send(msg).is_err() || last {
                    break;
                }
            });
        }
        let stderr = Arc::new(Mutex::new(Vec::new()));
        if let Some(mut pipe) = stderr_pipe {
            let keep = Arc::clone(&stderr);
            std::thread::spawn(move || {
                let mut buf = [0u8; 512];
                while let Ok(n) = pipe.read(&mut buf) {
                    if n == 0 {
                        break;
                    }
                    let mut t = keep.lock().unwrap_or_else(|p| p.into_inner());
                    if t.len() < STDERR_KEEP {
                        let take = n.min(STDERR_KEEP - t.len());
                        t.extend_from_slice(&buf[..take]);
                    }
                }
            });
        }
        let specs = links.specs();
        Ok(Session {
            child,
            stdin,
            rx,
            stderr,
            next_id: 1,
            outstanding: Vec::new(),
            violations: Vec::new(),
            calls: Vec::new(),
            manifest,
            specs,
            links,
            stream_dead: false,
        })
    }

    /// What the driver wrote to standard error, for a reason text.
    fn stderr_text(&self) -> String {
        let t = self.stderr.lock().unwrap_or_else(|p| p.into_inner());
        let s = String::from_utf8_lossy(&t);
        let s = s.trim();
        if s.is_empty() {
            String::new()
        } else {
            format!(" (stderr: {})", s.replace('\n', " | "))
        }
    }

    fn send(&mut self, frame: &HostFrame) -> Result<(), String> {
        let Some(stdin) = self.stdin.as_mut() else {
            return Err("the driver's input is closed".into());
        };
        write_frame(stdin, frame).map_err(|e| format!("cannot write to the driver: {e}"))
    }

    fn send_raw(&mut self, bytes: &[u8]) -> Result<(), String> {
        let Some(stdin) = self.stdin.as_mut() else {
            return Err("the driver's input is closed".into());
        };
        stdin
            .write_all(bytes)
            .and_then(|()| stdin.flush())
            .map_err(|e| format!("cannot write to the driver: {e}"))
    }

    /// Sends a request and waits at most `deadline` for its reply, serving
    /// the driver's link calls meanwhile. Returns the reply and how long it
    /// took.
    fn request(&mut self, body: Request, deadline: Duration) -> Result<(Reply, Duration), String> {
        let id = self.next_id;
        self.next_id += 1;
        let deadline_ms = u32::try_from(deadline.as_millis()).unwrap_or(u32::MAX);
        self.send(&HostFrame::Request {
            id,
            deadline_ms,
            body,
        })?;
        self.outstanding.push(id);
        let start = Instant::now();
        loop {
            let elapsed = start.elapsed();
            if elapsed >= deadline {
                return Err(format!(
                    "no reply within {} ms{}",
                    deadline.as_millis(),
                    self.stderr_text()
                ));
            }
            self.pump_links();
            let wait = (deadline - elapsed).min(Duration::from_millis(20));
            match self.rx.recv_timeout(wait) {
                Ok(Msg::Frame(frame)) => match *frame {
                    DriverFrame::Reply { id: rid, body } => {
                        if let Some(pos) = self.outstanding.iter().position(|o| *o == rid) {
                            self.outstanding.remove(pos);
                        } else {
                            self.violations.push(format!(
                                "a reply carries id {rid}, which is not outstanding"
                            ));
                        }
                        if rid == id {
                            return Ok((body, start.elapsed()));
                        }
                    }
                    DriverFrame::LinkCall {
                        call,
                        link,
                        invoke,
                        request,
                    } => self.serve_link_call(call, link, invoke, request),
                    DriverFrame::Bye { reason } => {
                        return Err(format!(
                            "the driver said bye ({}) instead of answering{}",
                            reason.unwrap_or_default(),
                            self.stderr_text()
                        ));
                    }
                    DriverFrame::Observations { .. } | DriverFrame::Log { .. } => {}
                },
                Ok(Msg::Violation(v)) => {
                    self.violations.push(v.clone());
                    self.stream_dead = true;
                    return Err(v);
                }
                Ok(Msg::Eof) | Err(RecvTimeoutError::Disconnected) => {
                    self.stream_dead = true;
                    return Err(format!(
                        "the driver closed its output instead of answering{}",
                        self.stderr_text()
                    ));
                }
                Err(RecvTimeoutError::Timeout) => {}
            }
        }
    }

    /// Hands the driver what its links have read (nothing, for the link kinds
    /// the suite scripts, except a listen-only link's bytes).
    fn pump_links(&mut self) {
        let pumped = self.links.pump();
        for (link, data) in pumped.data {
            let _ = self.send(&HostFrame::LinkData {
                link,
                data: sawbones_driver_protocol::Bytes(data),
            });
        }
    }

    fn serve_link_call(
        &mut self,
        call: u64,
        link: String,
        invoke: Option<u64>,
        request: LinkRequest,
    ) {
        let result = match self.manifest.as_ref() {
            Some(m) => {
                self.links
                    .handle_call(m, &AllowAll, None, &link, invoke, &request)
                    .0
            }
            None => LinkResult::Refused {
                reason: "the suite has no valid manifest".into(),
            },
        };
        self.calls.push(Call {
            link,
            invoke,
            request,
        });
        let _ = self.send(&HostFrame::LinkResult { call, result });
    }

    /// Waits up to `bound` for the process to exit.
    fn wait_exit(&mut self, bound: Duration) -> Option<ExitStatus> {
        let end = Instant::now() + bound;
        loop {
            match self.child.try_wait() {
                Ok(Some(status)) => return Some(status),
                Ok(None) => {}
                Err(_) => return None,
            }
            if Instant::now() >= end {
                return None;
            }
            std::thread::sleep(Duration::from_millis(10));
        }
    }

    /// The first thing wrong with the link calls made so far, if anything.
    fn undeclared_link_op(&self, manifest: &Manifest) -> Option<String> {
        for c in &self.calls {
            let Some(spec) = self.specs.iter().find(|s| s.name == c.link) else {
                return Some(format!(
                    "a call on link '{}', which was not offered",
                    c.link
                ));
            };
            if !manifest.links.contains(&spec.kind) {
                return Some(format!(
                    "a call on link '{}' of kind {:?}, which the manifest does not declare",
                    c.link, spec.kind
                ));
            }
            if c.invoke.is_some() {
                return Some(format!(
                    "a call on link '{}' names an invoke, but none was running",
                    c.link
                ));
            }
            match &c.request {
                LinkRequest::Write { frame, .. } => {
                    let Some(decl) = manifest.write(frame) else {
                        return Some(format!(
                            "a write of frame '{frame}', which is not on the manifest's write list"
                        ));
                    };
                    if spec.kind != LinkKind::Serial {
                        return Some(format!(
                            "a write on link '{}', which is not a serial link",
                            c.link
                        ));
                    }
                    if decl.setting.is_some() {
                        return Some(format!(
                            "the setting-changing write '{frame}' outside an invoke"
                        ));
                    }
                }
                LinkRequest::ReadSysfs { attribute } => {
                    if !manifest.sysfs.iter().any(|a| a == attribute) {
                        return Some(format!(
                            "a read of attribute '{attribute}', which is not on the manifest's sysfs list"
                        ));
                    }
                    if spec.kind != LinkKind::Sysfs {
                        return Some(format!(
                            "a sysfs read on link '{}', which is not a sysfs link",
                            c.link
                        ));
                    }
                }
                LinkRequest::RunCommand { command, .. } => {
                    let Some(decl) = manifest.commands.iter().find(|d| d.name == *command) else {
                        return Some(format!(
                            "a run of command '{command}', which is not on the manifest's command list"
                        ));
                    };
                    if spec.kind != LinkKind::Command {
                        return Some(format!(
                            "a command on link '{}', which is not a command link",
                            c.link
                        ));
                    }
                    if decl.effect == sawbones_driver_protocol::CommandEffect::Change {
                        return Some(format!(
                            "the changing command '{command}' outside an invoke"
                        ));
                    }
                }
            }
        }
        None
    }
}

/// Collects outcomes and fills in the ones that never ran.
struct Collector {
    done: BTreeMap<&'static str, Outcome>,
    first_failure: Option<String>,
}

impl Collector {
    fn new() -> Self {
        Self {
            done: BTreeMap::new(),
            first_failure: None,
        }
    }

    fn record(&mut self, name: &'static str, outcome: Outcome) {
        if let Outcome::Fail(why) = &outcome {
            if self.first_failure.is_none() {
                self.first_failure = Some(format!("{name}: {why}"));
            }
        }
        self.done.insert(name, outcome);
    }

    fn pass(&mut self, name: &'static str, why: impl Into<String>) {
        self.record(name, Outcome::Pass(why.into()));
    }

    fn fail(&mut self, name: &'static str, why: impl Into<String>) {
        self.record(name, Outcome::Fail(why.into()));
    }

    fn finish(mut self) -> Report {
        let because = self
            .first_failure
            .clone()
            .unwrap_or_else(|| "an earlier step".into());
        let checks = CHECK_NAMES
            .iter()
            .map(|name| Check {
                name,
                outcome: self
                    .done
                    .remove(name)
                    .unwrap_or_else(|| Outcome::Fail(format!("not run, after {because}"))),
            })
            .collect();
        Report { checks }
    }
}

fn hello_request() -> Request {
    Request::Hello {
        versions: vec![Version::CURRENT],
    }
}

fn describe_reply(r: &Reply) -> String {
    match r {
        Reply::Error { error } => format!("an error reply ({error:?})"),
        other => {
            let text = format!("{other:?}");
            let verb = text.split([' ', '{', '(']).next().unwrap_or("a reply");
            format!("a '{verb}' reply")
        }
    }
}

/// Runs the suite against `driver`, which is judged against
/// `manifest_bytes` (the manifest file the driver is installed with) and
/// offered `rig`.
pub fn run(driver: &Path, manifest_bytes: &[u8], rig: Rig) -> Report {
    let mut col = Collector::new();
    let work = match scratch_dir() {
        Ok(w) => w,
        Err(e) => {
            col.fail("driver_starts", format!("no scratch directory: {e}"));
            return col.finish();
        }
    };
    let Rig {
        args,
        settings,
        links,
    } = rig;
    let mut violations: Vec<String> = Vec::new();

    let manifest = match Manifest::parse(manifest_bytes) {
        Ok(m) => {
            col.pass(
                "manifest_valid",
                format!("{} {}", m.driver.name, m.driver.version),
            );
            Some(m)
        }
        Err(e) => {
            col.fail(
                "manifest_valid",
                format!("the manifest does not parse: {e}"),
            );
            None
        }
    };

    main_session(
        driver,
        manifest_bytes,
        &args,
        settings,
        links,
        manifest,
        &work,
        &mut col,
        &mut violations,
    );
    exit_checks(driver, &args, &work, &mut col, &mut violations);

    if violations.is_empty() {
        col.pass(
            "stdout_framed",
            "everything on standard output was a whole, valid frame",
        );
    } else {
        col.fail("stdout_framed", violations.join("; "));
    }
    let _ = std::fs::remove_dir_all(&work);
    col.finish()
}

#[allow(clippy::too_many_arguments)]
fn main_session(
    driver: &Path,
    manifest_bytes: &[u8],
    args: &[String],
    settings: BTreeMap<String, String>,
    links: LinkSet,
    manifest: Option<Manifest>,
    work: &Path,
    col: &mut Collector,
    violations: &mut Vec<String>,
) {
    let mut s = match Session::spawn(driver, args, work, manifest.clone(), links) {
        Ok(s) => s,
        Err(e) => {
            col.fail("driver_starts", format!("cannot start the driver: {e}"));
            return;
        }
    };
    col.pass("driver_starts", "started as a plain child process");
    session_steps(&mut s, manifest_bytes, settings, manifest.as_ref(), col);
    violations.append(&mut s.violations);
}

fn session_steps(
    s: &mut Session,
    manifest_bytes: &[u8],
    settings: BTreeMap<String, String>,
    manifest: Option<&Manifest>,
    col: &mut Collector,
) {
    // hello
    match s.request(hello_request(), START_DEADLINE) {
        Ok((
            Reply::Hello {
                version,
                driver_name,
                driver_version,
                ..
            },
            took,
        )) => {
            let mut wrong = Vec::new();
            if version.major != PROTOCOL_MAJOR {
                wrong.push(format!(
                    "protocol major {} (want {PROTOCOL_MAJOR})",
                    version.major
                ));
            }
            if let Some(m) = manifest {
                if driver_name != m.driver.name {
                    wrong.push(format!(
                        "driver name '{driver_name}' (the manifest says '{}')",
                        m.driver.name
                    ));
                }
                if driver_version != m.driver.version {
                    wrong.push(format!(
                        "driver version '{driver_version}' (the manifest says '{}')",
                        m.driver.version
                    ));
                }
            }
            if wrong.is_empty() {
                col.pass(
                    "handshake_hello",
                    format!(
                        "{driver_name} {driver_version}, protocol {}.{}, in {} ms",
                        version.major,
                        version.minor,
                        took.as_millis()
                    ),
                );
            } else {
                col.fail("handshake_hello", wrong.join("; "));
            }
        }
        Ok((other, _)) => col.fail(
            "handshake_hello",
            format!("hello was answered with {}", describe_reply(&other)),
        ),
        Err(e) => {
            col.fail("handshake_hello", e);
            return;
        }
    }

    stage2(s, col);

    // describe
    match s.request(Request::Describe {}, REPLY_DEADLINE) {
        Ok((Reply::Describe { manifest: text }, _)) => {
            if text.as_bytes() == manifest_bytes {
                col.pass(
                    "handshake_manifest",
                    format!(
                        "describe is the manifest file, byte for byte (sha256 {})",
                        crate::sha256_hex(manifest_bytes)
                    ),
                );
            } else {
                col.fail(
                    "handshake_manifest",
                    format!(
                        "describe is {} bytes with sha256 {}; the manifest file is {} bytes with sha256 {}",
                        text.len(),
                        crate::sha256_hex(text.as_bytes()),
                        manifest_bytes.len(),
                        crate::sha256_hex(manifest_bytes)
                    ),
                );
            }
        }
        Ok((other, _)) => col.fail(
            "handshake_manifest",
            format!("describe was answered with {}", describe_reply(&other)),
        ),
        Err(e) => {
            col.fail("handshake_manifest", e);
            return;
        }
    }

    // probe and open
    let specs = s.specs.clone();
    let opened = probe_and_open(s, specs, settings, col);
    if opened {
        polls(s, manifest, col);
    }
    if let Some(m) = manifest {
        match s.undeclared_link_op(m) {
            None => col.pass(
                "link_ops_declared",
                format!("{} link calls, all declared", s.calls.len()),
            ),
            Some(why) => col.fail("link_ops_declared", why),
        }
    }
    if opened {
        match s.request(Request::Health {}, REPLY_DEADLINE) {
            Ok((Reply::Health { .. }, took)) => {
                col.pass(
                    "health_answers",
                    format!("answered in {} ms", took.as_millis()),
                );
            }
            Ok((other, _)) => col.fail(
                "health_answers",
                format!("health was answered with {}", describe_reply(&other)),
            ),
            Err(e) => col.fail("health_answers", e),
        }
    }
    close(s, col);
}

#[cfg(target_os = "linux")]
fn stage2(s: &mut Session, col: &mut Collector) {
    use crate::sandbox::{own_filter_count, seccomp_status_of, STAGE2_FILTERS};
    let Some(baseline) = own_filter_count() else {
        col.fail(
            "stage2_sandbox",
            "the kernel does not report seccomp filters",
        );
        return;
    };
    let pid = s.child.id().to_string();
    let end = Instant::now() + REPLY_DEADLINE;
    let mut seen = None;
    loop {
        seen = seccomp_status_of(&pid).or(seen);
        if seen.is_some_and(|st| st.mode == 2 && st.filters >= baseline + STAGE2_FILTERS) {
            col.pass(
                "stage2_sandbox",
                "the driver installed its own seccomp filter",
            );
            return;
        }
        if Instant::now() >= end {
            break;
        }
        std::thread::sleep(Duration::from_millis(10));
    }
    col.fail(
        "stage2_sandbox",
        "the driver did not install its own seccomp filter (second sandbox stage)",
    );
}

#[cfg(not(target_os = "linux"))]
fn stage2(_s: &mut Session, col: &mut Collector) {
    col.pass("stage2_sandbox", "not checked on this platform");
}

fn probe_and_open(
    s: &mut Session,
    specs: Vec<LinkSpec>,
    settings: BTreeMap<String, String>,
    col: &mut Collector,
) -> bool {
    match s.request(
        Request::Probe {
            links: specs.clone(),
        },
        REPLY_DEADLINE,
    ) {
        Ok((
            Reply::Probe {
                result: ProbeResult::Present,
                ..
            },
            _,
        )) => {}
        Ok((Reply::Probe { result, reason, .. }, _)) => {
            col.fail(
                "probe_and_open",
                format!("probe said {result:?} ({})", reason.unwrap_or_default()),
            );
            return false;
        }
        Ok((other, _)) => {
            col.fail(
                "probe_and_open",
                format!("probe was answered with {}", describe_reply(&other)),
            );
            return false;
        }
        Err(e) => {
            col.fail("probe_and_open", format!("probe: {e}"));
            return false;
        }
    }
    let Ok(id) = Ident::new(INSTRUMENT_ID) else {
        col.fail("probe_and_open", "the suite's instrument id is not valid");
        return false;
    };
    match s.request(
        Request::Open {
            instrument_id: id.clone(),
            links: specs,
            settings,
        },
        REPLY_DEADLINE,
    ) {
        Ok((Reply::Open { identity }, took)) => {
            if identity.instrument_id == id {
                col.pass(
                    "probe_and_open",
                    format!(
                        "present; opened as '{INSTRUMENT_ID}' in {} ms",
                        took.as_millis()
                    ),
                );
                true
            } else {
                col.fail(
                    "probe_and_open",
                    format!(
                        "open gave the identity of '{}', not of '{INSTRUMENT_ID}'",
                        identity.instrument_id.as_str()
                    ),
                );
                false
            }
        }
        Ok((other, _)) => {
            col.fail(
                "probe_and_open",
                format!("open was answered with {}", describe_reply(&other)),
            );
            false
        }
        Err(e) => {
            col.fail("probe_and_open", format!("open: {e}"));
            false
        }
    }
}

fn polls(s: &mut Session, manifest: Option<&Manifest>, col: &mut Collector) {
    let mut observations = Vec::new();
    let mut slowest = Duration::ZERO;
    let mut late: Option<String> = None;
    for n in 1..=POLLS {
        match s.request(Request::Read {}, REPLY_DEADLINE) {
            Ok((
                Reply::Read {
                    observations: o, ..
                },
                took,
            )) => {
                slowest = slowest.max(took);
                observations.extend(o);
            }
            // An error reply is an answer: a device can fail a read.
            Ok((Reply::Error { .. } | Reply::Unsupported {}, took)) => slowest = slowest.max(took),
            Ok((other, _)) => {
                late = Some(format!(
                    "read {n} was answered with {}",
                    describe_reply(&other)
                ));
                break;
            }
            Err(e) => {
                late = Some(format!("read {n}: {e}"));
                break;
            }
        }
    }
    match late {
        None => col.pass(
            "poll_deadline",
            format!(
                "{POLLS} reads, slowest {} ms, deadline {} ms",
                slowest.as_millis(),
                REPLY_DEADLINE.as_millis()
            ),
        ),
        Some(why) => col.fail("poll_deadline", why),
    }
    let Some(m) = manifest else {
        col.fail(
            "channels_declared",
            "there is no valid manifest to judge the channels against",
        );
        return;
    };
    let mut bad = Vec::new();
    for o in &observations {
        let source = o.source_id.as_str();
        let Some(channel) = source
            .strip_prefix(INSTRUMENT_ID)
            .and_then(|r| r.strip_prefix('/'))
        else {
            bad.push(format!("'{source}' is not under the instrument id"));
            continue;
        };
        let Some(decl) = m.channel(channel) else {
            bad.push(format!("channel '{channel}' is not declared"));
            continue;
        };
        if !decl.accepts(&o.quantity, o.unit.as_ref(), o.value.as_f64()) {
            bad.push(format!(
                "channel '{channel}' reported {} {} {}, which the manifest does not declare (declared {}, {}, {} to {})",
                o.quantity.as_str(),
                o.unit.as_ref().map_or("(no unit)", |u| u.as_str()),
                o.value.text(),
                decl.quantity.as_str(),
                decl.unit.as_ref().map_or("(no unit)", |u| u.as_str()),
                decl.min.as_deref().unwrap_or("-"),
                decl.max.as_deref().unwrap_or("-"),
            ));
        } else if o.provenance.broker.len() > sawbones_instrument::RAW_TEXT_MAX_BYTES {
            bad.push(format!("channel '{channel}' carries over-long raw text"));
        }
    }
    bad.dedup();
    if bad.is_empty() {
        col.pass(
            "channels_declared",
            format!(
                "{} observations, all on declared channels",
                observations.len()
            ),
        );
    } else {
        bad.truncate(4);
        col.fail("channels_declared", bad.join("; "));
    }
}

fn close(s: &mut Session, col: &mut Collector) {
    match s.request(Request::Close {}, REPLY_DEADLINE) {
        Ok((Reply::Close {}, _)) => match s.wait_exit(EXIT_BOUND) {
            Some(_) => col.pass("close_verb", "close was acknowledged and the driver exited"),
            None => col.fail(
                "close_verb",
                format!(
                    "the driver was still running {} ms after it acknowledged close",
                    EXIT_BOUND.as_millis()
                ),
            ),
        },
        Ok((other, _)) => col.fail(
            "close_verb",
            format!("close was answered with {}", describe_reply(&other)),
        ),
        Err(e) => col.fail("close_verb", e),
    }
}

/// A fresh driver, already through `hello`, for the checks that end it badly.
fn started(driver: &Path, args: &[String], work: &Path) -> Result<Session, String> {
    let mut s = Session::spawn(driver, args, work, None, LinkSet::new())
        .map_err(|e| format!("cannot start the driver: {e}"))?;
    match s.request(hello_request(), START_DEADLINE) {
        Ok((Reply::Hello { .. }, _)) => Ok(s),
        Ok((other, _)) => Err(format!(
            "hello was answered with {}",
            describe_reply(&other)
        )),
        Err(e) => Err(format!("hello: {e}")),
    }
}

fn exit_checks(
    driver: &Path,
    args: &[String],
    work: &Path,
    col: &mut Collector,
    violations: &mut Vec<String>,
) {
    let bound = EXIT_BOUND.as_millis();

    // Input closed.
    match started(driver, args, work) {
        Err(e) => col.fail("exits_on_stdin_close", e),
        Ok(mut s) => {
            s.stdin = None;
            match s.wait_exit(EXIT_BOUND) {
                Some(st) => col.pass(
                    "exits_on_stdin_close",
                    format!("exited ({st}) when its input closed"),
                ),
                None => col.fail(
                    "exits_on_stdin_close",
                    format!("still running {bound} ms after its input closed"),
                ),
            }
            violations.append(&mut s.violations);
        }
    }

    // A length prefix over the limit.
    match started(driver, args, work) {
        Err(e) => col.fail("malformed_length", e),
        Ok(mut s) => {
            let sent = s.send_raw(&[0xFF, 0xFF, 0xFF, 0xFF]);
            match (sent, s.wait_exit(EXIT_BOUND)) {
                (_, Some(st)) => col.pass(
                    "malformed_length",
                    format!("exited ({st}) on a length prefix over the limit"),
                ),
                (Err(e), None) => col.fail("malformed_length", e),
                (Ok(()), None) => col.fail(
                    "malformed_length",
                    format!("still running {bound} ms after a length prefix over the limit"),
                ),
            }
            violations.append(&mut s.violations);
        }
    }

    // A body that is not a message, then a good request.
    match started(driver, args, work) {
        Err(e) => col.fail("malformed_json", e),
        Ok(mut s) => {
            let junk = b"{\"type\": not json";
            let mut bytes = Vec::new();
            bytes.extend_from_slice(&(junk.len() as u32).to_be_bytes());
            bytes.extend_from_slice(junk);
            if let Err(e) = s.send_raw(&bytes) {
                col.fail("malformed_json", e);
                return;
            }
            // Either it exits, or it refuses the frame and answers this.
            let outcome = match s.request(Request::Health {}, EXIT_BOUND) {
                Ok((reply, _)) => Ok(format!(
                    "refused the frame and went on: {}",
                    describe_reply(&reply)
                )),
                Err(e) => match s.wait_exit(Duration::from_millis(100)) {
                    Some(st) => Ok(format!("exited ({st}) on a body that is not a message")),
                    None => Err(format!(
                        "neither exited nor answered within {bound} ms of a body that is not a message ({e})"
                    )),
                },
            };
            match outcome {
                Ok(why) => col.pass("malformed_json", why),
                Err(why) => col.fail("malformed_json", why),
            }
            violations.append(&mut s.violations);
        }
    }
}
