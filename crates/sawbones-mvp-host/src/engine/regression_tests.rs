//! The regression tests of the old write path, run against the engine path
//! (switch stage 5, #538).
//!
//! `plan`, `invoke_safe` and the key view used to run on the S.A.W.'s own
//! planner, journal and lane; their `regression_<N>_*` tests were deleted
//! with them. Each one that guards a behaviour the S.A.W. still has is here
//! under its own name, over [`SawEngine`] and the engine's journals. Where the
//! engine deliberately answers otherwise, the test says so in a `Changed:`
//! comment. A test of the old journal's own internals (its marker, proof and
//! settlement entries, its latch words) has no counterpart here; the
//! property that still matters is asserted over the engine's journal, or the
//! test is named in `docs/regressions/<N>.md` against the mws-engine test
//! that holds it.

use std::collections::{BTreeMap, BTreeSet};
use std::fs;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};

use mws_engine::file_journal::FileJournal;
use mws_engine::memory_journal::MemoryJournal;
use sawbones_reading::UtcNanos;
use serde_json::{json, Value};

use super::startup::{self, EngineJournal};
use super::tests::{mws, note, op, who, KEY};
use super::*;
use crate::capture;
use crate::operator::{self, NodeInfo, Seen, Stimulus};

const KEY2: &str = "unit-test-key-02";
const KEY3: &str = "unit-test-key-03";

// ---- the rig ----------------------------------------------------------------

/// What the S.A.W. reads for these tests: [`MemoryFacts`], plus the node
/// `rail_5v` of the signed configuration and a synthetic capture catalog.
struct Facts {
    base: MemoryFacts,
    nodes: Mutex<BTreeMap<String, NodeInfo>>,
    detached: Mutex<BTreeSet<String>>,
}

/// A synthetic catalog: one numeric source per instrument, 1 s period.
struct CapCat;

impl capture::Catalog for CapCat {
    fn mode_available(&self, _: &str, mode: capture::Mode) -> bool {
        mode == capture::Mode::HostPoll
    }
    fn owns_numeric(&self, target: &str, source: &str) -> bool {
        source == format!("{target}/volts_dc")
    }
    fn period_ms(&self, _: &str) -> Option<u64> {
        Some(1_000)
    }
    fn min_within_ms(&self, _: &str) -> Option<u64> {
        Some(1_250)
    }
    fn max_rate(&self, _: &str, _: capture::Mode) -> Option<u32> {
        Some(5)
    }
}

fn rail_5v() -> NodeInfo {
    NodeInfo {
        source: "meter/volts_dc".into(),
        noise_floor: "0.010".into(),
        hand_held: true,
        stimulus: Stimulus::No,
        current_seen_ns: None,
    }
}

impl Facts {
    fn new() -> Arc<Self> {
        let base = MemoryFacts::new();
        base.enrol("dmm1");
        base.enrol("dmm2");
        base.set_handle("agent-1", "rd-4", "v:0123456789abcdef");
        let mut nodes = BTreeMap::new();
        nodes.insert("rail_5v".to_owned(), rail_5v());
        Arc::new(Self {
            base,
            nodes: Mutex::new(nodes),
            detached: Mutex::new(BTreeSet::new()),
        })
    }

    fn detach(&self, id: &str) {
        self.detached.lock().unwrap().insert(id.to_owned());
    }

    fn edit_node(&self, f: impl FnOnce(&mut NodeInfo)) {
        let mut g = self.nodes.lock().unwrap();
        f(g.get_mut("rail_5v").unwrap());
    }
}

impl SawFacts for Facts {
    fn latch_stamp(&self, who: &SawPrincipal) -> LatchStamp {
        self.base.latch_stamp(who)
    }
    fn instrument_enrolled(&self, id: &str) -> bool {
        self.base.instrument_enrolled(id)
    }
    fn instrument_detached(&self, id: &str) -> bool {
        self.detached.lock().unwrap().contains(id)
    }
    fn handle_version(&self, who: &SawPrincipal, handle: &str) -> Option<String> {
        self.base.handle_version(who, handle)
    }
    fn outcome_unknown(&self, target: &str) -> bool {
        self.base.outcome_unknown(target)
    }
    fn node(&self, name: &str) -> Option<NodeInfo> {
        self.nodes.lock().unwrap().get(name).cloned()
    }
    fn seen(&self, _source: &str) -> Option<Seen> {
        // A fresh reading with the probe on nothing.
        Some(Seen {
            fresh: true,
            value: Some("0.002".into()),
            received_ns: Some(999_000_000_000),
        })
    }
    fn capture_spec(
        &self,
        target: &str,
        args: &Map<String, Value>,
    ) -> Result<capture::Spec, capture::Refusal> {
        capture::parse_for(target, args, &CapCat)
    }
    fn now(&self) -> UtcNanos {
        UtcNanos::from_unix_nanos(1_000_000_000_000)
    }
}

/// What a call reads when the engine is built over `SawEngine::new`: nothing
/// (the facts are the engine's own), apart from the instruments and handles
/// a `live` engine is asked about.
#[derive(Default)]
struct W {
    instruments: Vec<&'static str>,
    handles: BTreeMap<String, String>,
}

impl World for W {
    fn latch_stamp(&self) -> LatchStamp {
        LatchStamp {
            clear: true,
            by: "none",
            turn: 0,
        }
    }
    fn instrument_enrolled(&self, id: &str) -> bool {
        self.instruments.contains(&id)
    }
    fn instrument_detached(&self, _: &str) -> bool {
        false
    }
    fn handle_version(&self, handle: &str) -> Option<String> {
        self.handles.get(handle).cloned()
    }
    fn node(&self, _: &str) -> Option<NodeInfo> {
        None
    }
    fn seen(&self, _: &str) -> Option<Seen> {
        None
    }
    fn capture_spec(
        &self,
        _: &str,
        _: &Map<String, Value>,
    ) -> Result<capture::Spec, capture::Refusal> {
        Err(capture::Refusal {
            code: "not_in_this_phase",
            reason: "no captures",
        })
    }
    fn now(&self) -> UtcNanos {
        UtcNanos::from_unix_nanos(0)
    }
}

/// An in-memory engine whose latches are clear (as a daemon's are after the
/// first clean turn).
fn mem() -> (SawEngine<MemoryJournal>, Arc<Facts>) {
    mem_from(1_000_000)
}

fn mem_from(first_after: u64) -> (SawEngine<MemoryJournal>, Arc<Facts>) {
    let f = Facts::new();
    let e = SawEngine::new(MemoryJournal::ordered(), f.clone(), first_after).unwrap();
    (e, f)
}

/// Which writes of a [`Flaky`] journal fail.
#[derive(Clone, Default)]
struct Down {
    intents: Arc<AtomicBool>,
    outcomes: Arc<AtomicBool>,
}

impl Down {
    fn intents(&self, down: bool) {
        self.intents.store(down, Ordering::SeqCst);
    }
    fn outcomes(&self, down: bool) {
        self.outcomes.store(down, Ordering::SeqCst);
    }
}

/// A memory journal whose intent or outcome writes can be made to fail.
struct Flaky {
    inner: MemoryJournal,
    down: Down,
}

impl Flaky {
    fn new() -> (Self, Down) {
        let down = Down::default();
        (
            Flaky {
                inner: MemoryJournal::ordered(),
                down: down.clone(),
            },
            down,
        )
    }
}

impl Journal for Flaky {
    fn mode(&self) -> Mode {
        Mode::Ordered
    }
    fn append_intent(&mut self, intent: &EngineIntent) -> Result<Seq, JournalError> {
        if self.down.intents.load(Ordering::SeqCst) {
            return Err(JournalError::Unavailable("the journal is down".to_owned()));
        }
        self.inner.append_intent(intent)
    }
    fn append_outcome(&mut self, outcome: &EngineOutcome) -> Result<Seq, JournalError> {
        if self.down.outcomes.load(Ordering::SeqCst) {
            return Err(JournalError::Unavailable("the journal is down".to_owned()));
        }
        self.inner.append_outcome(outcome)
    }
    fn commit_atomic(&mut self, batch: &AtomicBatch) -> Result<AtomicResult, JournalError> {
        self.inner.commit_atomic(batch)
    }
    fn unsettled(&self) -> Result<Vec<(Seq, EngineIntent)>, JournalError> {
        self.inner.unsettled()
    }
    fn records(&self, from: Seq, limit: usize) -> Result<Vec<Record>, JournalError> {
        self.inner.records(from, limit)
    }
    fn entry_hash_hex(&self, seq: Seq) -> Option<String> {
        self.inner.entry_hash_hex(seq)
    }
}

fn flaky() -> (SawEngine<Flaky>, Arc<Facts>, Down) {
    let f = Facts::new();
    let (j, down) = Flaky::new();
    let e = SawEngine::new(j, f.clone(), 1_000_000).unwrap();
    (e, f, down)
}

fn scratch(tag: &str) -> PathBuf {
    use std::os::unix::fs::PermissionsExt;
    let dir = std::env::temp_dir().join(format!("saw-engine-regr-{tag}-{}", std::process::id()));
    let _ = fs::remove_dir_all(&dir);
    fs::create_dir_all(&dir).unwrap();
    fs::set_permissions(&dir, fs::Permissions::from_mode(0o700)).unwrap();
    dir
}

