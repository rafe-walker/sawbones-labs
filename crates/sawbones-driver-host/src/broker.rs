//! Link brokering. The host owns every link; the driver gets bytes
//! (`link_data`) and may ask for a write (`link_call`), which the host checks
//! before it touches the link.
//!
//! A write goes through, in order:
//!
//! 1. the frame must be on the admitted manifest's write list, and the host
//!    builds the bytes itself from its fixed command and typed slots
//!    (`WriteDecl::render`), which refuses `;`, line breaks and anything but
//!    printable ASCII;
//! 2. the link must be a `serial` link (a listen-only link has no write);
//! 3. the [`WriteCheck`] must allow the frame. In this step the check is a
//!    trait with a deny-all default; the SCPI safety table that implements it
//!    for meters is step 2 (`standards/`). **A family with no table gets no
//!    writes at all.**
//! 4. unless the check marks the frame a pure query, the call must carry the
//!    `id` of the `invoke` that is running now.
//!
//! Three refused writes withhold the instrument.
//!
//! A `sysfs` link is read only. A `read_sysfs` call must name an attribute on
//! the manifest's `sysfs` list, and [`crate::sysfs`] reads it with
//! `openat2(RESOLVE_BENEATH)` and a bounded read. A name that is not on the
//! list, not a plain file name, or that resolves outside the directory is a
//! refusal and counts like a refused write; an attribute that is not there, or
//! a read that failed, is not (a hwmon driver lacks channels, and a device
//! that stops answering is not the driver's doing).

use std::collections::{BTreeMap, BTreeSet};

use sawbones_driver_protocol::{
    Bytes, CommandEffect, LinkKind, LinkRequest, LinkResult, Manifest, WriteDecl, SYSFS_ABSENT,
};
use sawbones_instrument::{ConfigEffect, Link, ListenLink};

use crate::command::{CommandLink, ExecLimits};
use crate::dial::DialTable;
use crate::dial::MAX_REPLY;
use crate::sysfs::{SysfsLink, SysfsRead};

/// What a frame is, to the safety table.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum WriteClass {
    /// A query with no effect on the instrument's state. Allowed outside an
    /// `invoke`.
    PureQuery,
    /// Anything else. Allowed only inside the running `invoke` it names.
    Stateful,
}

/// A write the host is about to make, for the [`WriteCheck`] to judge.
#[derive(Debug)]
pub struct WriteRequest<'a> {
    /// The driver family (the manifest's driver name).
    pub family: &'a str,
    /// The write list entry's name.
    pub frame: &'a str,
    /// The bytes the host built, with the line ending.
    pub bytes: &'a [u8],
    /// The effect class the manifest claims. The table's class can only be
    /// higher.
    pub claimed_effect: ConfigEffect,
}

/// What a command line is, to the safety table. Ordered: the table's class
/// and the manifest's claimed one are combined by taking the higher.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
pub enum CommandClass {
    /// Reads, and changes nothing. Allowed outside an `invoke`.
    Query,
    /// Opens or keeps the daemon's link to the one configured device and
    /// changes nothing on it. Allowed outside an `invoke`, because the reader
    /// could not read without it; only where the table lists it.
    Link,
    /// Changes something (a D-Bus `WriteValue` or `Set`). Allowed only inside
    /// the running `invoke` it names, and only if the table lists it.
    Stateful,
}

impl From<CommandEffect> for CommandClass {
    fn from(e: CommandEffect) -> Self {
        match e {
            CommandEffect::Query => CommandClass::Query,
            CommandEffect::Link => CommandClass::Link,
            CommandEffect::Change => CommandClass::Stateful,
        }
    }
}

/// A command line the host is about to run, for the [`WriteCheck`] to judge.
#[derive(Debug)]
pub struct CommandRequest<'a> {
    /// The driver family (the manifest's driver name).
    pub family: &'a str,
    /// The manifest's name for the command.
    pub command: &'a str,
    /// The program, by the manifest's name for it.
    pub program: &'a str,
    /// The argument vector the host built, after the slots were filled.
    pub argv: &'a [String],
    /// The effect class the manifest claims. The table's class can only be
    /// higher.
    pub claimed_effect: CommandEffect,
}

/// The safety table, as the host sees it. Implemented in step 2 from reviewed
/// data under `standards/`; here a trait so the binding and the plumbing can
/// be built and tested.
pub trait WriteCheck: Send {
    /// Judges one frame. `Err` is a refusal, with a reason (host text).
    fn check(&self, request: &WriteRequest<'_>) -> Result<WriteClass, String>;

    /// Judges one command line for a `command` link (#534, steps 7 and 8).
    /// `Err` is a refusal, with a reason (host text). The default refuses
    /// everything: **a family with no table runs no commands at all**.
    fn check_command(&self, _request: &CommandRequest<'_>) -> Result<CommandClass, String> {
        Err("no safety table for this family".into())
    }

    /// The dial table for this family (#586), if it has one: the host then
    /// records the meter's own reply to the dial query and judges the
    /// driver's reported dial against it. `None` (the default): the family
    /// has no dial table and the driver's word, through the manifest, stands.
    fn dial_table(&self) -> Option<&DialTable> {
        None
    }
}

/// The default: no table, so no writes at all.
#[derive(Debug, Default, Clone, Copy)]
pub struct DenyAllWrites;

impl WriteCheck for DenyAllWrites {
    fn check(&self, _request: &WriteRequest<'_>) -> Result<WriteClass, String> {
        Err("no safety table for this family".into())
    }
}

/// A table of exact frames, for tests and for simple families: the bytes
/// must be listed, as a query or as a stateful write.
#[derive(Debug, Default, Clone)]
pub struct StaticWriteCheck {
    queries: BTreeSet<Vec<u8>>,
    stateful: BTreeSet<Vec<u8>>,
}

impl StaticWriteCheck {
    /// An empty table (refuses everything).
    pub fn new() -> Self {
        Self::default()
    }

