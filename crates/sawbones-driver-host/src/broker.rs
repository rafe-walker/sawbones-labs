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

use std::collections::{BTreeMap, BTreeSet};

use sawbones_driver_protocol::{LinkKind, LinkRequest, LinkResult, Manifest, WriteDecl};
use sawbones_instrument::{ConfigEffect, Link, ListenLink};

use crate::dial::DialTable;
use crate::dial::MAX_REPLY;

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

/// The safety table, as the host sees it. Implemented in step 2 from reviewed
/// data under `standards/`; here a trait so the binding and the plumbing can
/// be built and tested.
pub trait WriteCheck: Send {
    /// Judges one frame. `Err` is a refusal, with a reason (host text).
    fn check(&self, request: &WriteRequest<'_>) -> Result<WriteClass, String>;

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
}

impl HostLink {
    /// What the driver is told this link is.
    pub fn kind(&self) -> LinkKind {
        match self {
            HostLink::Serial(_) => LinkKind::Serial,
            HostLink::Listen(_) => LinkKind::SerialListen,
        }
    }

    fn read(&mut self, buf: &mut [u8], timeout: std::time::Duration) -> std::io::Result<usize> {
        match self {
            HostLink::Serial(l) => l.read(buf, timeout),
            HostLink::Listen(l) => l.read(buf, timeout),
        }
    }
}

/// The links of one instrument, by name.
#[derive(Default)]
pub struct LinkSet {
    links: BTreeMap<String, HostLink>,
    /// Per serial link: what the host expects, for the dial check.
    tracks: BTreeMap<String, Track>,
}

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
                Err(_) => out.errors += 1,
            }
        }
        out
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
        let refuse = |reason: &str| {
            (
                LinkResult::Refused {
                    reason: reason.to_owned(),
                },
                true,
            )
        };
        let LinkRequest::Write { frame, args } = request else {
            return (
                LinkResult::Failed {
                    reason: "sysfs and command links are not available in this build".into(),
                },
                false,
            );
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

    #[test]
    fn sysfs_and_command_calls_are_not_available_yet() {
        let m = manifest();
        let mut set = links(vec![]);
        let r = set.handle_call(
            &m,
            &DenyAllWrites,
            None,
            "port",
            None,
            &LinkRequest::ReadSysfs {
                attribute: "name".into(),
            },
        );
        assert!(matches!(r.0, LinkResult::Failed { .. }));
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