/// Opens the file journal under `dir`. A reopen right after a drop can find
/// the lock still held for a moment: `flock` belongs to the open file
/// description, and a child that another test thread is spawning shares it
/// between its fork and its exec (#665, seen under coverage). So a `Locked`
/// answer is retried for a short while; any other error fails at once.
fn open_at(dir: &Path, f: &Arc<Facts>, first_after: u64) -> SawEngine<FileJournal> {
    use mws_engine::file_journal::FileJournalError;
    let deadline = std::time::Instant::now() + std::time::Duration::from_secs(10);
    let j = loop {
        match FileJournal::open(dir, crate::peer::current_uid()) {
            Err(FileJournalError::Locked) if std::time::Instant::now() < deadline => {
                std::thread::sleep(std::time::Duration::from_millis(10));
            }
            other => break other.unwrap(),
        }
    };
    SawEngine::new(j, f.clone(), first_after).unwrap()
}

fn filed(tag: &str) -> (SawEngine<FileJournal>, Arc<Facts>, PathBuf) {
    let dir = scratch(tag);
    let f = Facts::new();
    (open_at(&dir, &f, 1_000_000), f, dir)
}

/// Makes the file journal's next append fail after its line is on disk (the
/// head mirror cannot be written) and so poison it.
fn break_mirror(dir: &Path) {
    fs::create_dir(dir.join("journal-head.tmp")).unwrap();
}

// ---- small helpers ------------------------------------------------------------

fn hold(target: &str) -> OpRequest {
    op("hold.acquire", target, json!({}))
}

fn release(id: &str) -> OpRequest {
    op("hold.release", id, json!({}))
}

fn code(r: &Reply) -> String {
    mws(r)["code"].as_str().unwrap_or("").to_owned()
}

fn item_id(r: &Reply) -> String {
    mws(r)["items"][0]["id"].as_str().unwrap().to_owned()
}

fn saw(r: &Reply) -> Value {
    r.receipt.as_ref().unwrap()["saw"].clone()
}

fn refusal_fix(r: &Reply) -> String {
    r.receipt.as_ref().unwrap()["engine"]["refusal"]["fix"]
        .as_str()
        .unwrap_or("")
        .to_owned()
}

/// The engine's typed refusal code, for a refusal made at commit.
fn refusal_code(r: &Reply) -> String {
    r.receipt.as_ref().unwrap()["engine"]["refusal"]["code"]
        .as_str()
        .unwrap_or("")
        .to_owned()
}

fn raw(ops: Vec<Value>, key: &str) -> Value {
    json!({ "ops": ops, "idempotency_key": key })
}

fn recs<J: Journal>(e: &SawEngine<J>) -> Vec<Record> {
    e.engine().journal().records(1, 4096).unwrap()
}

fn intents<J: Journal>(e: &SawEngine<J>) -> Vec<EngineIntent> {
    recs(e)
        .into_iter()
        .filter_map(|r| match r {
            Record::Intent(_, i) => Some(i),
            _ => None,
        })
        .collect()
}

fn fill_notes<J: Journal>(e: &mut SawEngine<J>, name: &str) {
    let me = SawPrincipal::new(name).unwrap();
    for _ in 0..MAX_NOTES {
        e.lane_mut().notes.add(&me, "filler", false).unwrap();
    }
}

// ---- #449: invoke_safe on the engine -------------------------------------------

/// Changed: the engine journals one intent for the whole list, before the
/// first effect (it is the started marker of every step), and one outcome
/// after the last; the per-step marker, drain and proof entries of the old
/// journal do not exist. The per-step proof is in the outcome's receipt
/// (`saw.proof`).
#[test]
fn regression_449_every_step_is_marked_started_then_proved_in_the_journal() {
    let (mut e, _f, dir) = filed("449-marked");
    let a = who("agent-1");
    let p = e
        .plan(&a, 0, &[hold("dmm1"), note("probe on the rail")], None)
        .unwrap();
    let r = e.commit_plan(&a, 1, &p.id(), KEY);
    assert_eq!(mws(&r)["outcome"], "applied");
    let recs = recs(&e);
    assert_eq!(recs.len(), 2, "one intent, then one outcome");
    let Record::Intent(1, intent) = &recs[0] else {
        panic!("the first entry is the intent");
    };
    let kinds: Vec<&str> = intent
        .steps
        .iter()
        .map(|s| s["kind"].as_str().unwrap())
        .collect();
    assert_eq!(kinds, ["hold.acquire", "note.add"]);
    let Record::Outcome(2, outcome) = &recs[1] else {
        panic!("the second entry is the outcome");
    };
    assert_eq!(outcome.intent, Some(1));
    let proof = saw(&r)["proof"].as_array().unwrap().clone();
    assert_eq!(proof.len(), 2, "a proof for each landed step");
    for (i, p) in proof.iter().enumerate() {
        assert_eq!(p["step"], i);
        assert_eq!(p["verdict"], "verified_self_reported");
        assert_eq!(p["source"], "unit");
    }
    assert!(e.unsettled_seqs().is_empty());
    let _ = fs::remove_dir_all(dir);
}

/// #449, #500: the receipt's `journal.sha256` is the journal's chain hash of
/// the intent entry, not a hash the lane computes on its own, also for a
/// replay and after a restart.
#[test]
fn regression_449_the_receipts_journal_hash_is_the_journals_entry_hash() {
    let (mut e, f, dir) = filed("449-hash");
    let a = who("agent-1");
    let r = e.invoke_direct(&a, 0, &hold("dmm1"), KEY);
    let want = e.engine().journal().entry_hash_hex(1).unwrap();
    assert_eq!(saw(&r)["journal"]["entry"], "jr-1");
    assert_eq!(saw(&r)["journal"]["sha256"], want.as_str());
    assert_eq!(want.len(), 64);
    // A replay names the same entry and hash.
    let again = e.invoke_direct(&a, 1, &hold("dmm1"), KEY);
    assert_eq!(saw(&again)["journal"]["sha256"], want.as_str());
    // And so does a replay after a restart.
    drop(e);
    let mut e = open_at(&dir, &f, 2_000_000);
    let back = e.invoke_direct(&a, 0, &hold("dmm1"), KEY);
    assert_eq!(mws(&back)["replayed"], true);
    assert_eq!(saw(&back)["journal"]["sha256"], want.as_str());
    let _ = fs::remove_dir_all(dir);
}

/// #449, #499: a step that cannot run leaves no effect, and its outcome
/// releases the key. Changed: the intent is journaled first (there is no
/// per-step marker), and the outcome that follows is a refusal.
#[test]
fn regression_449_a_step_refused_before_its_marker_frees_the_key() {
    let (mut e, _f) = mem();
    let a = who("agent-1");
    let p = e.plan(&a, 0, &[note("x")], None).unwrap();
    fill_notes(&mut e, "agent-1");
    let r = e.commit_plan(&a, 1, &p.id(), KEY);
    assert_eq!(mws(&r)["outcome"], "not_applied");
    assert_eq!(e.world().1, MAX_NOTES, "only the filler is in the log");
    assert!(e.unsettled_seqs().is_empty(), "the refusal was settled");
    assert!(!e.query_key(&a, KEY).bound, "the key is free");
    // The outcome released the key: the same key carries a new request.
    let ok = e.invoke_direct(&a, 2, &hold("dmm1"), KEY);
    assert_eq!(mws(&ok)["outcome"], "applied");
}

/// #449, #499: if the intent cannot be journaled, no effect starts.
#[test]
fn regression_449_a_marker_that_cannot_be_journaled_stops_the_step_before_its_effect() {
    let (mut e, _f, down) = flaky();
    let a = who("agent-1");
    down.intents(true);
    let r = e.invoke_direct(&a, 0, &hold("dmm1"), KEY);
    assert!(r.is_error);
    assert_eq!(code(&r), "journal_unavailable");
    assert_eq!(e.world(), (0, 0), "the hold was never taken");
    assert!(!e.query_key(&a, KEY).bound);
    down.intents(false);
    assert_eq!(
        mws(&e.invoke_direct(&a, 1, &hold("dmm1"), KEY))["outcome"],
        "applied"
    );
}

/// #449: two operations in `ops` are `wrong_tool` and point to `plan`.
/// Changed: the pointer is in the receipt's `engine.refusal.fix`, not in the
/// first line.
#[test]
fn regression_449_two_operations_in_ops_are_wrong_tool_and_point_to_plan() {
    let (mut e, _f) = mem();
    let two = raw(
        vec![
            json!({ "op": "hold.acquire", "target": "dmm1" }),
            json!({ "op": "hold.acquire", "target": "dmm2" }),
        ],
        KEY,
    );
    let r = e.invoke(&W::default(), "agent-1", 0, true, two);
    assert!(r.is_error);
    assert_eq!(code(&r), "wrong_tool");
    assert!(refusal_fix(&r).contains("plan"), "{}", refusal_fix(&r));
    assert_eq!(e.world(), (0, 0));
}

/// #449: a plan above the safe lane is `wrong_tool` and names the tool that
/// takes it. No kind is above safe today, so the rule is asserted on the
/// function the domain's batch check uses, and the batch check of an
/// all-safe list.
#[test]
fn regression_449_a_lane_above_safe_is_wrong_tool_with_the_right_tools_name() {
    use sawbones_policy::ops::Lane;
    assert_eq!(super::domain::lane_refusal(Lane::Safe), None);
    assert_eq!(
        super::domain::lane_refusal(Lane::Signed),
        Some(("wrong_tool", "invoke_signed"))
    );
    assert_eq!(
        super::domain::lane_refusal(Lane::Armed),
        Some(("wrong_tool", "invoke_armed"))
    );
    assert_eq!(
        super::domain::lane_refusal(Lane::Hazard),
        Some(("wrong_tool", "invoke_hazard"))
    );
    assert_eq!(saw_config().commit_tool, Lane::Safe.tool());
    for kind in OpKind::ALL {
        assert_eq!(kind.declaration().lane, Lane::Safe, "{}", kind.name());
    }
}