    /// Allows `bytes` as a pure query.
    pub fn query(mut self, bytes: &[u8]) -> Self {
        self.queries.insert(bytes.to_vec());
        self
    }

    /// Allows `bytes` as a stateful write.
    pub fn stateful(mut self, bytes: &[u8]) -> Self {
        self.stateful.insert(bytes.to_vec());
        self
    }
}

impl WriteCheck for StaticWriteCheck {
    fn check(&self, request: &WriteRequest<'_>) -> Result<WriteClass, String> {
        if self.queries.contains(request.bytes) {
            Ok(WriteClass::PureQuery)
        } else if self.stateful.contains(request.bytes) {
            Ok(WriteClass::Stateful)
        } else {
            Err("frame is not in the safety table".into())
        }
    }
}

/// A link the host holds.
pub enum HostLink {
    /// Can be read and written (a meter's serial port).
    Serial(Box<dyn Link + Send>),
    /// Can only be read (a tap).
    Listen(Box<dyn ListenLink + Send>),
    /// A directory of kernel attributes, read on request and never written.
    Sysfs(SysfsLink),
    /// Fixed command lines the daemon runs on request (`ethtool -S`, `busctl`
    /// calls), through the family's safety table.
    Command(CommandLink),
}

impl HostLink {
    /// What the driver is told this link is.
    pub fn kind(&self) -> LinkKind {
        match self {
            HostLink::Serial(_) => LinkKind::Serial,
            HostLink::Listen(_) => LinkKind::SerialListen,
            HostLink::Sysfs(_) => LinkKind::Sysfs,
            HostLink::Command(_) => LinkKind::Command,
        }
    }

    fn read(&mut self, buf: &mut [u8], timeout: std::time::Duration) -> std::io::Result<usize> {
        match self {
            HostLink::Serial(l) => l.read(buf, timeout),
            HostLink::Listen(l) => l.read(buf, timeout),
            // Nothing arrives by itself: the driver asks for each attribute
            // or command.
            HostLink::Sysfs(_) | HostLink::Command(_) => Ok(0),
        }
    }
}

/// The links of one instrument, by name.
#[derive(Default)]
pub struct LinkSet {
    links: BTreeMap<String, HostLink>,
    /// Per serial link: what the host expects, for the dial check.
    tracks: BTreeMap<String, Track>,
    /// A link read failed since it was last taken; true if one said the
    /// device is gone.
    failures: Option<bool>,
    /// The symbolic errno of the refusal the last `handle_call` made, if the
    /// kernel was behind it (#666); taken by the caller for its log line.
    last_errno: Option<&'static str>,
}

/// Linux `ENODEV`: the device went away.
const ENODEV: i32 = 19;

/// Most other queries remembered per link, and most dial replies kept per
/// poll. Past either, the poll's dial track is poisoned.
const MAX_TRACKED: usize = 32;
const MAX_DIAL_REPLIES: usize = 8;

/// What the host wrote on a link, for the dial check.
#[derive(Clone, Copy, PartialEq, Eq)]
enum Wrote {
    /// The dial query.
    Dial,
    /// Another pure query: it will be answered, and the dial check does not
    /// read the answer.
    OtherQuery,
    /// A state change: no reply.
    Stateful,
}

/// Tells which reply lines answer the dial query, and only trusts a clean
/// exchange: the dial query written while nothing else was outstanding,
/// answered by exactly one complete line before any other write. Anything
/// else (another write while the dial query is open, an unasked or extra
/// line, an overlong line, too many queries or replies, a reply that never
/// came, a partial line cut by a reset) poisons the track for the poll: the
/// dial is unknown, and nobody is accused.
#[derive(Default)]
struct Track {
    /// The dial query is written and its line has not completed.
    awaiting: bool,
    /// Other pure queries written and not yet answered.
    others: usize,
    line: Vec<u8>,
    overflow: bool,
    /// After a reset: skip bytes through the first line end.
    discarding: bool,
    poisoned: bool,
    /// Whole reply lines to the dial query, one per clean exchange.
    replies: Vec<Vec<u8>>,
}

impl Track {
    fn wrote(&mut self, what: Wrote) {
        match what {
            Wrote::Dial => {
                if self.awaiting || self.others > 0 || !self.line.is_empty() {
                    self.poisoned = true;
                }
                self.awaiting = true;
            }
            Wrote::OtherQuery => {
                if self.awaiting {
                    self.poisoned = true;
                }
                self.others += 1;
                if self.others >= MAX_TRACKED {
                    self.poisoned = true;
                    self.others = MAX_TRACKED;
                }
            }
            Wrote::Stateful => {
                if self.awaiting {
                    self.poisoned = true;
                }
            }
        }
    }