/// #449: the key is looked at before the plan id, and a replay has no new
/// effect and writes nothing.
#[test]
fn regression_449_the_key_is_checked_before_the_plan_id_and_a_replay_has_no_new_effect() {
    let (mut e, _f) = mem();
    let a = who("agent-1");
    let p = e.plan(&a, 0, &[hold("dmm1")], None).unwrap();
    let first = e.commit_plan(&a, 1, &p.id(), KEY);
    assert_eq!(mws(&first)["outcome"], "applied");
    let before = recs(&e).len();
    // The plan is used up, yet the key finds its journaled intent.
    let again = e.commit_plan(&a, 2, &p.id(), KEY);
    assert!(!again.is_error, "{again:?}");
    assert_eq!(mws(&again)["replayed"], true);
    assert_eq!(mws(&again)["outcome"], "applied");
    assert_eq!(mws(&again)["items"][0]["id"], "hd-1");
    assert!(again.line.contains("no new effect"), "{}", again.line);
    assert_eq!(recs(&e).len(), before);
    assert_eq!(e.world().0, 1);
    // Another principal's use of the same key text is its own key.
    let other = e.invoke_direct(&who("agent-2"), 3, &hold("dmm2"), KEY);
    assert_eq!(mws(&other)["outcome"], "applied");
}

/// #449: a replay after a restart is rebuilt from the journal, makes no new
/// effect, and a plan id that died in the restart does not hide the key.
#[test]
fn regression_449_a_replay_after_a_restart_is_rebuilt_from_the_journal() {
    let (mut e, f, dir) = filed("449-restart");
    let a = who("agent-1");
    assert!(!e.invoke_direct(&a, 0, &hold("dmm1"), KEY).is_error);
    drop(e);
    let mut e2 = open_at(&dir, &f, 2_000_000);
    let r = e2.invoke_direct(&a, 0, &hold("dmm1"), KEY);
    assert_eq!(mws(&r)["replayed"], true);
    assert_eq!(mws(&r)["outcome"], "applied");
    assert_eq!(mws(&r)["applied_count"], 1);
    assert_eq!(e2.world(), (0, 0), "holds are not kept across a restart");
    let r = e2.commit_plan(&a, 1, "pl-1", KEY);
    assert_eq!(mws(&r)["replayed"], true);
    let _ = fs::remove_dir_all(dir);
}

/// #449: a direct call plans first, and `timemark.add`, with or without a
/// version, is refused before any effect and before the journal is touched.
#[test]
fn regression_449_the_direct_path_plans_first_and_timemark_has_no_effect() {
    let (mut e, _f) = mem();
    let mark = |extra: Value| {
        let mut o =
            json!({ "op": "timemark.add", "target": "rd-4", "args": { "label": "step_one" } });
        if let (Some(m), Some(x)) = (o.as_object_mut(), extra.as_object()) {
            m.extend(x.clone());
        }
        raw(vec![o], KEY)
    };
    let w = W::default();
    let r = e.invoke(&w, "agent-1", 0, true, mark(json!({})));
    assert!(r.is_error);
    assert_eq!(code(&r), "not_in_this_phase");
    assert!(recs(&e).is_empty());
    let r = e.invoke(
        &w,
        "agent-1",
        0,
        true,
        mark(json!({ "if_version": "v:0123456789abcdef" })),
    );
    assert_eq!(code(&r), "not_in_this_phase");
    assert!(recs(&e).is_empty());
    assert_eq!(e.engine().live_plans(), 0, "a refusal made no plan");
}

/// #449: if the journal cannot be written, nothing happens, and the next call
/// is refused the same way. Over the real file journal, whose head mirror is
/// made unwritable.
#[test]
fn regression_449_if_the_journal_cannot_be_written_nothing_happens() {
    let (mut e, _f, dir) = filed("449-down");
    let a = who("agent-1");
    break_mirror(&dir);
    let r = e.invoke_direct(&a, 0, &hold("dmm1"), KEY);
    assert!(r.is_error);
    assert_eq!(code(&r), "journal_unavailable");
    assert_eq!(e.world(), (0, 0), "no effect without an intent");
    assert!(e.engine().journal().is_poisoned());
    // The journal is poisoned: every later call is refused the same way.
    let r = e.invoke_direct(&a, 1, &hold("dmm1"), KEY2);
    assert_eq!(code(&r), "journal_unavailable");
    assert_eq!(e.world(), (0, 0));
    assert!(!e.query_key(&a, KEY2).bound);
    let _ = fs::remove_dir_all(dir);
}

// ---- #489: plan limits and expiry -----------------------------------------------

/// #489: a list past the step limit is refused before any of it is read as
/// an operation (the elements here are not even objects).
#[test]
fn regression_489_a_list_past_the_step_limit_is_refused_before_it_is_read() {
    let (mut e, _f) = mem();
    let ops: Vec<Value> = (0..=MAX_STEPS).map(|_| json!(1)).collect();
    let r = e.invoke(&W::default(), "agent-1", 0, true, raw(ops, "key-00000489"));
    assert!(r.is_error);
    assert_eq!(code(&r), "invalid_arguments");
    assert_eq!(e.world(), (0, 0));
    assert!(recs(&e).is_empty());
}

/// #489: a plan that expired is `plan_expired`, never `no_such_plan`, also
/// after another call pruned it from the table.
#[test]
fn regression_489_an_expired_plan_is_plan_expired_never_no_such_plan() {
    let (mut e, _f) = mem();
    let (a, b) = (who("agent-1"), who("agent-2"));
    let p = e.plan(&a, 0, &[hold("dmm1")], None).unwrap();
    // Another call after the expiry prunes the plan from the table.
    let later = PLAN_TTL_MS + 5_000;
    let r = e.invoke_direct(&b, later, &hold("dmm2"), KEY2);
    assert!(!r.is_error, "{}", r.line);
    let r = e.commit_plan(&a, later, &p.id(), KEY3);
    assert!(r.is_error);
    assert_eq!(code(&r), "plan_expired");
    assert_eq!(e.world(), (1, 0));
}

/// #489: the daemon holds a bounded number of live plans: a principal's own
/// cap, the table's, and expiry makes room. A direct `invoke_safe` is never
/// refused by either cap: its one-step plan takes no slot.
#[test]
fn regression_489_the_daemon_holds_a_bounded_number_of_live_plans() {
    let (mut e, _f) = mem();
    // One principal's own cap.
    let a = who("agent-0");
    for _ in 0..MAX_PLANS_PER_PRINCIPAL {
        e.plan(&a, 0, &[note("x")], None).unwrap();
    }
    let over = e.plan(&a, 0, &[note("x")], None).unwrap_err();
    assert_eq!(over.code(), "too_many_plans");
    // Fill the table across principals, each under its own cap.
    let mut i = 1;
    while e.engine().live_plans() < MAX_LIVE_PLANS {
        let who = who(&format!("agent-{i}"));
        let room = MAX_LIVE_PLANS - e.engine().live_plans();
        for _ in 0..MAX_PLANS_PER_PRINCIPAL.min(room) {
            e.plan(&who, 0, &[note("x")], None).unwrap();
        }
        i += 1;
    }
    assert_eq!(e.engine().live_plans(), MAX_LIVE_PLANS);
    let fresh = who("agent-fresh");
    let err = e.plan(&fresh, 0, &[note("x")], None).unwrap_err();
    assert_eq!(err.code(), "too_many_plans");
    let by_tool = e
        .plan_for(&W::default(), "agent-fresh", 0, &[note("x")], None)
        .unwrap_err();
    assert_eq!(by_tool.code(), "too_many_plans");
    // A direct write takes no slot: it is never refused by either cap, for
    // a principal at its own quota or for one the full table would turn away.
    let r = e.invoke_direct(&a, 0, &note("direct"), KEY);
    assert!(!r.is_error, "{}", r.line);
    let r = e.invoke_direct(&fresh, 0, &note("direct"), KEY2);
    assert!(!r.is_error, "{}", r.line);
    assert_eq!(e.engine().live_plans(), MAX_LIVE_PLANS, "no slot taken");
    assert_eq!(e.world().1, 2);
    // Expiry makes room.
    assert!(e.plan(&fresh, PLAN_TTL_MS, &[note("x")], None).is_ok());
}

/// #489: the random start of stdio and simulated runs has forty bits and
/// every id it makes fits the schema's pattern (`pl-` and at most 18 digits).
#[test]
fn regression_489_the_random_start_has_forty_bits_and_every_id_fits_the_pattern() {
    use super::check::RANDOM_START_SLOTS;
    let span = MAX_PLANS_PER_RUN + 1;
    assert!(
        RANDOM_START_SLOTS > u64::from(u32::MAX),
        "more than 32 bits"
    );
    let top = first_after(0, false, u64::MAX) + MAX_PLANS_PER_RUN;
    assert!(top < 1_000_000_000_000_000_000, "{top}");
    assert!(top.to_string().len() <= 18);
    assert_eq!(first_after(0, false, RANDOM_START_SLOTS + 3), 3 * span);
    for _ in 0..16 {
        let s = random_start();
        assert!(s >= span && s.is_multiple_of(span));
        assert!(s + MAX_PLANS_PER_RUN < 1_000_000_000_000_000_000);
    }
    // The id the largest start makes matches the schema's pattern.
    let start = first_after(0, false, RANDOM_START_SLOTS - 1) + MAX_PLANS_PER_RUN - 1;
    let (mut e, _f) = mem_from(start);
    let id = e.plan(&who("agent-1"), 0, &[note("x")], None).unwrap().id();
    let digits = id.strip_prefix("pl-").unwrap();
    assert!(digits.len() <= 18 && !digits.starts_with('0'), "{id}");
}