    fn feed(&mut self, data: &[u8]) {
        for &b in data {
            if self.discarding {
                if b == b'\n' {
                    self.discarding = false;
                }
                continue;
            }
            if b != b'\n' {
                if self.line.len() < MAX_REPLY {
                    self.line.push(b);
                } else {
                    self.overflow = true;
                }
                continue;
            }
            if self.awaiting {
                self.awaiting = false;
                if self.overflow || self.replies.len() >= MAX_DIAL_REPLIES {
                    self.poisoned = true;
                } else {
                    let mut l = std::mem::take(&mut self.line);
                    l.push(b'\n');
                    self.replies.push(l);
                }
            } else if self.others > 0 {
                self.others -= 1;
            } else {
                // A line nobody asked for.
                self.poisoned = true;
            }
            self.line.clear();
            self.overflow = false;
        }
    }

    /// The start of a poll. What was left open (a reply that never came, or
    /// queries not answered) leaves this poll poisoned, since a late reply
    /// could be taken for a new one. A partial line is discarded through its
    /// end.
    fn reset(&mut self) {
        let unsettled = self.awaiting || self.others > 0;
        self.discarding = !self.line.is_empty() || self.overflow;
        self.line.clear();
        self.overflow = false;
        self.awaiting = false;
        self.others = 0;
        self.replies.clear();
        self.poisoned = unsettled;
    }
}

/// The dial replies of one poll.
pub(crate) struct DialSeen {
    /// Whole reply lines, from clean exchanges.
    pub replies: Vec<Vec<u8>>,
    /// False if anything made the exchange ambiguous.
    pub clean: bool,
}

/// What came of reading the links once.
pub(crate) struct Pumped {
    /// `(link name, bytes)` read.
    pub data: Vec<(String, Vec<u8>)>,
    /// Links whose read failed.
    pub errors: u64,
}

impl LinkSet {
    /// No links.
    pub fn new() -> Self {
        Self::default()
    }

    /// Adds a link under `name`.
    pub fn with(mut self, name: &str, link: HostLink) -> Self {
        self.links.insert(name.to_owned(), link);
        self
    }

    /// The names and kinds, for `probe` and `open`.
    pub fn specs(&self) -> Vec<sawbones_driver_protocol::LinkSpec> {
        self.links
            .iter()
            .map(|(name, l)| sawbones_driver_protocol::LinkSpec {
                name: name.clone(),
                kind: l.kind(),
            })
            .collect()
    }

    /// Reads whatever each link has right now, without waiting.
    pub(crate) fn pump(&mut self) -> Pumped {
        let mut out = Pumped {
            data: Vec::new(),
            errors: 0,
        };
        let mut buf = [0u8; 512];
        for (name, link) in &mut self.links {
            match link.read(&mut buf, std::time::Duration::from_millis(1)) {
                Ok(0) => {}
                Ok(n) => {
                    if let Some(t) = self.tracks.get_mut(name) {
                        t.feed(&buf[..n]);
                    }
                    out.data.push((name.clone(), buf[..n].to_vec()));
                }
                Err(e) => {
                    out.errors += 1;
                    // A device node that is gone (`NotFound`, or `ENODEV`: a
                    // USB adapter unplugged mid-read) is told from any other
                    // failure, as the radar reader tells them.
                    let gone = e.kind() == std::io::ErrorKind::NotFound
                        || e.raw_os_error() == Some(ENODEV);
                    self.failures = Some(self.failures.unwrap_or(false) || gone);
                }
            }
        }
        out
    }

    /// Whether a link read failed since this was last asked: `Some(true)` if
    /// the device is gone, `Some(false)` for any other failure, `None` if
    /// none failed. Clears what it reports.
    pub(crate) fn take_link_failure(&mut self) -> Option<bool> {
        self.failures.take()
    }

    /// Forgets the dial replies and the open queries: the start of a poll.
    /// Whatever was open is not trusted, and a partial line is discarded.
    pub(crate) fn reset_dial(&mut self) {
        for t in self.tracks.values_mut() {
            t.reset();
        }
    }

    /// The raw replies to the dial query seen since the last reset, and
    /// whether every link's track was clean. An unclean track (or a dial
    /// query still unanswered) gives no replies.
    pub(crate) fn take_dial(&mut self) -> DialSeen {
        let mut seen = DialSeen {
            replies: Vec::new(),
            clean: true,
        };
        for t in self.tracks.values_mut() {
            if t.poisoned || t.awaiting {
                seen.clean = false;
            }
            seen.replies.append(&mut t.replies);
        }
        if !seen.clean {
            seen.replies.clear();
        }
        seen
    }