/// #489: an expired plan is `plan_expired` even after it was pruned, and only
/// for the principal it was made for; another sees nothing of it.
#[test]
fn regression_489_an_expired_plan_is_plan_expired_even_after_it_was_pruned() {
    let (mut e, _f) = mem();
    let (me, other) = (who("agent-1"), who("agent-2"));
    let id = e.plan(&me, 0, &[note("x")], None).unwrap().id();
    // Another plan call after the expiry prunes the first plan.
    e.plan(&other, PLAN_TTL_MS, &[note("y")], None).unwrap();
    let r = e.commit_plan(&me, PLAN_TTL_MS, &id, KEY);
    assert_eq!(code(&r), "plan_expired");
    // Another principal still sees nothing of a plan that lapsed.
    let id2 = e.plan(&me, PLAN_TTL_MS, &[note("x")], None).unwrap().id();
    e.plan(&other, 2 * PLAN_TTL_MS, &[note("y")], None).unwrap();
    let r = e.commit_plan(&other, 2 * PLAN_TTL_MS, &id2, KEY2);
    assert_eq!(code(&r), "no_such_plan");
    assert_eq!(e.world(), (0, 0));
}

/// #489: what the engine reads of its journal for a plan: a target with an
/// intent and no outcome is `outcome_unknown`; a settled one is not.
/// Changed: the old index also gave the last settled entry per target, for
/// the suggested key (`p-<digest>-N`); the engine's suggested key is the
/// digest alone, so that half is gone.
#[test]
fn regression_489_the_journal_index_reads_unsettled_targets_and_last_settled_once() {
    let (j, down) = Flaky::new();
    let mut e = SawEngine::live(j, 1_000_000).unwrap();
    let w = W {
        instruments: vec!["dmm1"],
        ..W::default()
    };
    let note_call = |key: &str| {
        raw(
            vec![json!({ "op": "note.add", "target": "unit", "args": { "text": "x" } })],
            key,
        )
    };
    // A settled change on `unit` does not make it unknown.
    assert!(!e.invoke(&w, "agent-1", 0, true, note_call(KEY)).is_error);
    assert!(e.plan_for(&w, "agent-1", 1, &[note("again")], None).is_ok());
    // A change whose outcome was lost does: `unit` is unknown, others are not.
    down.outcomes(true);
    let _ = e.invoke(&w, "agent-1", 2, true, note_call(KEY2));
    down.outcomes(false);
    assert_eq!(e.unsettled_seqs().len(), 1);
    let refused = e
        .plan_for(&w, "agent-1", 3, &[note("later")], None)
        .unwrap_err();
    assert_eq!(refused.code(), "outcome_unknown");
    assert!(e.plan_for(&w, "agent-1", 3, &[hold("dmm1")], None).is_ok());
}

// ---- #450, #550, #551: operator.request ------------------------------------------

fn request_args() -> Value {
    json!({
        "instruction": "probe_on",
        "expect": {"source": "meter/volts_dc", "cmp": "between", "low": "4.75", "high": "5.25"},
        "timeout_s": 120
    })
}

fn request(node: &str, args: Value) -> OpRequest {
    op("operator.request", node, args)
}

const ASK: &str = "Ask the person at the S.A.W.: Put a probe on rail_5v";

/// #551: a request that landed but whose outcome could not be journaled is
/// reported unknown, and the job still waits only with the host's instruction
/// in the reply (else the person is never asked and nobody can tell); a job
/// that was put back has no instruction.
#[test]
fn regression_551_a_landed_request_whose_proof_is_lost_still_carries_its_instruction() {
    let (mut e, _f, down) = flaky();
    let a = who("agent-1");
    // The intent goes through; the outcome write fails.
    down.outcomes(true);
    let r = e.invoke_direct(&a, 0, &request("rail_5v", request_args()), KEY);
    let waiting = e
        .lane()
        .jobs()
        .jobs()
        .iter()
        .any(|j| j.state == operator::JobState::Waiting);
    assert_eq!(
        waiting,
        r.line.contains(ASK),
        "a waiting job is the one the person must be asked about: {}",
        r.line
    );
    assert!(waiting, "the request landed");
    assert_ne!(mws(&r)["outcome"], "applied", "{}", r.line);
    down.outcomes(false);
    // A request that was put back (a later step of its plan failed) is a
    // cancelled job, and the person is not asked about it.
    let (mut e, _f) = mem();
    let p = e
        .plan(
            &a,
            0,
            &[request("rail_5v", request_args()), note("x")],
            None,
        )
        .unwrap();
    fill_notes(&mut e, "agent-1");
    let r = e.commit_plan(&a, 1, &p.id(), KEY);
    assert_eq!(mws(&r)["outcome"], "not_applied");
    assert!(!r.line.contains("Ask the person"), "{}", r.line);
    assert_eq!(e.lane().jobs().live(), 0);
}

/// #550: after the meter was on a current function the instruction also says
/// to check which jack the lead is in (design 9.8); otherwise it does not.
#[test]
fn regression_550_the_instruction_says_to_check_the_jack_after_a_current_function() {
    let (mut e, f) = mem();
    let a = who("agent-1");
    let r = e.invoke_direct(&a, 0, &request("rail_5v", request_args()), KEY);
    assert!(r.line.contains(ASK), "{}", r.line);
    assert!(!r.line.contains("check which jack"), "{}", r.line);
    f.edit_node(|n| n.current_seen_ns = Some(1_000_000_000));
    let r = e.invoke_direct(&a, 1, &request("rail_5v", request_args()), KEY2);
    assert!(!r.is_error, "{}", r.line);
    assert!(
        r.line
            .contains("meter was on a current function until 1970-01-01T00:00:01")
            && r.line.contains("check which jack its lead is in"),
        "{}",
        r.line
    );
}

/// #450: a request for a node the signed configuration lacks is refused
/// before any intent is journaled.
#[test]
fn regression_450_a_request_for_a_node_the_signed_configuration_lacks_is_refused() {
    let (mut e, _f) = mem();
    let r = e.invoke_direct(
        &who("agent-1"),
        0,
        &request("rail_99v", request_args()),
        KEY,
    );
    assert!(r.is_error);
    assert_eq!(code(&r), "no_such_node");
    assert!(e.lane().jobs().jobs().is_empty());
    assert!(recs(&e).is_empty(), "no intent was journaled");
}

/// #450: a source the node does not have is refused.
#[test]
fn regression_450_a_source_the_node_does_not_have_is_refused() {
    let (mut e, _f) = mem();
    let mut a = request_args();
    a["expect"]["source"] = json!("meter/ohms");
    let r = e.invoke_direct(&who("agent-1"), 0, &request("rail_5v", a), KEY);
    assert!(r.is_error);
    assert_eq!(code(&r), "source_not_on_node");
    assert!(recs(&e).is_empty());
}

/// #450: a band that reaches zero or the noise floor is refused.
#[test]
fn regression_450_a_band_that_reaches_zero_or_the_noise_floor_is_refused() {
    let (mut e, _f) = mem();
    for (i, (low, high)) in [("0", "5"), ("-1", "1"), ("0.005", "5"), ("0.010", "5")]
        .into_iter()
        .enumerate()
    {
        let mut a = request_args();
        a["expect"]["low"] = json!(low);
        a["expect"]["high"] = json!(high);
        let key = format!("key-0000000{i}");
        let r = e.invoke_direct(&who("agent-1"), 0, &request("rail_5v", a), &key);
        assert!(r.is_error, "{low} {high}");
        assert_eq!(code(&r), "band_reaches_noise", "{low} {high}");
    }
    assert!(e.lane().jobs().jobs().is_empty());
}

/// #450: no request while the meter is, or may be, on a function that applies
/// a stimulus.
#[test]
fn regression_450_no_request_while_the_meter_is_or_may_be_on_a_stimulus_function() {
    for stimulus in [Stimulus::Applied, Stimulus::Unknown] {
        let (mut e, f) = mem();
        f.edit_node(|n| n.stimulus = stimulus);
        let r = e.invoke_direct(&who("agent-1"), 0, &request("rail_5v", request_args()), KEY);
        assert!(r.is_error);
        assert_eq!(code(&r), "not_permitted");
        assert!(e.lane().jobs().jobs().is_empty());
    }
}

/// #450: a request planned while the meter was on a safe function is refused
/// at commit if the meter has moved to a stimulus function since: the rule
/// has no version to compare, so the commit judges it again.
#[test]
fn regression_450_a_request_planned_then_the_meter_moved_to_a_stimulus_function_is_refused_at_commit(
) {
    let (mut e, f) = mem();
    let a = who("agent-1");
    let p = e
        .plan(&a, 0, &[request("rail_5v", request_args())], None)
        .unwrap();
    f.edit_node(|n| n.stimulus = Stimulus::Applied);
    let r = e.commit_plan(&a, 1, &p.id(), KEY);
    assert!(r.is_error, "{}", r.line);
    assert_eq!(refusal_code(&r), "not_permitted");
    assert!(
        refusal_fix(&r).contains("the plan is used up"),
        "{}",
        refusal_fix(&r)
    );
    assert!(e.lane().jobs().jobs().is_empty());
    assert!(recs(&e).is_empty(), "refused before any intent");
    assert!(!e.query_key(&a, KEY).bound, "the key stays free");
}

/// #451: a capture planned on an enrolled instrument is refused at commit if
/// the instrument was detached by a reload since.
#[test]
fn regression_451_a_capture_planned_then_the_instrument_detached_is_refused_at_commit() {
    let (mut e, f) = mem();
    let a = who("agent-1");
    let p = e.plan(&a, 0, &[cap("dmm1", 1)], None).unwrap();
    f.detach("dmm1");
    let r = e.commit_plan(&a, 1, &p.id(), KEY);
    assert!(r.is_error, "{}", r.line);
    assert_eq!(refusal_code(&r), "instrument_detached");
    assert!(refusal_fix(&r).contains("the plan is used up"));
    assert!(e.lane().captures().on("dmm1").is_none());
    assert!(recs(&e).is_empty());
}

/// #448: a step planned before an earlier change on its target lost its
/// outcome is refused at commit with `outcome_unknown`, not applied over it.
#[test]
fn regression_448_a_step_planned_then_its_target_became_unknown_is_refused_at_commit() {
    let (mut e, f) = mem();
    let a = who("agent-1");
    let p = e.plan(&a, 0, &[hold("dmm1")], None).unwrap();
    f.base.set_unknown("dmm1");
    let r = e.commit_plan(&a, 1, &p.id(), KEY);
    assert!(r.is_error, "{}", r.line);
    assert_eq!(refusal_code(&r), "outcome_unknown");
    assert_eq!(e.world(), (0, 0));
    assert!(recs(&e).is_empty());
}

/// #450: anything outside the closed vocabulary is refused before any job.
#[test]
fn regression_450_anything_outside_the_closed_vocabulary_is_refused_before_any_job() {
    let (mut e, _f) = mem();
    let a = who("agent-1");
    let mut args = request_args();
    args["instruction"] = json!("set_supply_20v");
    let r = e.invoke_direct(&a, 0, &request("rail_5v", args), KEY);
    assert_eq!(code(&r), "not_in_vocabulary");
    let mut args = request_args();
    args["timeout_s"] = json!(601);
    let r = e.invoke_direct(&a, 0, &request("rail_5v", args), KEY2);
    assert_eq!(code(&r), "timeout_out_of_range");
    let mut args = request_args();
    args["expect"]["low"] = json!(4.75);
    let r = e.invoke_direct(&a, 0, &request("rail_5v", args), KEY3);
    assert_eq!(code(&r), "bad_decimal");
    assert!(e.lane().jobs().jobs().is_empty());
    assert!(recs(&e).is_empty());
}

// ---- #519: partial and put-back -----------------------------------------------------

/// #519: a later step that fails after earlier steps landed is `partial` in
/// an `ordered_stop` plan, also when the failing step is the last one. Here
/// the note log fills after the plan was made, so the last step fails at its
/// run (the old test failed a release by taking the hold away, which the
/// engine's re-check at commit now refuses before any step).
#[test]
fn regression_519_a_last_step_that_fails_after_earlier_ones_landed_is_partial() {
    let (mut e, _f) = mem();
    let a = who("agent-1");
    let r = e.invoke_direct(&a, 0, &hold("dmm1"), KEY);
    let hd = item_id(&r);
    let p = e.plan(&a, 1, &[release(&hd), note("x")], None).unwrap();
    assert_eq!(p.guarantee, mws_engine::receipt::Guarantee::OrderedStop);
    fill_notes(&mut e, "agent-1");
    let r = e.commit_plan(&a, 2, &p.id(), KEY2);
    assert_eq!(mws(&r)["outcome"], "partial", "{}", r.line);
    assert_eq!(mws(&r)["items"][0]["outcome"], "applied");
    assert_eq!(mws(&r)["items"][1]["outcome"], "not_attempted");
    assert_eq!(e.world(), (0, MAX_NOTES), "the release landed and stays");
    assert!(e.unsettled_seqs().is_empty());
    // The key is bound to the partial outcome: a retry replays it.
    assert!(e.query_key(&a, KEY2).settled);
}

/// #519: when the outcome of a call that failed before its effect cannot be
/// journaled, the key is still in flight and the reply never says it is free.
/// Changed: there is no per-step marker; the intent is the marker, and the
/// outcome is what cannot be written.
#[test]
fn regression_519_a_marker_failure_that_cannot_be_settled_says_the_key_is_not_free() {
    let (mut e, _f, down) = flaky();
    let a = who("agent-1");
    let p = e.plan(&a, 0, &[note("x")], None).unwrap();
    fill_notes(&mut e, "agent-1");
    down.outcomes(true);
    let r = e.commit_plan(&a, 1, &p.id(), KEY);
    down.outcomes(false);
    assert!(r.is_error, "{}", r.line);
    assert_eq!(e.world(), (0, MAX_NOTES), "the note never landed");
    // The key is in flight, not free: a retry gets in_progress and no effect.
    let q = e.query_key(&a, KEY);
    assert!(q.bound && !q.settled, "{q:?}");
    // The same request again (a different one under the key is
    // `idempotency_key_reused`).
    let retry = e.commit_plan(&a, 2, &p.id(), KEY);
    assert_eq!(code(&retry), "in_progress");
    assert_eq!(e.world(), (0, MAX_NOTES));
}

/// #519: a plan refused at commit with `version_conflict` is already used up;
/// the fix text says so, and the same plan id is gone.
#[test]
fn regression_519_a_version_conflict_at_commit_says_the_plan_is_used_up() {
    let (mut e, f) = mem();
    let a = who("agent-1");
    let p = e.plan(&a, 0, &[hold("dmm1")], None).unwrap();
    f.base.clear("agent-1");
    let r = e.commit_plan(&a, 1, &p.id(), KEY);
    assert_eq!(code(&r), "version_conflict");
    assert!(
        refusal_fix(&r).contains("the plan is used up: make a new plan"),
        "{}",
        refusal_fix(&r)
    );
    // It is used up: the same plan id is gone.
    let r = e.commit_plan(&a, 2, &p.id(), KEY2);
    assert_eq!(code(&r), "no_such_plan");
    assert_eq!(e.world(), (0, 0));
}

// ---- #451: capture.start, capture.stop, job.cancel -----------------------------------

fn cap(instrument: &str, rate: u64) -> OpRequest {
    op(
        "capture.start",
        instrument,
        json!({
            "mode": "host_poll",
            "source": format!("{instrument}/volts_dc"),
            "rate": rate,
            "duration": 60,
            "stop_when": [{ "source": format!("{instrument}/volts_dc"), "cmp": "gt",
                            "value": "30", "within_ms": 2000, "hold_ms": 0 }],
        }),
    )
}

fn job_op(kind: &str, job: &str) -> OpRequest {
    op(kind, job, json!({}))
}

#[test]
fn regression_451_a_capture_starts_as_a_job_and_is_journaled() {
    let (mut e, _f) = mem();
    let r = e.invoke_direct(&who("agent-1"), 0, &cap("dmm1", 1), KEY);
    assert!(!r.is_error, "{}", r.line);
    let job = e
        .lane()
        .captures()
        .job(&item_id(&r))
        .expect("the job is held");
    assert!(job.running);
    assert_eq!(job.owner, "agent-1");
    assert_eq!(recs(&e).len(), 2, "the intent and the outcome");
}

#[test]
fn regression_451_a_second_capture_on_the_same_instrument_is_refused() {
    let (mut e, _f) = mem();
    assert!(
        !e.invoke_direct(&who("agent-1"), 0, &cap("dmm1", 1), KEY)
            .is_error
    );
    let r = e.invoke_direct(&who("agent-2"), 1, &cap("dmm1", 1), KEY2);
    assert!(r.is_error);
    assert_eq!(code(&r), "already_capturing");
    assert_eq!(e.lane().captures().jobs().all().count(), 1);
    // Another instrument is free.
    assert!(
        !e.invoke_direct(&who("agent-2"), 2, &cap("dmm2", 1), KEY3)
            .is_error
    );
}

#[test]
fn regression_451_two_capture_starts_on_one_instrument_in_one_plan_are_refused() {
    let (mut e, _f) = mem();
    let r = e
        .plan(&who("agent-1"), 0, &[cap("dmm1", 1), cap("dmm1", 1)], None)
        .unwrap_err();
    assert_eq!(r.code(), "conflicting_steps");
    assert_eq!(r.problems[0].step, Some(1));
    assert_eq!(e.lane().captures().jobs().all().count(), 0);
    assert!(recs(&e).is_empty(), "no intent was journaled");
    // The tool's own check says it too.
    let by_tool = e
        .plan_for(
            &W::default(),
            "agent-1",
            0,
            &[cap("dmm1", 1), cap("dmm1", 1)],
            None,
        )
        .unwrap_err();
    assert!(matches!(by_tool, PlanRefused::Steps(_)), "{by_tool:?}");
    assert_eq!(by_tool.code(), "conflicting_steps");
}

#[test]
fn regression_451_a_capture_outside_the_limits_is_refused_before_any_effect() {
    let (mut e, _f) = mem();
    let r = e.invoke_direct(&who("agent-1"), 0, &cap("dmm1", 6), KEY);
    assert!(r.is_error);
    assert_eq!(code(&r), "limit_out_of_range");
    assert_eq!(e.lane().captures().jobs().all().count(), 0);
    assert!(recs(&e).is_empty(), "no intent was journaled");
}