    /// The symbolic errno behind the refusal the last [`Self::handle_call`]
    /// made, if any (taken: a second call returns `None`).
    pub(crate) fn take_errno(&mut self) -> Option<&'static str> {
        self.last_errno.take()
    }

    /// Handles one driver link call. The second value is true if the call
    /// was a refused write (counted by the caller).
    pub(crate) fn handle_call(
        &mut self,
        manifest: &Manifest,
        check: &dyn WriteCheck,
        running_invoke: Option<u64>,
        link: &str,
        invoke: Option<u64>,
        request: &LinkRequest,
    ) -> (LinkResult, bool) {
        self.last_errno = None;
        let refuse = |reason: &str| {
            (
                LinkResult::Refused {
                    reason: reason.to_owned(),
                },
                true,
            )
        };
        let (frame, args) = match request {
            LinkRequest::Write { frame, args } => (frame, args),
            LinkRequest::ReadSysfs { attribute } => {
                if !manifest.sysfs.iter().any(|a| a == attribute) {
                    return refuse("attribute is not on the manifest's sysfs list");
                }
                let Some(HostLink::Sysfs(dir)) = self.links.get(link) else {
                    return refuse("link is unknown or is not a sysfs link");
                };
                return match dir.read(attribute) {
                    SysfsRead::Data(data) => (LinkResult::Data { data: Bytes(data) }, false),
                    SysfsRead::Absent => (
                        LinkResult::Failed {
                            reason: SYSFS_ABSENT.to_owned(),
                        },
                        false,
                    ),
                    SysfsRead::Refused(r) => {
                        self.last_errno = r.errno;
                        refuse(r.reason)
                    }
                    SysfsRead::Failed(reason) => (LinkResult::Failed { reason }, false),
                };
            }
            LinkRequest::RunCommand { command, args } => {
                let Some(decl) = manifest.commands.iter().find(|c| c.name == *command) else {
                    return refuse("command is not on the manifest's command list");
                };
                let Some(HostLink::Command(cmd)) = self.links.get_mut(link) else {
                    return refuse("link is unknown or is not a command link");
                };
                let argv = match decl.render(args, cmd.fixed_values()) {
                    Ok(a) => a,
                    Err(e) => return refuse(&e),
                };
                let Some(program) = cmd.path_of(&decl.program).map(std::path::Path::to_path_buf)
                else {
                    return refuse("the link does not allow this program");
                };
                let table = match check.check_command(&CommandRequest {
                    family: &manifest.driver.name,
                    command: &decl.name,
                    program: &decl.program,
                    argv: &argv,
                    claimed_effect: decl.effect,
                }) {
                    Ok(c) => c,
                    Err(reason) => return refuse(&reason),
                };
                let class = table.max(CommandClass::from(decl.effect));
                if class == CommandClass::Stateful && (invoke.is_none() || invoke != running_invoke)
                {
                    return refuse("a command that changes state needs the running invoke");
                }
                let limits = ExecLimits {
                    max_stdout_bytes: decl.max_stdout_bytes as usize,
                    deadline: std::time::Duration::from_millis(u64::from(decl.deadline_ms)),
                };
                return (cmd.run(&program, &argv, &limits), false);
            }
        };
        let Some(decl) = manifest.write(frame) else {
            return refuse("frame is not on the manifest's write list");
        };
        let bytes: Vec<u8> = match WriteDecl::render(decl, args) {
            Ok(b) => b,
            Err(e) => return refuse(&e),
        };
        let Some(HostLink::Serial(_)) = self.links.get(link) else {
            return refuse("link is unknown or cannot be written");
        };
        let class = match check.check(&WriteRequest {
            family: &manifest.driver.name,
            frame,
            bytes: &bytes,
            claimed_effect: decl.effect,
        }) {
            Ok(c) => c,
            Err(reason) => return refuse(&reason),
        };
        if class == WriteClass::Stateful && (invoke.is_none() || invoke != running_invoke) {
            return refuse("a write that changes state needs the running invoke");
        }
        let Some(HostLink::Serial(l)) = self.links.get_mut(link) else {
            return refuse("link is unknown or cannot be written");
        };
        match l.write_all(&bytes) {
            Ok(()) => {
                if let Some(table) = check.dial_table() {
                    let what = match class {
                        WriteClass::PureQuery if table.is_query(&bytes) => Wrote::Dial,
                        WriteClass::PureQuery => Wrote::OtherQuery,
                        WriteClass::Stateful => Wrote::Stateful,
                    };
                    self.tracks.entry(link.to_owned()).or_default().wrote(what);
                }
                (LinkResult::Written, false)
            }
            Err(e) => (
                LinkResult::Failed {
                    reason: format!("write failed: {}", e.kind()),
                },
                false,
            ),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::simkit::SIM_MANIFEST;
    use sawbones_instrument::{ScriptedLink, Step};

    fn manifest() -> Manifest {
        Manifest::parse(SIM_MANIFEST.as_bytes()).unwrap()
    }

    fn write(frame: &str, args: &[&str]) -> LinkRequest {
        LinkRequest::Write {
            frame: frame.into(),
            args: args.iter().map(|a| (*a).to_owned()).collect(),
        }
    }

    fn links(steps: Vec<Step>) -> LinkSet {
        LinkSet::new().with("port", HostLink::Serial(Box::new(ScriptedLink::new(steps))))
    }

    fn refused(r: &(LinkResult, bool)) -> bool {
        r.1 && matches!(r.0, LinkResult::Refused { .. })
    }

    #[test]
    fn a_query_passes_anywhere_and_a_stateful_write_needs_the_running_invoke() {
        let m = manifest();
        let check = StaticWriteCheck::new()
            .query(b"*IDN?\n")
            .stateful(b"CONF:res\n");
        let mut set = links(vec![
            Step::Expect(b"*IDN?\n".to_vec()),
            Step::Expect(b"CONF:res\n".to_vec()),
        ]);
        let q = set.handle_call(&m, &check, None, "port", None, &write("idn", &[]));
        assert_eq!(q, (LinkResult::Written, false));
        let c = write("conf", &["res"]);
        // No invoke named, or one that is not the running one, or none running.
        assert!(refused(&set.handle_call(
            &m,
            &check,
            Some(5),
            "port",
            None,
            &c
        )));
        assert!(refused(&set.handle_call(
            &m,
            &check,
            Some(5),
            "port",
            Some(4),
            &c
        )));
        assert!(refused(&set.handle_call(
            &m,
            &check,
            None,
            "port",
            Some(5),
            &c
        )));
        let ok = set.handle_call(&m, &check, Some(5), "port", Some(5), &c);
        assert_eq!(ok, (LinkResult::Written, false));
    }

    #[test]
    fn unknown_frames_bad_slots_and_unknown_links_are_refused() {
        let m = manifest();
        let check = StaticWriteCheck::new()
            .query(b"*IDN?\n")
            .stateful(b"CONF:res\n");
        let mut set = links(vec![]);
        for (link, req) in [
            ("port", write("reset", &[])),
            ("port", write("conf", &["res;*RST"])),
            ("port", write("conf", &["curr"])),
            ("port", write("conf", &[])),
            ("nope", write("idn", &[])),
        ] {
            assert!(refused(&set.handle_call(
                &m,
                &check,
                Some(1),
                link,
                Some(1),
                &req
            )));
        }
    }

    #[test]
    fn a_listen_link_cannot_be_written_and_no_table_means_no_writes() {
        let m = manifest();
        let mut tap = LinkSet::new().with(
            "port",
            HostLink::Listen(Box::new(ScriptedLink::new(vec![]))),
        );
        let allow = StaticWriteCheck::new().query(b"*IDN?\n");
        assert!(refused(&tap.handle_call(
            &m,
            &allow,
            None,
            "port",
            None,
            &write("idn", &[])
        )));
        let mut set = links(vec![]);
        assert!(refused(&set.handle_call(
            &m,
            &DenyAllWrites,
            None,
            "port",
            None,
            &write("idn", &[])
        )));
    }

    /// #534 step 5: the radar's link is `serial_listen`. Whatever the
    /// manifest lists, whatever the safety table allows and whichever invoke
    /// is running, a write on it is a refusal that counts toward withholding,
    /// and nothing reaches the port (a listen link has no write method).
    #[test]
    fn regression_534_a_radar_driver_cannot_write_its_listen_only_port() {
        let m = manifest();
        let mut port = LinkSet::new().with(
            "port",
            HostLink::Listen(Box::new(ScriptedLink::new(vec![]))),
        );
        let allow = StaticWriteCheck::new()
            .query(b"*IDN?\n")
            .stateful(b"CONF:res\n");
        for (frame, args) in [("idn", &[][..]), ("conf", &["res"][..])] {
            let r = port.handle_call(&m, &allow, Some(7), "port", Some(7), &write(frame, args));
            assert!(refused(&r), "{frame}: {r:?}");
        }
        let kinds: Vec<_> = port.specs().into_iter().map(|s| s.kind).collect();
        assert_eq!(kinds, [LinkKind::SerialListen]);
    }

    mod command {
        use super::*;
        use crate::command::{ExecOutput, ScriptedExec};
        use crate::commands::CommandTable;
        use sawbones_driver_protocol::{CommandDecl, CommandEffect, Slot};

        const DEV: &str = "/org/bluez/hci0/dev_00_00_5E_00_53_01";

        fn decl(name: &str, argv: &[&str], effect: CommandEffect) -> CommandDecl {
            CommandDecl {
                name: name.to_owned(),
                program: "busctl".to_owned(),
                argv: argv.iter().map(|a| (*a).to_owned()).collect(),
                slots: vec![Slot::Int {
                    name: "timeout".to_owned(),
                    min: 1,
                    max: 10,
                }],
                fixed: vec!["device".to_owned()],
                effect,
                max_stdout_bytes: 1024,
                deadline_ms: 1000,
            }
        }

        fn with_commands() -> Manifest {
            let mut base = manifest();
            base.driver.name = "pinecil.v2".to_owned();
            Manifest {
                commands: vec![
                    decl(
                        "connect",
                        &[
                            "--system",
                            "--json=short",
                            "--no-pager",
                            "--timeout={timeout}",
                            "call",
                            "org.bluez",
                            "{device}",
                            "org.bluez.Device1",
                            "Connect",
                        ],
                        CommandEffect::Link,
                    ),
                    decl(
                        "lie",
                        &[
                            "--system",
                            "--json=short",
                            "--no-pager",
                            "--timeout={timeout}",
                            "call",
                            "org.bluez",
                            "{device}",
                            "org.bluez.Device1",
                            "Disconnect",
                        ],
                        CommandEffect::Query,
                    ),
                ],
                ..base
            }
        }

        fn set(exec: ScriptedExec) -> LinkSet {
            LinkSet::new().with(
                "bluez",
                HostLink::Command(
                    crate::command::CommandLink::new(exec)
                        .program("busctl", "/usr/bin/busctl")
                        .fixed("device", DEV),
                ),
            )
        }

        fn run(name: &str) -> LinkRequest {
            LinkRequest::RunCommand {
                command: name.to_owned(),
                args: vec!["5".to_owned()],
            }
        }

        #[test]
        fn a_listed_command_runs_with_the_daemons_object_path_and_no_invoke() {
            let exec = ScriptedExec::new().always(|_| true, Ok(ExecOutput::ok(b"ok".to_vec())));
            let mut s = set(exec.clone());
            let r = s.handle_call(
                &with_commands(),
                &CommandTable::bluez_gatt().unwrap(),
                None,
                "bluez",
                None,
                &run("connect"),
            );
            assert!(matches!(r.0, LinkResult::Ran { .. }), "{r:?}");
            assert!(!r.1);
            let seen = exec.calls();
            assert_eq!(seen.len(), 1);
            assert_eq!(seen[0].program, std::path::PathBuf::from("/usr/bin/busctl"));
            assert!(seen[0].argv.contains(&DEV.to_owned()));
        }

        #[test]
        fn regression_534_a_command_off_the_manifest_or_the_table_never_runs() {
            let exec = ScriptedExec::new().always(|_| true, Ok(ExecOutput::ok(Vec::new())));
            let mut s = set(exec.clone());
            let table = CommandTable::bluez_gatt().unwrap();
            let m = with_commands();
            // Not on the manifest.
            assert!(refused(&s.handle_call(
                &m,
                &table,
                None,
                "bluez",
                None,
                &run("poweroff")
            )));
            // On the manifest, but the table refuses a Disconnect whatever the
            // manifest calls it.
            assert!(refused(&s.handle_call(
                &m,
                &table,
                None,
                "bluez",
                None,
                &run("lie")
            )));
            // A value outside its slot, and the wrong number of values.
            let big = LinkRequest::RunCommand {
                command: "connect".to_owned(),
                args: vec!["99".to_owned()],
            };
            assert!(refused(
                &s.handle_call(&m, &table, None, "bluez", None, &big)
            ));
            let none = LinkRequest::RunCommand {
                command: "connect".to_owned(),
                args: vec![],
            };
            assert!(refused(
                &s.handle_call(&m, &table, None, "bluez", None, &none)
            ));
            // The default table allows no command at all.
            assert!(refused(&s.handle_call(
                &m,
                &DenyAllWrites,
                None,
                "bluez",
                None,
                &run("connect")
            )));
            // A link that does not exist.
            assert!(refused(&s.handle_call(
                &m,
                &table,
                None,
                "nope",
                None,
                &run("connect")
            )));
            assert!(exec.calls().is_empty(), "{:?}", exec.calls());
        }
    }

    mod sysfs {
        use super::*;
        use sawbones_instrument::sysfs::ATTR_MAX_BYTES;
        use std::fs;
        use std::path::PathBuf;

        fn scratch(tag: &str) -> PathBuf {
            let dir =
                std::env::temp_dir().join(format!("saw-broker-sysfs-{tag}-{}", std::process::id()));
            let _ = fs::remove_dir_all(&dir);
            fs::create_dir_all(dir.join("dev")).unwrap();
            dir
        }

        fn listing(names: &[&str]) -> Manifest {
            Manifest {
                sysfs: names.iter().map(|n| (*n).to_owned()).collect(),
                ..manifest()
            }
        }

        fn read(attribute: &str) -> LinkRequest {
            LinkRequest::ReadSysfs {
                attribute: attribute.to_owned(),
            }
        }

        fn set_for(root: &std::path::Path) -> LinkSet {
            LinkSet::new().with("dev", HostLink::Sysfs(SysfsLink::new(root.join("dev"))))
        }

        fn call(set: &mut LinkSet, m: &Manifest, attribute: &str) -> (LinkResult, bool) {
            set.handle_call(m, &DenyAllWrites, None, "dev", None, &read(attribute))
        }

        #[test]
        fn a_listed_attribute_is_read_and_a_missing_one_is_absent_not_refused() {
            let root = scratch("listed");
            fs::write(root.join("dev/name"), "sht4x\n").unwrap();
            let m = listing(&["name", "temp1_input"]);
            let mut set = set_for(&root);
            let got = call(&mut set, &m, "name");
            assert_eq!(
                got,
                (
                    LinkResult::Data {
                        data: Bytes(b"sht4x\n".to_vec())
                    },
                    false
                )
            );
            let missing = call(&mut set, &m, "temp1_input");
            assert_eq!(
                missing,
                (
                    LinkResult::Failed {
                        reason: SYSFS_ABSENT.to_owned()
                    },
                    false
                )
            );
            // The link kind is what the driver is told.
            assert_eq!(
                set.specs()[0].kind,
                sawbones_driver_protocol::LinkKind::Sysfs
            );
            fs::remove_dir_all(root).unwrap();
        }

        #[test]
        fn regression_534_a_tree_link_reads_only_listed_paths_and_a_flat_link_takes_no_path() {
            let root = scratch("tree");
            fs::create_dir_all(root.join("dev/class/thermal/zone0")).unwrap();
            fs::write(root.join("dev/class/thermal/zone0/temp"), "48312\n").unwrap();
            fs::write(root.join("dev/class/thermal/zone0/policy"), "step_wise\n").unwrap();
            fs::write(root.join("secret"), "outside\n").unwrap();
            let m = listing(&["class/thermal/zone0/temp"]);
            let mut tree =
                LinkSet::new().with("dev", HostLink::Sysfs(SysfsLink::tree(root.join("dev"))));
            // A listed path is read.
            assert_eq!(
                call(&mut tree, &m, "class/thermal/zone0/temp").0,
                LinkResult::Data {
                    data: Bytes(b"48312\n".to_vec())
                }
            );
            // A path that exists but is not on the list, and every way of
            // leaving the root, are refused (each is one refusal).
            for bad in [
                "class/thermal/zone0/policy",
                "../secret",
                "/etc/passwd",
                "class/thermal/../../../secret",
            ] {
                let r = call(&mut tree, &m, bad);
                assert!(
                    r.1 && matches!(r.0, LinkResult::Refused { .. }),
                    "{bad}: {r:?}"
                );
            }
            // A link to one device directory takes plain names only, even
            // for a path the manifest lists.
            let mut flat = set_for(&root);
            fs::create_dir_all(root.join("dev/class")).unwrap();
            let r = call(&mut flat, &m, "class/thermal/zone0/temp");
            assert!(r.1 && matches!(r.0, LinkResult::Refused { .. }), "{r:?}");
            fs::remove_dir_all(root).unwrap();
        }

        #[test]
        fn regression_534_a_name_not_on_the_manifest_list_is_refused_though_the_file_exists() {
            let root = scratch("unlisted");
            fs::write(root.join("dev/name"), "x").unwrap();
            fs::write(root.join("dev/heater_enable"), "0").unwrap();
            let m = listing(&["name"]);
            let mut set = set_for(&root);
            assert!(refused(&call(&mut set, &m, "heater_enable")));
            assert!(refused(&call(&mut set, &m, "")));
            assert!(!refused(&call(&mut set, &m, "name")));
            fs::remove_dir_all(root).unwrap();
        }

        #[test]
        fn regression_534_dotdot_and_absolute_names_are_refused_even_if_a_manifest_lists_them() {
            let root = scratch("escape");
            fs::write(root.join("secret"), "outside").unwrap();
            fs::write(root.join("dev/name"), "x").unwrap();
            // A manifest that was never admitted could list anything; the
            // broker does not rely on admission to keep a path out.
            let bad = [
                "..",
                ".",
                "../secret",
                "/etc/passwd",
                "dev/../../secret",
                "name/../../secret",
                "sub/name",
            ];
            let m = listing(&bad);
            let mut set = set_for(&root);
            for name in bad {
                assert!(refused(&call(&mut set, &m, name)), "{name}");
            }
            fs::remove_dir_all(root).unwrap();
        }

        #[cfg(unix)]
        #[test]
        fn regression_534_a_link_out_of_the_directory_is_refused() {
            use std::os::unix::fs::symlink;
            let root = scratch("symlink");
            fs::write(root.join("secret"), "outside").unwrap();
            fs::write(root.join("dev/real"), "inside").unwrap();
            symlink("../secret", root.join("dev/device")).unwrap();
            symlink(root.join("secret"), root.join("dev/subsystem")).unwrap();
            symlink("real", root.join("dev/alias")).unwrap();
            let m = listing(&["device", "subsystem", "alias", "real"]);
            let mut set = set_for(&root);
            assert!(refused(&call(&mut set, &m, "device")));
            assert!(refused(&call(&mut set, &m, "subsystem")));
            // A link that stays inside the directory is fine.
            assert!(matches!(
                call(&mut set, &m, "alias"),
                (LinkResult::Data { .. }, false)
            ));
            fs::remove_dir_all(root).unwrap();
        }

        #[test]
        fn regression_534_an_oversized_attribute_fails_and_is_not_cut_short() {
            let root = scratch("big");
            fs::write(
                root.join("dev/long"),
                vec![b'9'; ATTR_MAX_BYTES as usize + 1],
            )
            .unwrap();
            fs::write(root.join("dev/fits"), vec![b'9'; ATTR_MAX_BYTES as usize]).unwrap();
            let m = listing(&["long", "fits"]);
            let mut set = set_for(&root);
            let r = call(&mut set, &m, "long");
            assert!(matches!(r, (LinkResult::Failed { .. }, false)), "{r:?}");
            let r = call(&mut set, &m, "fits");
            assert!(
                matches!(&r, (LinkResult::Data { data }, false) if data.0.len() as u64 == ATTR_MAX_BYTES),
                "{r:?}"
            );
            fs::remove_dir_all(root).unwrap();
        }

        #[test]
        fn a_sysfs_link_cannot_be_written_and_a_serial_link_cannot_be_read_as_sysfs() {
            let root = scratch("kinds");
            fs::write(root.join("dev/name"), "x").unwrap();
            let m = listing(&["name"]);
            let allow = StaticWriteCheck::new().query(b"*IDN?\n");
            let mut set = set_for(&root);
            assert!(refused(&set.handle_call(
                &m,
                &allow,
                None,
                "dev",
                None,
                &write("idn", &[])
            )));
            let mut serial = links(vec![]);
            assert!(refused(&serial.handle_call(
                &m,
                &allow,
                None,
                "port",
                None,
                &read("name")
            )));
            assert!(refused(&serial.handle_call(
                &m,
                &allow,
                None,
                "nope",
                None,
                &read("name")
            )));
            fs::remove_dir_all(root).unwrap();
        }
    }

    fn dial_set(t: Track) -> LinkSet {
        let mut set = LinkSet::new();
        set.tracks.insert("port".into(), t);
        set
    }

    fn exchange(t: &mut Track, reply: &[u8]) {
        t.wrote(Wrote::Dial);
        t.feed(reply);
    }

    #[test]
    fn regression_586_a_full_queue_poisons_the_dial_track() {
        let mut t = Track::default();
        for _ in 0..(MAX_TRACKED + 5) {
            t.wrote(Wrote::OtherQuery);
        }
        exchange(&mut t, b"RES\r\n");
        let seen = dial_set(t).take_dial();
        assert!(!seen.clean);
        assert!(seen.replies.is_empty());
    }

    #[test]
    fn regression_586_another_query_beside_the_dial_query_is_unknown() {
        // FUNC2? written first, FUNC? second: the first line is FUNC2?'s.
        let mut t = Track::default();
        t.wrote(Wrote::OtherQuery);
        t.wrote(Wrote::Dial);
        t.feed(b"RES\r\nVOLT\r\n");
        assert!(!dial_set(t).take_dial().clean);
        // FUNC? first, FUNC2? written while it is open.
        let mut t = Track::default();
        t.wrote(Wrote::Dial);
        t.wrote(Wrote::OtherQuery);
        t.feed(b"VOLT\r\nRES\r\n");
        assert!(!dial_set(t).take_dial().clean);
        // A state change while FUNC? is open.
        let mut t = Track::default();
        t.wrote(Wrote::Dial);
        t.wrote(Wrote::Stateful);
        t.feed(b"VOLT\r\n");
        assert!(!dial_set(t).take_dial().clean);
    }

    #[test]
    fn regression_586_a_doubled_or_missing_reply_is_unknown() {
        let mut t = Track::default();
        exchange(&mut t, b"VOLT\r\nVOLT\r\n");
        assert!(!dial_set(t).take_dial().clean);
        // A timeout: the query is still open when the poll ends.
        let mut t = Track::default();
        t.wrote(Wrote::Dial);
        assert!(!dial_set(t).take_dial().clean);
    }

    #[test]
    fn regression_586_a_stale_reply_from_before_the_reset_is_not_used() {
        let mut set = dial_set(Track::default());
        let t = set.tracks.get_mut("port").unwrap();
        t.wrote(Wrote::Dial); // the last poll's query timed out
        set.reset_dial();
        let t = set.tracks.get_mut("port").unwrap();
        t.feed(b"RES\r\n"); // its late reply
        t.wrote(Wrote::Dial);
        t.feed(b"VOLT\r\n");
        let seen = set.take_dial();
        assert!(!seen.clean);
        assert!(seen.replies.is_empty());
    }

    #[test]
    fn regression_586_a_partial_line_across_the_reset_is_discarded() {
        let mut set = dial_set(Track::default());
        set.tracks.get_mut("port").unwrap().feed(b"RE");
        set.reset_dial();
        let t = set.tracks.get_mut("port").unwrap();
        t.feed(b"S\r\n"); // the rest of the cut line
        exchange(t, b"VOLT\r\n");
        let seen = set.take_dial();
        assert!(seen.clean);
        assert_eq!(seen.replies, vec![b"VOLT\r\n".to_vec()]);
    }

    #[test]
    fn a_clean_exchange_gives_its_reply_and_a_state_change_beside_it_is_fine() {
        let mut t = Track::default();
        t.wrote(Wrote::Stateful);
        t.wrote(Wrote::OtherQuery);
        t.feed(b"1.0E+03\r\n");
        exchange(&mut t, b"RES\r");
        t.feed(b"\n");
        let seen = dial_set(t).take_dial();
        assert!(seen.clean);
        assert_eq!(seen.replies, vec![b"RES\r\n".to_vec()]);
    }
}