#[test]
fn regression_451_only_the_owner_stops_or_cancels_a_job() {
    let (mut e, _f) = mem();
    let (a, b) = (who("agent-1"), who("agent-2"));
    let job = item_id(&e.invoke_direct(&a, 0, &cap("dmm1", 1), KEY));
    for (i, kind) in ["capture.stop", "job.cancel"].into_iter().enumerate() {
        let r = e.invoke_direct(&b, 1, &job_op(kind, &job), &format!("key-0000000{i}"));
        assert!(r.is_error, "{kind}");
        assert_eq!(code(&r), "no_such_job", "{kind}");
        assert!(e.lane().captures().job(&job).unwrap().running);
    }
    let r = e.invoke_direct(&a, 2, &job_op("capture.stop", &job), KEY3);
    assert!(!r.is_error, "{}", r.line);
    assert!(!e.lane().captures().job(&job).unwrap().running);
}

#[test]
fn regression_451_a_job_cancel_ends_the_job_and_keeps_its_record() {
    let (mut e, _f) = mem();
    let a = who("agent-1");
    let job = item_id(&e.invoke_direct(&a, 0, &cap("dmm1", 1), KEY));
    let r = e.invoke_direct(&a, 1, &job_op("job.cancel", &job), KEY2);
    assert!(!r.is_error, "{}", r.line);
    let rec = e.lane().captures().jobs().get(&job).unwrap();
    assert!(matches!(
        rec.state,
        capture::State::Ended {
            how: capture::Ended::Cancelled,
            ..
        }
    ));
    // The instrument is free again.
    assert!(!e.invoke_direct(&a, 2, &cap("dmm1", 1), KEY3).is_error);
}

// ---- #499: the journal's rules, over the engine's journal ------------------------------

/// An intent with no outcome in the engine's journal, then a restart through
/// the daemon's start; what the restart made of it.
fn open_intent_then_restart(tag: &str) -> (KeyView, usize) {
    let dir = scratch(tag);
    let uid = crate::peer::current_uid();
    let a = who("agent-1");
    {
        let EngineJournal::Ready(mut first) = startup::start(&dir, uid, 0, 0) else {
            panic!("the engine journal starts");
        };
        // The call died between its intent and its outcome.
        first
            .engine
            .engine_mut()
            .journal_mut()
            .append_intent(&EngineIntent {
                principal: engine_principal("agent-1"),
                idempotency_key: KEY.to_owned(),
                request_digest: "d1".to_owned(),
                plan_id: Some("pl-9".to_owned()),
                steps: vec![json!({ "kind": "note.add", "target": "unit" })],
                at_ms: 1,
                meta: None,
            })
            .unwrap();
    }
    let EngineJournal::Ready(second) = startup::start(&dir, uid, 0, 0) else {
        panic!("the engine journal restarts");
    };
    let q = second.engine.query_key(&a, KEY);
    let settled = second.settled_at_restart;
    drop(second);
    let _ = fs::remove_dir_all(dir);
    (q, settled)
}

/// #499: an intent a restart finds with no outcome is settled as `unknown`,
/// never as applied, even though nothing is known to have been sent. Changed:
/// the old journal let the owner assume "not sent" and settle by the
/// effects it had journaled; the engine's restart never assumes.
#[test]
fn regression_499_owner_assumed_not_sent_cannot_be_applied() {
    let (q, settled) = open_intent_then_restart("499-not-sent");
    assert_eq!(settled, 1);
    let outcome = q.outcome.expect("the key is settled");
    assert_ne!(outcome.word, "applied");
    assert_ne!(outcome.word, "partial");
    assert_eq!(outcome.word, "unknown");
}

/// #499: and never as `not_applied` either (the intent may have been sent),
/// and the key stays bound to that outcome, so a retry cannot run twice.
#[test]
fn regression_499_owner_assumed_sent_cannot_be_not_applied_or_applied() {
    let (q, _) = open_intent_then_restart("499-sent");
    assert!(q.bound && q.settled);
    let outcome = q.outcome.unwrap();
    assert!(outcome.at_restart);
    assert_ne!(outcome.word, "not_applied");
    assert_ne!(outcome.word, "applied");
    assert_eq!(outcome.code.as_deref(), Some("outcome_unknown"));
}

/// #499: an outcome that disagrees with the journal is refused and writes
/// nothing: a second outcome for an intent that is already settled, or one
/// for an intent that does not exist. The journal is not poisoned by it.
#[test]
fn regression_499_record_outcome_refuses_a_live_outcome_that_disagrees() {
    let (mut e, _f, dir) = filed("499-live");
    let a = who("agent-1");
    let first = e.invoke_direct(&a, 0, &hold("dmm1"), KEY);
    assert_eq!(mws(&first)["outcome"], "applied");
    let len = e.engine().journal().len();
    for intent in [Some(1), Some(77), None] {
        let wrong = EngineOutcome {
            intent,
            receipt: json!({ "mws": { "outcome": "not_applied" } }),
            before: vec![None],
        };
        assert!(
            e.engine_mut().journal_mut().append_outcome(&wrong).is_err(),
            "{intent:?}"
        );
    }
    assert_eq!(e.engine().journal().len(), len, "nothing was written");
    assert!(!e.engine().journal().is_poisoned());
    // The key still replays what really happened.
    let again = e.invoke_direct(&a, 1, &hold("dmm1"), KEY);
    assert_eq!(mws(&again)["outcome"], "applied");
    assert_eq!(mws(&again)["replayed"], true);
    let _ = fs::remove_dir_all(dir);
}

/// #499: no effect without the intent journaled first, and an outcome never
/// stands without an open intent. Over a journal whose intent write fails,
/// and over the file journal's own refusal of an outcome with no intent.
#[test]
fn regression_499_every_effect_needs_the_started_marker_first() {
    let (mut e, _f, down) = flaky();
    let a = who("agent-1");
    down.intents(true);
    for i in 0..3 {
        let r = e.invoke_direct(&a, i, &note("x"), KEY);
        assert!(r.is_error);
        assert_eq!(e.world(), (0, 0), "no effect without an intent");
    }
    down.intents(false);
    assert!(!e.invoke_direct(&a, 4, &note("x"), KEY).is_error);
    let recs = recs(&e);
    assert!(
        matches!(recs[0], Record::Intent(1, _)),
        "the intent is first"
    );
    assert!(matches!(recs[1], Record::Outcome(2, _)));
    // The file journal never writes an outcome for no open intent.
    let (mut f, _facts, dir) = filed("499-marker");
    let outcome = EngineOutcome {
        intent: Some(1),
        receipt: json!({}),
        before: Vec::new(),
    };
    assert!(f
        .engine_mut()
        .journal_mut()
        .append_outcome(&outcome)
        .is_err());
    assert_eq!(f.engine().journal().len(), 0);
    assert!(!f.engine().journal().is_poisoned());
    let _ = fs::remove_dir_all(dir);
}

/// #499: a second open of a held journal is locked out, touches nothing, and
/// the first keeps working. Through the daemon's start.
#[test]
fn regression_499_a_second_open_of_a_held_journal_is_locked_out() {
    let dir = scratch("499-lock");
    let uid = crate::peer::current_uid();
    let EngineJournal::Ready(mut first) = startup::start(&dir, uid, 0, 0) else {
        panic!("the first start is ready");
    };
    let file = dir.join("journal").join("intents.jrn");
    let one = first.engine.invoke(
        &W::default(),
        "agent-1",
        0,
        true,
        raw(
            vec![json!({ "op": "note.add", "target": "unit", "args": { "text": "x" } })],
            KEY,
        ),
    );
    assert!(!one.is_error, "{}", one.line);
    let bytes = fs::read(&file).unwrap();
    let second = startup::start(&dir, uid, 0, 0);
    assert!(!second.is_ready(), "the held journal is not opened twice");
    drop(second);
    // The file was not touched, and the first journal still works.
    assert_eq!(fs::read(&file).unwrap(), bytes);
    let two = first
        .engine
        .invoke_direct(&who("agent-1"), 1, &note("y"), KEY2);
    assert!(!two.is_error, "{}", two.line);
    drop(first);
    // Once it is dropped the lock is free.
    assert!(startup::start(&dir, uid, 0, 0).is_ready());
    let _ = fs::remove_dir_all(dir);
}

// ---- #500: the journal entry and the latch ------------------------------------------------

/// #500: an entry's hash is the journal's chain hash, the same before and
/// after a reopen, and the receipt names it.
#[test]
fn regression_500_entry_hash_matches_the_chain_before_and_after_a_reopen() {
    let (mut e, f, dir) = filed("500-hash");
    let a = who("agent-1");
    let r1 = e.invoke_direct(&a, 0, &note("one"), KEY);
    let r2 = e.invoke_direct(&a, 1, &note("two"), KEY2);
    assert_eq!(saw(&r2)["journal"]["entry"], "jr-3");
    let before: Vec<String> = (1..=4)
        .map(|s| e.engine().journal().entry_hash_hex(s).unwrap())
        .collect();
    assert_eq!(before.iter().collect::<BTreeSet<_>>().len(), 4, "a chain");
    assert_eq!(saw(&r1)["journal"]["sha256"], before[0].as_str());
    assert_eq!(saw(&r2)["journal"]["sha256"], before[2].as_str());
    assert_eq!(e.engine().journal().entry_hash_hex(0), None);
    assert_eq!(e.engine().journal().entry_hash_hex(5), None);
    drop(e);
    let mut e = open_at(&dir, &f, 2_000_000);
    for (i, want) in before.iter().enumerate() {
        let got = e.engine().journal().entry_hash_hex(i as u64 + 1);
        assert_eq!(got.as_deref(), Some(want.as_str()), "entry {}", i + 1);
    }
    let r = e.invoke_direct(&a, 0, &note("two"), KEY2);
    assert_eq!(saw(&r)["journal"]["sha256"], before[2].as_str());
    let _ = fs::remove_dir_all(dir);
}

/// The words the host's latch gives for every state it can be in.
fn latch_words() -> Vec<&'static str> {
    use crate::latch::HostLatch;
    use sawbones_mcp::Latch;
    use sawbones_supervisor::Origin;
    let mut words = vec![HostLatch::new().view().by, HostLatch::carried().view().by];
    for origin in [
        Origin::Device,
        Origin::Plugin,
        Origin::File,
        Origin::Page,
        Origin::Image,
        Origin::Speech,
        Origin::Note,
    ] {
        let mut l = HostLatch::new();
        l.begin_turn();
        l.taint(origin);
        words.push(l.view().by);
    }
    words
}

/// #500: every state of the host's latch has a closed word, the one the plan
/// and the journaled intent carry.
#[test]
fn regression_500_every_host_latch_state_maps_to_a_journal_word() {
    let words = latch_words();
    assert_eq!(
        words,
        [
            "host_start",
            "carried_over",
            "device_input",
            "plugin_output",
            "file",
            "page",
            "image",
            "speech",
            "note"
        ]
    );
    assert_eq!(
        words.iter().collect::<BTreeSet<_>>().len(),
        words.len(),
        "no two states share a word"
    );
    // The word is a part of the latch stamp, so of the plan's digest.
    let (mut e, f) = mem();
    let a = who("agent-1");
    let mut digests = BTreeSet::new();
    for word in &words {
        f.base.taint("agent-1", word);
        let p = e.plan(&a, 0, &[note("x")], None).unwrap();
        assert!(
            p.reads()
                .iter()
                .any(|(t, v)| t == "agent-1:latch:-" && v.0.contains(word)),
            "{word}"
        );
        digests.insert(p.digest);
    }
    assert_eq!(digests.len(), words.len());
}

/// #500: the journaled intent names the latch state and what tripped it, and
/// they are read back after a restart.
#[test]
fn regression_500_the_latch_record_names_the_taint() {
    let (mut e, f, dir) = filed("500-latch");
    let a = who("agent-1");
    let words = latch_words();
    for (i, word) in words.iter().enumerate() {
        f.base.taint("agent-1", word);
        let r = e.invoke_direct(&a, i as u64, &note("x"), &format!("unit-test-key-{i:02}"));
        assert_eq!(saw(&r)["latch"], "tripped");
    }
    f.base.clear("agent-1");
    let r = e.invoke_direct(&a, 20, &note("x"), "unit-test-key-20");
    assert_eq!(saw(&r)["latch"], "clear");
    drop(e);
    let e = open_at(&dir, &f, 2_000_000);
    let metas: Vec<Value> = intents(&e)
        .into_iter()
        .map(|i| i.meta.unwrap()["saw"].clone())
        .collect();
    assert_eq!(metas.len(), words.len() + 1);
    for (m, word) in metas.iter().zip(&words) {
        assert_eq!(m["latch"], "tripped");
        assert_eq!(m["latch_by"], *word);
    }
    assert_eq!(metas[words.len()]["latch"], "clear");
    assert_eq!(metas[words.len()]["latch_by"], "none");
    let _ = fs::remove_dir_all(dir);
}

/// #500: what a receipt shows of a landed step is in a closed grammar: a
/// proof of four fixed fields with a closed verdict, and values of three.
/// Changed: the engine's proof is the one S.A.W. kind of it
/// (`verified_self_reported` of the unit, age 0); the old journal's decimal
/// text grammar for before and after readings has no counterpart because no
/// kind records a reading value.
#[test]
fn regression_500_proof_carries_source_age_and_values_in_a_closed_grammar() {
    let (mut e, _f) = mem();
    let a = who("agent-1");
    let p = e
        .plan(&a, 0, &[hold("dmm1"), note("probe on the rail")], None)
        .unwrap();
    let r = e.commit_plan(&a, 1, &p.id(), KEY);
    let s = saw(&r);
    let proof = s["proof"].as_array().unwrap();
    assert_eq!(proof.len(), 2);
    for p in proof {
        let keys: BTreeSet<&str> = p.as_object().unwrap().keys().map(String::as_str).collect();
        assert_eq!(
            keys,
            BTreeSet::from(["age_ms", "source", "step", "verdict"])
        );
        assert_eq!(p["verdict"], "verified_self_reported");
        assert_eq!(p["source"], "unit");
        assert_eq!(p["age_ms"], 0);
    }
    assert!(s["values"].as_array().unwrap().is_empty());
    for v in mws(&r)["values"].as_array().unwrap() {
        let keys: BTreeSet<&str> = v.as_object().unwrap().keys().map(String::as_str).collect();
        assert_eq!(keys, BTreeSet::from(["from", "pointer", "to"]));
    }
}

// ---- #474, #475: the journal's refusals ---------------------------------------------------

/// #475: a poisoned journal is `journal_unavailable` on every call, and the
/// refusal is not journaled (nothing is appended to a journal that failed).
#[test]
fn regression_475_a_poisoned_journal_is_unavailable_and_that_refusal_is_not_journaled() {
    let (mut e, _f, dir) = filed("475");
    let a = who("agent-1");
    break_mirror(&dir);
    let r = e.invoke_direct(&a, 0, &note("x"), KEY);
    assert_eq!(code(&r), "journal_unavailable");
    assert!(e.engine().journal().is_poisoned());
    let n = e.engine().journal().len();
    // Every later write answers the same one code, and writes nothing.
    for (i, key) in [KEY2, KEY3].into_iter().enumerate() {
        let r = e.invoke_direct(&a, 1 + i as u64, &note("y"), key);
        assert!(r.is_error);
        assert_eq!(code(&r), "journal_unavailable");
    }
    let bad = e.invoke(
        &W::default(),
        "agent-1",
        5,
        false,
        raw(vec![json!(1)], KEY2),
    );
    assert!(bad.is_error);
    assert_eq!(e.engine().journal().len(), n, "no refusal was journaled");
    assert_eq!(e.world(), (0, 0));
    let _ = fs::remove_dir_all(dir);
}

// ---- #501: what a plan says and binds ---------------------------------------------------

/// #501: a floor of `compensated` is refused even when `all_or_nothing` is
/// possible, naming the strongest, and no plan id is made.
#[test]
fn regression_501_a_floor_of_compensated_is_refused_even_when_all_or_nothing_is_possible() {
    let (mut e, _f) = mem();
    let r = e
        .plan_for(
            &W::default(),
            "agent-1",
            0,
            &[hold("dmm1")],
            Some(Guarantee::Compensated),
        )
        .unwrap_err();
    assert_eq!(r.code(), "guarantee_unavailable");
    assert!(matches!(
        r,
        PlanRefused::Guarantee {
            strongest: Guarantee::AllOrNothing,
            ..
        }
    ));
    assert_eq!(e.engine().live_plans(), 0, "no plan id was made");
}

/// #448: another principal's hold reads as none in every order, never as a
/// conflict that would name its instrument; the caller's own hold still
/// conflicts with a second step on it.
#[test]
fn regression_448_conflict_check_does_not_reveal_foreign_holds() {
    let (mut e, _f) = mem();
    let (me, them) = (who("agent-1"), who("agent-2"));
    let hd = item_id(&e.invoke_direct(&them, 0, &hold("dmm1"), KEY));
    let w = W {
        instruments: vec!["dmm1", "dmm2"],
        ..W::default()
    };
    let codes = |e: &mut SawEngine<MemoryJournal>,
                 ops: &[OpRequest]|
     -> Vec<Option<&'static str>> {
        let PlanRefused::Steps(steps) = e.plan_for(&w, "agent-1", 1, ops, None).unwrap_err() else {
            panic!("the steps are refused");
        };
        steps
            .iter()
            .map(|s| match s.verdict {
                StepVerdict::Refused { code, .. } => Some(code),
                _ => None,
            })
            .collect()
    };
    // Plans see the facts of the engine's own domain: `MemoryFacts` knows
    // dmm1 and dmm2, and the hold of agent-2 is in the domain's own store.
    assert_eq!(
        codes(&mut e, &[hold("dmm1"), release(&hd)]),
        [Some("held"), Some("no_such_hold")]
    );
    assert_eq!(
        codes(&mut e, &[release(&hd), hold("dmm1")]),
        [Some("no_such_hold"), Some("held")]
    );
    // The caller's own hold still conflicts with a second step on it.
    let mine = item_id(&e.invoke_direct(&me, 2, &hold("dmm2"), KEY2));
    let c = codes(&mut e, &[release(&mine), hold("dmm2")]);
    assert_eq!(c[1], Some("conflicting_steps"));
}

/// #448: an unsettled change on a target the caller cannot see does not
/// reveal that it exists; one the caller can see answers `outcome_unknown`.
#[test]
fn regression_448_outcome_unknown_does_not_reveal_foreign_ids() {
    let (mut e, f) = mem();
    let (me, them) = (who("agent-1"), who("agent-2"));
    let hd = item_id(&e.invoke_direct(&them, 0, &hold("dmm1"), KEY));
    // Another principal has an unsettled change on its hold and on a handle
    // the caller cannot see.
    f.base.set_unknown(&hd);
    f.base.set_unknown("rd-77");
    let w = W::default();
    let code_of = |e: &mut SawEngine<MemoryJournal>, ops: &[OpRequest]| {
        e.plan_for(&w, "agent-1", 1, ops, None).unwrap_err().code()
    };
    assert_eq!(code_of(&mut e, &[release(&hd)]), "no_such_hold");
    let mark = op("timemark.add", "rd-77", json!({ "label": "start" }));
    assert_eq!(code_of(&mut e, &[mark]), "no_such_handle");
    // A target the caller can see still answers outcome_unknown.
    f.base.set_unknown("dmm1");
    assert_eq!(code_of(&mut e, &[hold("dmm1")]), "held");
    // The caller's own hold, with an unsettled change on it, is visible to
    // the caller: it answers outcome_unknown.
    let mine = item_id(&e.invoke_direct(&me, 2, &hold("dmm2"), KEY2));
    f.base.set_unknown(&mine);
    assert_eq!(code_of(&mut e, &[release(&mine)]), "outcome_unknown");
}

/// #501: a refusal keeps every step's verdict, the refused and the ones that
/// would apply.
#[test]
fn regression_501_a_refusal_keeps_every_steps_verdict() {
    let (mut e, _f) = mem();
    let r = e
        .plan_for(
            &W::default(),
            "agent-1",
            0,
            &[hold("dmm1"), hold("nope")],
            None,
        )
        .unwrap_err();
    let PlanRefused::Steps(steps) = &r else {
        panic!("{r:?}")
    };
    assert_eq!(steps.len(), 2);
    assert_eq!(steps[0].verdict, StepVerdict::WouldApply);
    assert!(matches!(
        steps[1].verdict,
        StepVerdict::Refused {
            code: "no_such_instrument",
            ..
        }
    ));
}

/// #501: the latch state is bound into the plan and its digest: the same list
/// under a latch tripped in another turn is another plan.
#[test]
fn regression_501_the_latch_state_is_bound_into_the_plan_and_its_digest() {
    let (mut e, f) = mem();
    let a = who("agent-1");
    f.base.clear("agent-1");
    let latch_of = |p: &mws_engine::engine::PlanRecord| {
        p.reads()
            .into_iter()
            .find(|(t, _)| t == "agent-1:latch:-")
            .map(|(_, v)| v.0)
            .unwrap()
    };
    let p1 = e.plan(&a, 0, &[note("x")], None).unwrap();
    assert_eq!(latch_of(&p1), "latch:1:none:0");
    // The same list under a latch tripped in another turn is another plan.
    f.base.taint("agent-1", "device_input");
    let p2 = e.plan(&a, 0, &[note("x")], None).unwrap();
    assert!(latch_of(&p2).starts_with("latch:0:device_input:"));
    assert_ne!(p1.digest, p2.digest);
    f.base.taint("agent-1", "device_input");
    let p3 = e.plan(&a, 0, &[note("x")], None).unwrap();
    assert_ne!(latch_of(&p2), latch_of(&p3));
    assert_ne!(p2.digest, p3.digest);
}

/// #501: the hold facts a step relies on are in the plan and its digest.
/// Changed: an acquire of a hold the caller already has is a no-op, and the
/// engine's plan keeps no read for a no-op; its digest still differs, by the
/// no-op mark.
#[test]
fn regression_501_hold_facts_are_relied_on_and_in_the_digest() {
    let (mut e, _f) = mem();
    let a = who("agent-1");
    let w = W {
        instruments: vec!["dmm1"],
        ..W::default()
    };
    let relies = |e: &mut SawEngine<MemoryJournal>, op: OpRequest| {
        let p = e.plan_for(&w, "agent-1", 0, &[op], None).unwrap();
        (p.steps[0].relies_on.clone(), p.record.digest)
    };
    let (none, none_digest) = relies(&mut e, hold("dmm1"));
    assert_eq!(none, Some(("dmm1".into(), "hold:none".into())));
    // The caller's own hold appears: the acquire is a no-op relying on it.
    let hd = item_id(&e.invoke_direct(&a, 1, &hold("dmm1"), KEY));
    let (own, own_digest) = relies(&mut e, hold("dmm1"));
    assert_eq!(own, Some(("dmm1".into(), "hold:self".into())));
    assert_ne!(none_digest, own_digest);
    // A release relies on the hold id.
    let (rel, _) = relies(&mut e, release(&hd));
    assert_eq!(rel, Some((hd.clone(), format!("hold:{hd}"))));
}

/// #501: stdio and simulated plan ids do not restart at `pl-1`.
#[test]
fn regression_501_stdio_and_sim_plan_ids_start_above_zero() {
    let span = MAX_PLANS_PER_RUN + 1;
    for _ in 0..8 {
        let start = random_start();
        assert!(start >= span, "{start}");
        assert_eq!(
            start % span,
            0,
            "a multiple of the span: a run's ids never overlap"
        );
    }
    let (mut e, _f) = mem_from(random_start());
    let p = e.plan(&who("agent-1"), 0, &[note("x")], None).unwrap();
    assert_ne!(p.id(), "pl-1");
}

// ---- #538 stage 6: holds in the engine's hold store -------------------------------

/// #538: a hold the S.A.W. takes is an engine hold, so the engine's own check
/// at commit refuses another principal's plan on the held target (`locked`,
/// naming the holder), lets and lets the holder's through with its fence.
#[test]
fn regression_538_a_hold_taken_through_saw_blocks_another_principals_commit_in_the_engine() {
    let (mut e, _f) = mem();
    let (a, b) = (who("agent-1"), who("agent-2"));
    // The plan is made while dmm1 is free; the hold comes after.
    let p = e.plan(&b, 0, &[cap("dmm1", 1)], None).unwrap();
    let hd = item_id(&e.invoke_direct(&a, 1, &hold("dmm1"), KEY));
    // The hold is in the engine's store, with a fence.
    let h = mws_engine::hold::HoldStore::on(e.engine().holds(), "dmm1", 1).expect("an engine hold");
    assert_eq!(h.id, hd);
    assert_eq!(h.holder.agent, "agent-1");
    let r = e.commit_plan(&b, 2, &p.id(), KEY2);
    assert!(r.is_error, "{}", r.line);
    assert_eq!(refusal_code(&r), "locked");
    assert_eq!(
        r.receipt.as_ref().unwrap()["engine"]["refusal"]["held_by"],
        "agent-1"
    );
    assert!(e.lane().captures().on("dmm1").is_none(), "nothing ran");
    // The holder's own plan carries its fence and goes through.
    let own = e.plan(&a, 3, &[cap("dmm1", 1)], None).unwrap();
    let r = e.commit_plan(&a, 4, &own.id(), KEY3);
    assert!(!r.is_error, "{}", r.line);
    // A target nobody holds is free for the other principal.
    let free = e.plan(&b, 5, &[cap("dmm2", 1)], None).unwrap();
    assert!(
        !e.commit_plan(&b, 6, &free.id(), "unit-test-key-04")
            .is_error
    );
}

/// #538: the S.A.W.'s own limits survive the move: 256 holds in all (across
/// principals), a hold id is never reused, and a hold never lapses however
/// late it is.
#[test]
fn regression_538_saw_hold_limit_is_256_and_holds_never_expire() {
    let (mut e, f) = mem();
    let (a, b) = (who("agent-1"), who("agent-2"));
    for n in 0..crate::engine::MAX_HOLDS {
        f.base.enrol(&format!("inst{n}"));
    }
    f.base.enrol("one-too-many");
    let mut first = String::new();
    for n in 0..crate::engine::MAX_HOLDS {
        // Two principals share the 256.
        let p = if n % 2 == 0 { &a } else { &b };
        let r = e.invoke_direct(
            p,
            0,
            &hold(&format!("inst{n}")),
            &format!("unit-key-{n:05}"),
        );
        assert_eq!(mws(&r)["outcome"], "applied", "{n}: {}", r.line);
        if n == 0 {
            first = item_id(&r);
        }
    }
    assert_eq!(first, "hd-1");
    assert_eq!(e.world().0, crate::engine::MAX_HOLDS);
    let r = e.invoke_direct(&a, 0, &hold("one-too-many"), "unit-key-over");
    assert_eq!(mws(&r)["outcome"], "not_applied", "{}", r.line);
    assert_eq!(e.world().0, crate::engine::MAX_HOLDS);
    // No time to live: far in the future the hold is still there and still holds.
    let late = u64::MAX - 1;
    assert!(mws_engine::hold::HoldStore::on(e.engine().holds(), "inst0", late).is_some());
    let w = W::default();
    assert_eq!(
        e.plan_for(&w, "agent-2", late, &[hold("inst0")], None)
            .unwrap_err()
            .code(),
        "held"
    );
    // A release makes room; the new id is the next number, not a reused one.
    let r = e.invoke_direct(&a, late, &release(&first), "unit-key-rel");
    assert_eq!(mws(&r)["outcome"], "applied", "{}", r.line);
    let r = e.invoke_direct(&a, late, &hold("one-too-many"), "unit-key-fit");
    assert_eq!(item_id(&r), format!("hd-{}", crate::engine::MAX_HOLDS + 1));
}
