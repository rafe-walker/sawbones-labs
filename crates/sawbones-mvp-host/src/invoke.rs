//! `invoke_safe`: the commit of the safe lane (design `docs/triage-ax-design.md`,
//! sections 9.2 to 9.7; issue #449).
//!
//! `invoke_safe {plan_id, idempotency_key}` commits a plan; `invoke_safe
//! {ops, idempotency_key}` commits **exactly one** operation in one call. A
//! list of two or more goes through `plan`.
//!
//! What a call does, in order:
//!
//! 1. The arguments are checked: exactly one of `plan_id` and `ops`, the key's
//!    shape, one operation on the direct path (`wrong_tool`, naming `plan`,
//!    for more).
//! 2. **The key is checked first**, before the plan id (9.4, 9.5). A key that
//!    names a settled request gets the first receipt again with
//!    `replayed: true` and no new effect; one bound to a different request is
//!    `idempotency_key_reused`; one whose intent has no outcome is
//!    `unknown`/`in_progress`, retry with the same key. A plan that is gone
//!    (void after a restart, already used) does not hide a key that was
//!    journaled: the binding answers first.
//! 3. The lane. A plan or operation above the safe lane is `wrong_tool`, with
//!    the name of the right tool; the plan is not used up.
//! 4. The plan is taken (single use) and every step is checked again against
//!    the S.A.W. through the planner's own validation (no second classifier):
//!    the plan is rebuilt from its steps and must come out with the same
//!    digest, so every version and fact it relied on still holds. The direct
//!    path runs its one operation through the same planner. `if_version` is
//!    required where the kind's conflict policy is `reject_if_stale`
//!    (`version_required`).
//! 5. The intent is journaled and synced **before the first effect**, with the
//!    caller's latch state and its taint origin. If the journal cannot be
//!    written nothing happens (`journal_unavailable`). The planner and the
//!    journal are the S.A.W.'s own, the ones `plan` uses.
//! 6. The steps run in order, each journaled the way the journal's rules
//!    require (#499, #500): a step that cannot run is refused first, with
//!    nothing journaled for it; otherwise its `write_started` marker is
//!    synced **before** the effect (if that write fails the effect does not
//!    start), then the effect, then a `proof` (`verified_self_reported`,
//!    source `unit`: the S.A.W.'s own stores report their new state, and no
//!    other instrument can show a hold or a note), so every step of an
//!    `applied` outcome has a proof. A put-back journals `undone`. Records
//!    (notes) were staged last by the planner. A failed step is undone per
//!    the guarantee. The outcome is journaled and the receipt is built by
//!    [`crate::receipt`]; its `journal.sha256` is [`Journal::entry_hash`] of
//!    the intent entry.
//!
//! A refusal before any effect changes nothing and leaves the key free: no
//! intent is journaled, so the same key may be used for the retry. (Nothing is
//! written to the journal for such a refusal: a refusal binds no key, and a
//! caller could otherwise make the daemon sync a file for every bad call.)
//!
//! ## What is built here
//!
//! The daemon's own state the safe kinds act on: holds (`hd-N`, bound to a
//! principal, released by their holder only) and the unit log (`nt-N`, a note
//! is flagged `written_under_taint` when the writer's latch was tripped).
//! Both live in memory: **a restart forgets them** (persistence is a
//! follow-up). `timemark.add` is declared by the plan library, and has no
//! effect here yet: it is refused before any effect with `not_in_this_phase`.
//!
//! **PROVISIONAL**: the receipt's `structuredContent` and an output schema
//! with the custom codes are not served yet; the receipt is the JSON line
//! after the first line of the text.

use std::collections::{BTreeMap, HashMap, HashSet};

use serde::Deserialize;
use serde_json::{json, Map, Value};
use sha2::{Digest, Sha256};

use sawbones_policy::ops::{Lane, OpKind};
use sawbones_reading::UtcNanos;

use crate::capture::{self, CaptureLane};
use crate::jobs::JobIds;
use crate::journal::{
    self, Body, Digest32, Effect, IdemKey, Intent, IntentToken, Journal, JournalError, KeyStatus,
    LatchState as JLatch, Outcome as JOutcome, Principal, Step, Target, Verdict,
};
use crate::operator::{self, OperatorJobs};
use crate::plan::{
    HoldInfo, LatchStamp, OpRequest, PlanRecord, PlanRefusal, PlannedStep, Planner, StepVerdict,
    TakeError, UnitView,
};
use crate::receipt::{
    self, Item, ItemOutcome, LatchState as RLatch, ObjectRef, Operation, Proof, ProofVerdict,
    Receipt, ReceiptInput, Situation,
};
use crate::shape::hex;

/// The most notes the unit log holds (in memory).
pub const MAX_NOTES: usize = 1000;
/// The most holds the daemon keeps at once.
pub const MAX_HOLDS: usize = 256;

/// The domain tag hashed in front of a direct call's canonical operation.
const DIRECT_TAG: &str = "saw-direct/1";

// ---------------------------------------------------------------------------
// Holds and notes: the daemon's own state
// ---------------------------------------------------------------------------

/// The daemon's holds. A hold's id, `hd-N`, is never reused.
#[derive(Debug, Default)]
pub struct HoldStore {
    next: u64,
    holds: BTreeMap<u64, HoldInfo>,
}

fn number(id: &str, prefix: &str) -> Option<u64> {
    id.strip_prefix(prefix)?.parse().ok()
}

impl HoldStore {
    /// The hold on an instrument, if any.
    #[must_use]
    pub fn on(&self, instrument: &str) -> Option<&HoldInfo> {
        self.holds.values().find(|h| h.instrument == instrument)
    }

    /// The hold with id `hd-N`.
    #[must_use]
    pub fn get(&self, id: &str) -> Option<&HoldInfo> {
        self.holds.get(&number(id, "hd-")?)
    }

    /// Every hold, oldest first.
    #[must_use]
    pub fn list(&self) -> Vec<&HoldInfo> {
        self.holds.values().collect()
    }

    pub(crate) fn acquire(&mut self, instrument: &str, who: &Principal) -> Option<HoldInfo> {
        if self.holds.len() >= MAX_HOLDS {
            return None;
        }
        self.next += 1;
        let h = HoldInfo {
            id: format!("hd-{}", self.next),
            instrument: instrument.to_owned(),
            principal: who.clone(),
        };
        self.holds.insert(self.next, h.clone());
        Some(h)
    }

    pub(crate) fn release(&mut self, id: &str) -> Option<HoldInfo> {
        self.holds.remove(&number(id, "hd-")?)
    }

    /// Puts a released hold back under its own id (the undo of a release).
    fn restore(&mut self, h: HoldInfo) {
        if let Some(n) = number(&h.id, "hd-") {
            self.holds.insert(n, h);
        }
    }
}

/// One note of the unit log.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Note {
    /// Its id, `nt-N`.
    pub id: String,
    /// Who wrote it.
    pub principal: Principal,
    /// What was written.
    pub text: String,
    /// Whether the writer's latch was tripped at the time (design 9.1).
    pub written_under_taint: bool,
}

/// The unit log. A note's id, `nt-N`, is never reused.
#[derive(Debug, Default)]
pub struct NoteLog {
    next: u64,
    notes: Vec<Note>,
}

impl NoteLog {
    /// Every note, oldest first.
    #[must_use]
    pub fn notes(&self) -> &[Note] {
        &self.notes
    }

    pub(crate) fn add(&mut self, who: &Principal, text: &str, tainted: bool) -> Option<String> {
        if self.notes.len() >= MAX_NOTES {
            return None;
        }
        self.next += 1;
        let id = format!("nt-{}", self.next);
        self.notes.push(Note {
            id: id.clone(),
            principal: who.clone(),
            text: text.to_owned(),
            written_under_taint: tainted,
        });
        Some(id)
    }

    fn remove(&mut self, id: &str) {
        self.notes.retain(|n| n.id != id);
    }
}

// ---------------------------------------------------------------------------
// What the S.A.W. says
// ---------------------------------------------------------------------------

/// What the lane reads of the S.A.W. besides its own holds and the journal.
/// The S.A.W. implements it over the host, the version ledger and the caller's
/// store and latch (the same code `plan` reads them through); it changes
/// nothing.
pub trait UnitFacts {
    /// The caller's latch as the journal records it: clear, or tripped with
    /// the origin of the content that tripped it.
    fn latch_state(&self) -> JLatch;
    /// The caller's latch as the plan digest binds it.
    fn latch_stamp(&self) -> LatchStamp;
    /// Whether an instrument with this id is enrolled.
    fn instrument_enrolled(&self, id: &str) -> bool;
    /// Whether the instrument is detached (see `UnitView`).
    fn instrument_detached(&self, _id: &str) -> bool {
        false
    }
    /// The content version of a stored set of readings the caller may see.
    fn handle_version(&self, handle: &str) -> Option<String>;
    /// The node `name`, for `operator.request`: the owner's signed statement
    /// and the meter's state now. `None`: there is no such node.
    fn node(&self, _name: &str) -> Option<crate::operator::NodeInfo> {
        None
    }
    /// One look at `source` now, the baseline a request is judged from.
    fn seen(&self, _source: &str) -> Option<crate::operator::Seen> {
        None
    }
    /// Reads `capture.start`'s arguments for instrument `target` against the
    /// S.A.W., as `plan` does.
    ///
    /// # Errors
    ///
    /// The refusal, when the S.A.W. keeps no captures or the arguments fail.
    fn capture_spec(
        &self,
        _target: &str,
        _args: &Map<String, Value>,
    ) -> Result<capture::Spec, capture::Refusal> {
        Err(capture::Refusal {
            code: "not_in_this_phase",
            reason: "this S.A.W. keeps no captures here",
        })
    }
}

/// The planner's view of the S.A.W.: the S.A.W.'s facts, the lane's holds and
/// the journal.
struct View<'a> {
    facts: &'a dyn UnitFacts,
    holds: &'a HoldStore,
    captures: &'a CaptureLane,
    journal: &'a Journal,
    /// Read once per view, when a step first needs it (#489).
    index: std::cell::OnceCell<JournalIndex<'a>>,
}

impl<'a> View<'a> {
    fn new(
        facts: &'a dyn UnitFacts,
        holds: &'a HoldStore,
        captures: &'a CaptureLane,
        journal: &'a Journal,
    ) -> Self {
        View {
            facts,
            holds,
            captures,
            journal,
            index: std::cell::OnceCell::new(),
        }
    }

    fn index(&self) -> &JournalIndex<'a> {
        self.index.get_or_init(|| JournalIndex::of(self.journal))
    }
}

impl UnitView for View<'_> {
    fn latch_clear(&self, _: &Principal) -> bool {
        self.facts.latch_stamp().clear
    }

    fn latch_stamp(&self, _: &Principal) -> LatchStamp {
        self.facts.latch_stamp()
    }

    fn instrument_enrolled(&self, id: &str) -> bool {
        self.facts.instrument_enrolled(id)
    }

    fn instrument_detached(&self, id: &str) -> bool {
        self.facts.instrument_detached(id)
    }

    fn handle_version(&self, _: &Principal, handle: &str) -> Option<String> {
        self.facts.handle_version(handle)
    }

    fn node(&self, name: &str) -> Option<crate::operator::NodeInfo> {
        self.facts.node(name)
    }

    fn capture_spec(
        &self,
        target: &str,
        args: &Map<String, Value>,
    ) -> Result<capture::Spec, capture::Refusal> {
        self.facts.capture_spec(target, args)
    }

    fn capture_on(&self, instrument: &str) -> Option<capture::JobInfo> {
        self.captures.on(instrument)
    }

    fn capture_job(&self, id: &str) -> Option<capture::JobInfo> {
        self.captures.job(id)
    }

    fn hold_on(&self, instrument: &str) -> Option<HoldInfo> {
        self.holds.on(instrument).cloned()
    }

    fn hold(&self, id: &str) -> Option<HoldInfo> {
        self.holds.get(id).cloned()
    }

    fn outcome_unknown(&self, target: &str) -> bool {
        self.index().outcome_unknown(target)
    }

    fn last_settled(&self, target: &str) -> u64 {
        self.index().last_settled(target)
    }
}

/// What the journal says of every target, read in one pass (#489): the
/// targets with an intent of unknown outcome, and the sequence of the last
/// outcome written for an intent with a step on each target. One definition,
/// shared with `plan` ([`crate::plan_tool`]), so a plan's suggested key and
/// the commit's re-check agree. A call builds it at most once, however many
/// steps and targets it has, where a scan per step cost the journal's length
/// each time and cloned every open intent.
pub(crate) struct JournalIndex<'a> {
    unknown: HashSet<&'a str>,
    settled: HashMap<&'a str, u64>,
}

impl<'a> JournalIndex<'a> {
    pub(crate) fn of(journal: &'a Journal) -> Self {
        // An intent is open until an outcome is written for it, so the open
        // ones come from the entries themselves: no copy of any intent.
        let mut settled: HashMap<&'a str, u64> = HashMap::new();
        let mut steps_of: BTreeMap<u64, &'a [Step]> = BTreeMap::new();
        let mut done: HashSet<u64> = HashSet::new();
        for e in journal.entries() {
            match &e.body {
                Body::Intent(i) => {
                    steps_of.insert(e.seq, &i.steps);
                }
                Body::Outcome { intent, .. } => {
                    for s in steps_of.get(intent).copied().unwrap_or_default() {
                        settled.insert(s.target.as_str(), e.seq);
                    }
                    done.insert(*intent);
                }
                _ => {}
            }
        }
        let unknown: HashSet<&'a str> = steps_of
            .iter()
            .filter(|(seq, _)| !done.contains(seq))
            .flat_map(|(_, steps)| steps.iter().map(|s| s.target.as_str()))
            .collect();
        JournalIndex { unknown, settled }
    }

    /// Whether the journal has an intent of unknown outcome with a step on
    /// `target`.
    pub(crate) fn outcome_unknown(&self, target: &str) -> bool {
        self.unknown.contains(target)
    }

    /// The sequence of the last outcome written for an intent with a step on
    /// `target` (0 if none).
    pub(crate) fn last_settled(&self, target: &str) -> u64 {
        self.settled.get(target).copied().unwrap_or(0)
    }
}

// ---------------------------------------------------------------------------
// Arguments
// ---------------------------------------------------------------------------

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct InvokeArgs {
    plan_id: Option<String>,
    ops: Option<Vec<Value>>,
    idempotency_key: String,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct RawOp {
    op: String,
    target: String,
    #[serde(default)]
    args: Map<String, Value>,
    if_version: Option<String>,
}

/// The fingerprint of a direct call (design 9.5): a hash over the canonical
/// operation and the version it carried. The same operation with another
/// `if_version` is another request.
#[must_use]
pub fn direct_fingerprint(op: &OpRequest) -> Digest32 {
    let canonical = json!({
        "op": op.op,
        "target": op.target,
        "args": Value::Object(op.args.clone()),
        "if_version": op.if_version,
    });
    let mut h = Sha256::new();
    h.update(DIRECT_TAG.as_bytes());
    h.update([0]);
    // serde_json's map is ordered by key, so this encoding is canonical.
    h.update(serde_json::to_vec(&canonical).unwrap_or_default());
    Digest32(h.finalize().into())
}

/// The refusal for a plan or operation whose lane is not the safe one: the
/// code and the name of the tool that takes it.
#[must_use]
pub fn lane_refusal(lane: Lane) -> Option<(&'static str, &'static str)> {
    (lane != Lane::Safe).then(|| ("wrong_tool", lane.tool()))
}

// ---------------------------------------------------------------------------
// The reply
// ---------------------------------------------------------------------------

/// What `invoke_safe` answers: the first line, the receipt, whether the call
/// is a tool error.
#[derive(Debug, Clone, PartialEq)]
pub struct Reply {
    /// The first line of the text: what happened, in a sentence.
    pub line: String,
    /// The receipt (`mws` and `saw`), when one could be built.
    pub receipt: Option<Value>,
    /// `isError`: true exactly for a refusal before any effect.
    pub is_error: bool,
}

/// What a refusal's receipt is about.
struct Shape {
    object: ObjectRef,
    items: Vec<Item>,
    guarantee: receipt::Guarantee,
}

fn rguarantee(g: journal::Guarantee) -> receipt::Guarantee {
    match g {
        journal::Guarantee::AllOrNothing => receipt::Guarantee::AllOrNothing,
        journal::Guarantee::Compensated => receipt::Guarantee::Compensated,
        journal::Guarantee::OrderedStop => receipt::Guarantee::OrderedStop,
    }
}

fn receipt_code(code: &str) -> Option<receipt::Code> {
    use receipt::Code;
    [
        Code::WrongTool,
        Code::VersionRequired,
        Code::IdempotencyKeyReused,
        Code::ReplanAfterClear,
        Code::IrreversibleNotLast,
        Code::InProgress,
    ]
    .into_iter()
    .find(|c| c.as_str() == code)
}

fn rlatch(tripped: bool) -> RLatch {
    if tripped {
        RLatch::Tripped
    } else {
        RLatch::Clear
    }
}

impl Shape {
    fn bare(kind: &str, id: &str, scope: &str) -> Shape {
        Shape {
            object: ObjectRef {
                kind: kind.to_owned(),
                id: id.to_owned(),
                scope: scope.to_owned(),
            },
            items: Vec::new(),
            guarantee: receipt::Guarantee::AllOrNothing,
        }
    }

    /// A plan's shape: every step not applied.
    fn of_plan(id: &str, steps: &[PlannedStep], g: journal::Guarantee) -> Shape {
        let mut s = Shape::bare("plan", id, "unit");
        s.guarantee = rguarantee(g);
        s.items = steps
            .iter()
            .enumerate()
            .map(|(index, st)| Item {
                index,
                step: st.kind.map_or("unknown", OpKind::name).to_owned(),
                id: None,
                version: None,
                outcome: ItemOutcome::NotApplied,
            })
            .collect();
        s
    }

    /// The shape of a direct call's one operation, naming only what the
    /// planner's own checks accept.
    fn of_op(op: &OpRequest) -> Shape {
        let kind = OpKind::parse(&op.op);
        let target = Target::new(&op.target).ok();
        let mut s = Shape::bare(
            kind.map_or("operation", object_word),
            target.as_ref().map_or("none", Target::as_str),
            "unit",
        );
        s.items.push(Item {
            index: 0,
            step: kind.map_or("unknown", OpKind::name).to_owned(),
            id: None,
            version: None,
            outcome: ItemOutcome::NotApplied,
        });
        s
    }
}

fn object_word(k: OpKind) -> &'static str {
    match k {
        OpKind::NoteAdd => "note",
        OpKind::TimemarkAdd => "timemark",
        OpKind::HoldAcquire | OpKind::HoldRelease => "hold",
        OpKind::OperatorRequest
        | OpKind::CaptureStart
        | OpKind::CaptureStop
        | OpKind::JobCancel => "job",
    }
}

/// The reply for an intent whose steps all came to nothing (a step refused,
/// or the started marker could not be journaled). Nothing was changed. When
/// the `not_applied` outcome reached the journal the key is free; when it did
/// not (the journal is poisoned) the intent is still open, so the key is in
/// flight until the journal is opened again (#519).
fn settled_refusal(
    object: ObjectRef,
    items: Vec<Item>,
    guarantee: receipt::Guarantee,
    code: Option<receipt::Code>,
    sealed: bool,
    tripped: bool,
) -> Reply {
    let code_word = code.map_or("not_applied", receipt::Code::as_str);
    let fix = if sealed {
        "a step could not run; nothing was changed"
    } else {
        "a step could not run and nothing was changed, but the journal could not record that: \
         the key is NOT free, it stays in flight until the journal is opened again"
    };
    let mut r = refused(
        Shape {
            object,
            items,
            guarantee,
        },
        tripped,
        code_word,
        fix,
        false,
    );
    r.line = if sealed {
        format!("Nothing was changed: the call was refused before any step ran ({code_word}).")
    } else {
        format!(
            "Nothing was changed: the call was refused before any step ran ({code_word}). \
             The journal could not record the outcome, so the key is NOT free: it is in \
             flight until the journal is opened again."
        )
    };
    if !sealed {
        // A retry is not a fresh attempt: the key is bound to an open intent.
        if let Some(m) = r
            .receipt
            .as_mut()
            .and_then(|v| v.get_mut("mws"))
            .and_then(Value::as_object_mut)
        {
            m.insert("repeat".into(), json!("read_first"));
        }
    }
    r
}

/// A refusal before any effect: nothing changed, the key stays free.
fn refused(shape: Shape, tripped: bool, code: &str, fix: &str, conflict: bool) -> Reply {
    let line =
        format!("Nothing was changed: the call was refused before any step ran ({code}). {fix}");
    let input = ReceiptInput {
        operation: Operation::InvokeSafe,
        situation: Situation::Refused {
            conflict,
            code: receipt_code(code),
        },
        object: shape.object,
        changed: Vec::new(),
        items: shape.items,
        guarantee: shape.guarantee,
        lane: receipt::Lane::Safe,
        values: Vec::new(),
        proof: Vec::new(),
        journal: None,
        latch: rlatch(tripped),
        touched_instrument: false,
    };
    match Receipt::new(input) {
        Ok(r) => {
            let mut v = r.to_json();
            if let Some(m) = v.get_mut("mws").and_then(Value::as_object_mut) {
                m.insert("code".into(), json!(code));
            }
            Reply {
                line,
                receipt: Some(v),
                is_error: true,
            }
        }
        Err(_) => Reply {
            line,
            receipt: None,
            is_error: true,
        },
    }
}

fn refusal_parts(r: &PlanRefusal) -> (&'static str, &'static str) {
    match r {
        PlanRefusal::List { code, fix } => (code, fix),
        PlanRefusal::Steps(steps) => steps
            .iter()
            .find_map(|s| match s.verdict {
                StepVerdict::Refused { code, fix } => Some((code, fix)),
                _ => None,
            })
            .unwrap_or(("invalid_arguments", "check the operation")),
        PlanRefusal::Guarantee { .. } => (
            "guarantee_unavailable",
            "the S.A.W. cannot meet the guarantee asked for",
        ),
    }
}

fn is_plan_id(s: &str) -> bool {
    s.strip_prefix("pl-")
        .is_some_and(|n| !n.is_empty() && n.len() <= 18 && n.bytes().all(|b| b.is_ascii_digit()))
}

/// The receipt's `journal.sha256` for entry `seq`: the journal's own chain
/// hash of it ([`Journal::entry_hash`]), the one the line starts with on disk.
fn entry_sha(journal: &Journal, seq: u64) -> String {
    journal
        .entry_hash(seq)
        .map_or_else(String::new, |h| hex(&h))
}

// ---------------------------------------------------------------------------
// The lane
// ---------------------------------------------------------------------------

/// One call: who made it, what the S.A.W. says, the monotonic clock and the
/// host's clock.
pub struct Call<'a> {
    /// The principal, from the daemon's own map.
    pub who: &'a str,
    /// What the S.A.W. says now.
    pub facts: &'a dyn UnitFacts,
    /// Monotonic milliseconds, for plan expiry (the planner's clock).
    pub now_ms: u64,
    /// The host's time, for journal entries.
    pub at: UtcNanos,
}

/// The safe lane's own state: the holds, the notes and the first receipts.
/// The plans ([`Planner`]) and the journal belong to the S.A.W., which hands
/// them to each call: `plan` and `invoke_safe` use the same ones.
pub struct SafeLane {
    holds: HoldStore,
    notes: NoteLog,
    /// The requests made to the person at the S.A.W. (`operator.request`).
    jobs: OperatorJobs,
    /// The captures (`capture.start`, `capture.stop`, `job.cancel`).
    captures: CaptureLane,
    /// The first receipt of each settled intent, by the intent's sequence,
    /// for a replay in the same run. After a restart a replay is rebuilt from
    /// the journal.
    first: HashMap<u64, ReceiptInput>,
}

impl Default for SafeLane {
    fn default() -> Self {
        Self::new()
    }
}

impl std::fmt::Debug for SafeLane {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("SafeLane")
            .field("holds", &self.holds.list().len())
            .field("notes", &self.notes.notes().len())
            .finish_non_exhaustive()
    }
}

/// How the effects of a plan came out.
struct Executed {
    situation: Situation,
    items: Vec<Item>,
    changed: Vec<String>,
    proof: Vec<Proof>,
    /// Whether the outcome reached the journal.
    sealed: bool,
    /// Text of the landed steps that the reply carries.
    notices: Vec<String>,
}

/// What a landed step left, to undo it.
pub(crate) enum Undo {
    None,
    ReleaseHold(String),
    RestoreHold(HoldInfo),
    RemoveNote(String),
    CancelJob(String),
    /// A capture this call started: ended as cancelled.
    CancelCapture(String),
}

pub(crate) struct Landed {
    pub(crate) id: Option<String>,
    pub(crate) pointer: Option<String>,
    pub(crate) undo: Undo,
    /// Host-written text the reply carries (the instruction for the person).
    pub(crate) notice: Option<String>,
}

/// What an operation that starts a job needs besides the lane's stores: the
/// job store and its handle allocator, the S.A.W.'s facts, and the host's
/// time. The lane's hooks into `operator` are one call per step.
struct Ops<'a> {
    jobs: &'a mut OperatorJobs,
    captures: &'a mut CaptureLane,
    ids: &'a mut JobIds,
    facts: &'a dyn UnitFacts,
    at: UtcNanos,
}

/// Whether a step can run now, looked at before its started marker is
/// journaled and without changing anything. A step that fails here has no
/// effect to record, so a refusal before any effect leaves the intent with
/// none and the outcome releases the key (design 9.5; #499: `not_applied`
/// needs no marker, drain or proof).
fn precheck(
    holds: &HoldStore,
    notes: &NoteLog,
    ops: &Ops<'_>,
    step: &PlannedStep,
    who: &Principal,
) -> Result<(), &'static str> {
    let target = step.target.as_ref().map_or("", Target::as_str);
    match step.kind {
        Some(OpKind::HoldAcquire) => match holds.on(target) {
            Some(h) if &h.principal == who => Ok(()),
            Some(_) => Err("held"),
            None if holds.list().len() >= MAX_HOLDS => Err("store_full"),
            None => Ok(()),
        },
        Some(OpKind::HoldRelease) => match holds.get(target) {
            None => Err("no_such_hold"),
            Some(h) if &h.principal != who => Err("not_permitted"),
            Some(_) => Ok(()),
        },
        Some(OpKind::NoteAdd) if notes.notes().len() >= MAX_NOTES => Err("store_full"),
        Some(OpKind::NoteAdd) => Ok(()),
        Some(OpKind::OperatorRequest) if ops.jobs.has_room() => Ok(()),
        Some(OpKind::OperatorRequest) => Err("store_full"),
        Some(OpKind::CaptureStart) if ops.captures.has_room() => Ok(()),
        Some(OpKind::CaptureStart) => Err("store_full"),
        Some(OpKind::CaptureStop | OpKind::JobCancel) => Ok(()),
        Some(OpKind::TimemarkAdd) | None => Err("not_in_this_phase"),
    }
}

/// The proof a landed step is journaled with. The S.A.W.'s own stores report
/// their new state, and no other instrument shows a hold or a note, so the
/// verdict is `verified_self_reported` with the S.A.W. as its source, read at
/// once (age 0). A hold or a note has no decimal value to put in `from` or
/// `to`.
fn unit_proof() -> Effect {
    Effect::Proof {
        verdict: Verdict::VerifiedSelfReported,
        source: Target::new("unit").ok(),
        age_ms: 0,
        from: None,
        to: None,
    }
}

/// The effect of a kind that lives in the unit's own memory (a hold or a
/// note), or `None` for any other kind. `run_step` and the engine path's
/// domain (`crate::engine`) both run it, so the two cannot drift.
pub(crate) fn run_unit_step(
    holds: &mut HoldStore,
    notes: &mut NoteLog,
    kind: Option<OpKind>,
    target: &str,
    args: &Map<String, Value>,
    who: &Principal,
    tripped: bool,
) -> Option<Result<Landed, &'static str>> {
    Some(match kind {
        Some(OpKind::HoldAcquire) => match holds.on(target) {
            Some(h) if &h.principal == who => Ok(Landed {
                id: Some(h.id.clone()),
                pointer: None,
                undo: Undo::None,
                notice: None,
            }),
            Some(_) => Err("held"),
            None => match holds.acquire(target, who) {
                None => Err("store_full"),
                Some(h) => Ok(Landed {
                    pointer: Some(format!("/holds/{}", h.id)),
                    undo: Undo::ReleaseHold(h.id.clone()),
                    notice: None,
                    id: Some(h.id),
                }),
            },
        },
        Some(OpKind::HoldRelease) => match holds.get(target) {
            None => Err("no_such_hold"),
            Some(h) if &h.principal != who => Err("not_permitted"),
            Some(_) => match holds.release(target) {
                None => Err("no_such_hold"),
                Some(h) => Ok(Landed {
                    id: Some(h.id.clone()),
                    pointer: Some(format!("/holds/{}", h.id)),
                    undo: Undo::RestoreHold(h),
                    notice: None,
                }),
            },
        },
        Some(OpKind::NoteAdd) => {
            let text = args.get("text").and_then(Value::as_str).unwrap_or("");
            match notes.add(who, text, tripped) {
                None => Err("store_full"),
                Some(id) => Ok(Landed {
                    pointer: Some(format!("/notes/{id}")),
                    undo: Undo::RemoveNote(id.clone()),
                    notice: None,
                    id: Some(id),
                }),
            }
        }
        _ => return None,
    })
}

fn run_step(
    holds: &mut HoldStore,
    notes: &mut NoteLog,
    ops: &mut Ops<'_>,
    step: &PlannedStep,
    who: &Principal,
    tripped: bool,
) -> Result<Landed, &'static str> {
    let target = step.target.as_ref().map_or("", Target::as_str);
    match step.kind {
        Some(OpKind::HoldAcquire | OpKind::HoldRelease | OpKind::NoteAdd) => {
            run_unit_step(holds, notes, step.kind, target, &step.args, who, tripped)
                .unwrap_or(Err("not_in_this_phase"))
        }
        Some(OpKind::OperatorRequest) => {
            let req = operator::parse_args(&step.args).map_err(|_| "invalid_arguments")?;
            let node = ops.facts.node(target).ok_or("no_such_node")?;
            let seen = ops.facts.seen(&req.source);
            let job = ops
                .jobs
                .start(
                    ops.ids,
                    who,
                    tripped,
                    target,
                    &req,
                    &node,
                    seen.as_ref(),
                    ops.at,
                )
                .ok_or("store_full")?;
            let instrument = job.source.split('/').next().unwrap_or("");
            let text = format!("{}{}", job.text(), operator::jack_note(&node, instrument));
            let id = job.id.clone();
            Ok(Landed {
                pointer: Some(format!("/jobs/{id}")),
                undo: Undo::CancelJob(id.clone()),
                notice: Some(text),
                id: Some(id),
            })
        }
        Some(OpKind::CaptureStart) => {
            let spec = ops
                .facts
                .capture_spec(target, &step.args)
                .map_err(|r| r.code)?;
            let n = ops.ids.allocate();
            ops.captures
                .start(n, who.as_str(), spec, ops.at.as_unix_nanos())
                .map_err(|e| match e {
                    capture::StartError::AlreadyCapturing { .. } => "already_capturing",
                    capture::StartError::TooManyJobs | capture::StartError::NumberInUse => {
                        "store_full"
                    }
                })?;
            let id = JobIds::handle(n);
            Ok(Landed {
                pointer: Some(format!("/jobs/{id}")),
                undo: Undo::CancelCapture(id.clone()),
                notice: None,
                id: Some(id),
            })
        }
        Some(kind @ (OpKind::CaptureStop | OpKind::JobCancel)) => {
            let how = if kind == OpKind::CaptureStop {
                capture::Ended::Stopped
            } else {
                capture::Ended::Cancelled
            };
            match ops
                .captures
                .act(target, who.as_str(), how, ops.at.as_unix_nanos())
            {
                // A job that ended since the plan is a no-op, not a failure.
                Ok(()) | Err(capture::ActError::NotRunning) => Ok(Landed {
                    pointer: Some(format!("/jobs/{target}")),
                    undo: Undo::None,
                    notice: None,
                    id: Some(target.to_owned()),
                }),
                Err(capture::ActError::Unknown | capture::ActError::NotYours) => Err("no_such_job"),
            }
        }
        Some(OpKind::TimemarkAdd) | None => Err("not_in_this_phase"),
    }
}

fn apply_undo(
    holds: &mut HoldStore,
    notes: &mut NoteLog,
    jobs: &mut OperatorJobs,
    captures: &mut CaptureLane,
    at: UtcNanos,
    undo: Undo,
) {
    match undo {
        Undo::None => {}
        Undo::ReleaseHold(id) => {
            holds.release(&id);
        }
        Undo::RestoreHold(h) => holds.restore(h),
        Undo::RemoveNote(id) => notes.remove(&id),
        Undo::CancelJob(id) => jobs.cancel(&id),
        Undo::CancelCapture(id) => captures.cancel(&id, at.as_unix_nanos()),
    }
}

/// Runs the steps of `record` after its intent is journaled, undoes per the
/// guarantee when one fails, and journals the outcome.
#[allow(clippy::too_many_arguments)]
fn execute(
    journal: &mut Journal,
    holds: &mut HoldStore,
    notes: &mut NoteLog,
    ops: &mut Ops<'_>,
    record: &PlanRecord,
    who: &Principal,
    tripped: bool,
    token: IntentToken,
    at: UtcNanos,
) -> (Executed, u64) {
    let seq = token.seq();
    let n = record.steps.len();
    let mut landed: Vec<(usize, Landed)> = Vec::new();
    // The step that failed, if one did, and the first step never run.
    let mut failing: Option<usize> = None;
    let mut first_unrun = n;
    let mut code: &'static str = "";
    for (i, step) in record.steps.iter().enumerate() {
        // Each step is journaled the real way (#499): the started marker
        // before the effect, then the effect, then its proof. A step that
        // cannot run is refused first, with nothing journaled for it.
        if let Err(c) = precheck(holds, notes, ops, step, who) {
            code = c;
            failing = Some(i);
            first_unrun = i + 1;
            break;
        }
        if journal
            .record_effect(&token, i as u32, Effect::WriteStarted, at)
            .is_err()
        {
            // The marker did not reach the journal: the effect must not start.
            code = "journal_unavailable";
            failing = Some(i);
            first_unrun = i + 1;
            break;
        }
        match run_step(holds, notes, ops, step, who, tripped) {
            Ok(l) => {
                let wrote = journal.record_effect(&token, i as u32, unit_proof(), at);
                landed.push((i, l));
                if wrote.is_err() {
                    code = "journal_unavailable";
                    first_unrun = i + 1;
                    break;
                }
            }
            Err(c) => {
                code = c;
                failing = Some(i);
                first_unrun = i + 1;
                break;
            }
        }
    }
    let failed = !code.is_empty();
    let undoes = record.guarantee != journal::Guarantee::OrderedStop;
    let step_name = |i: usize| {
        record.steps[i]
            .kind
            .map_or("unknown", OpKind::name)
            .to_owned()
    };
    let mut items: Vec<Item> = (0..n)
        .map(|i| Item {
            index: i,
            step: step_name(i),
            id: None,
            version: None,
            outcome: if i >= first_unrun {
                ItemOutcome::NotAttempted
            } else {
                ItemOutcome::NotApplied
            },
        })
        .collect();
    let mut changed = Vec::new();
    let mut proof = Vec::new();
    let mut notices = Vec::new();
    let mut undone = false;
    if failed && undoes {
        for (i, l) in landed.drain(..).rev() {
            items[i].id = l.id.clone();
            items[i].outcome = ItemOutcome::RolledBack;
            apply_undo(holds, notes, ops.jobs, ops.captures, ops.at, l.undo);
            // A put-back that cannot be journaled is still done in memory.
            let _ = journal.record_effect(&token, i as u32, Effect::Undone, at);
            undone = true;
        }
    } else {
        for (i, l) in &landed {
            items[*i].id = l.id.clone();
            items[*i].outcome = ItemOutcome::Applied;
            if let Some(p) = &l.pointer {
                changed.push(p.clone());
            }
            if let Some(t) = &l.notice {
                notices.push(t.clone());
            }
            proof.push(Proof {
                step: *i,
                verdict: ProofVerdict::VerifiedSelfReported,
                source: "unit".to_owned(),
                age_ms: Some(0),
            });
        }
    }
    let (situation, outcome, ocode) = if !failed {
        (Situation::Applied, JOutcome::Applied, None)
    } else if undone {
        (
            Situation::RolledBack,
            JOutcome::NotApplied,
            Some("rolled_back"),
        )
    } else if landed.is_empty() {
        (
            Situation::Refused {
                conflict: false,
                code: receipt_code(code),
            },
            JOutcome::NotApplied,
            Some(code),
        )
    } else if failing.is_some() || first_unrun < n {
        // Ordered stop: what landed stays and the list stopped, at a failing
        // step or because a landed step's proof could not be journaled with
        // steps left. When the failing step is the last one the receipt marks
        // it not attempted (below), so it still says the list stopped (#519).
        (Situation::Partial, JOutcome::Partial, Some(code))
    } else {
        // The last landed step's proof could not be journaled: the journal
        // cannot say it landed, so that step is the unknown one.
        if let Some((i, _)) = landed.last() {
            items[*i].outcome = ItemOutcome::Unknown;
        }
        (Situation::Unknown, JOutcome::Unknown, Some(code))
    };
    // The failed step is `not_applied`, unless it is the last one and the
    // receipt needs a step not attempted to say the list stopped.
    if matches!(situation, Situation::Partial) {
        if let Some(f) = failing {
            if !items
                .iter()
                .any(|it| it.outcome == ItemOutcome::NotAttempted)
            {
                items[f].outcome = ItemOutcome::NotAttempted;
            }
        }
    }
    let jcode = ocode.and_then(|c| journal::Code::new(c).ok());
    let sealed = journal.record_outcome(token, outcome, jcode, at).is_ok();
    let mut ex = Executed {
        situation,
        items,
        changed,
        proof,
        sealed,
        notices,
    };
    // Applied or partial, but the journal does not say so: it is not a clean
    // outcome the journal can back, so it is reported as unknown.
    if !sealed && matches!(ex.situation, Situation::Applied | Situation::Partial) {
        for it in &mut ex.items {
            if it.outcome == ItemOutcome::Applied {
                it.outcome = ItemOutcome::Unknown;
            }
        }
        ex.situation = Situation::Unknown;
    }
    (ex, seq)
}

impl SafeLane {
    /// A lane with no holds and no notes.
    #[must_use]
    pub fn new() -> Self {
        SafeLane {
            holds: HoldStore::default(),
            notes: NoteLog::default(),
            jobs: OperatorJobs::default(),
            captures: CaptureLane::default(),
            first: HashMap::new(),
        }
    }

    /// The holds.
    #[must_use]
    pub fn holds(&self) -> &HoldStore {
        &self.holds
    }

    /// The unit log.
    #[must_use]
    pub fn notes(&self) -> &NoteLog {
        &self.notes
    }

    /// The requests made to the person at the S.A.W.
    #[must_use]
    pub fn jobs(&self) -> &OperatorJobs {
        &self.jobs
    }

    /// The request jobs, to change them (tests).
    #[cfg(test)]
    pub(crate) fn jobs_mut(&mut self) -> &mut OperatorJobs {
        &mut self.jobs
    }

    /// The captures.
    #[must_use]
    pub fn captures(&self) -> &CaptureLane {
        &self.captures
    }

    /// Looks at every waiting request's source and judges the readings that
    /// arrived; each request that ends is written to the unit log as a
    /// host-written note. Called after each host tick.
    pub fn observe_jobs(
        &mut self,
        host: &crate::host::Host,
        handles: &mut dyn crate::handles::HandleBackend,
    ) {
        // Each running capture takes the readings that arrived and judges its
        // conditions; a stop condition ends the job, a mark condition adds a
        // mark. Both are kept in the job.
        let _ = self.captures.pump(host);
        // A capture that has ended gets its `rd-N`, owned by its principal.
        let _ = self.captures.mint_ended(host, handles);
        let finished = self.jobs.observe(host);
        // A request that ended on a reading keeps that reading as an `rd-N`
        // of its asker's (#550); the note says so.
        let minted = self.jobs.mint_ended(host, handles);
        for done in finished {
            // A full log drops the note; the job's own state still says how
            // it ended.
            let mut note = done.note;
            if let Some((_, n)) = minted.iter().find(|(id, _)| *id == done.id) {
                note.push_str(&format!(" The reading is kept as rd-{n}."));
            }
            let _ = self.notes.add(&done.principal, &note, done.tripped);
        }
    }

    /// Runs one `invoke_safe` call against the S.A.W.'s planner and journal
    /// (`None`: the daemon has none open, so nothing is changed).
    pub fn invoke(
        &mut self,
        planner: &mut Planner,
        journal: Option<&mut Journal>,
        ids: &mut JobIds,
        call: &Call<'_>,
        arguments: Value,
    ) -> Reply {
        let latch = call.facts.latch_state();
        let tripped = latch != JLatch::Clear;
        let bare = |code: &str, fix: &str| {
            refused(
                Shape::bare("none", "none", "unit"),
                tripped,
                code,
                fix,
                false,
            )
        };
        let Ok(who) = Principal::new(call.who) else {
            return bare("not_permitted", "this connection has no principal");
        };
        // The raw array's length first: a list beyond the most `plan` takes
        // is refused before any of it is read as an operation (#489).
        if arguments
            .get("ops")
            .and_then(Value::as_array)
            .is_some_and(|ops| ops.len() > crate::plan::MAX_STEPS)
        {
            return bare("invalid_arguments", "ops: exactly one operation");
        }
        let Ok(args) = serde_json::from_value::<InvokeArgs>(arguments) else {
            return bare(
                "invalid_arguments",
                "arguments: idempotency_key, and exactly one of plan_id and ops",
            );
        };
        let Ok(key) = IdemKey::new(&args.idempotency_key) else {
            return bare(
                "invalid_arguments",
                "idempotency_key: 8 to 128 of A-Z, a-z, 0-9, '.', '_', ':' and '-'",
            );
        };
        enum Request {
            Plan(String),
            Direct(OpRequest),
        }
        let request = match (args.plan_id, args.ops) {
            (Some(id), None) => Request::Plan(id),
            (None, Some(ops)) => match ops.len() {
                1 => match serde_json::from_value::<RawOp>(
                    ops.into_iter().next().unwrap_or_default(),
                ) {
                    Ok(o) => Request::Direct(OpRequest {
                        op: o.op,
                        target: o.target,
                        args: o.args,
                        if_version: o.if_version,
                    }),
                    Err(_) => {
                        return bare(
                            "invalid_arguments",
                            "ops[0]: op, target, args and if_version, nothing else",
                        )
                    }
                },
                0 => {
                    return bare("invalid_arguments", "ops: exactly one operation");
                }
                _ => {
                    return bare(
                        "wrong_tool",
                        "a list of two or more operations goes through plan, then invoke_safe with its plan_id",
                    );
                }
            },
            _ => return bare("invalid_arguments", "send exactly one of plan_id and ops"),
        };
        let Some(journal) = journal.filter(|j| !j.is_poisoned()) else {
            return bare(
                "journal_unavailable",
                "the intent journal cannot be written, so the S.A.W. makes no change",
            );
        };

        // The key first, before the plan id.
        let plan_id: Option<String> = match &request {
            Request::Plan(id) => Some(id.clone()),
            Request::Direct(_) => None,
        };
        let direct = plan_id.is_none();
        let peeked = plan_id.as_deref().and_then(|id| {
            planner
                .peek(id, &who, call.now_ms)
                .map(|p| (p.digest, p.lane, p.steps.clone(), p.guarantee))
        });
        let fingerprint = match &request {
            Request::Direct(op) => Some(direct_fingerprint(op)),
            Request::Plan(_) => peeked.as_ref().map(|p| p.0),
        };
        let status = match fingerprint {
            Some(fp) => journal.key_status(&who, &key, &fp),
            // A plan id that is not live (void after a restart, used,
            // expired): the key's binding still answers first.
            None => match journal.key_binding(&who, &key) {
                Some(b) if !b.released => match b.outcome {
                    Some(outcome) => KeyStatus::Replay {
                        intent: b.intent,
                        outcome,
                    },
                    None => KeyStatus::InFlight { intent: b.intent },
                },
                _ => KeyStatus::Free,
            },
        };
        let shape_now = match &request {
            Request::Plan(id) => {
                Shape::bare("plan", if is_plan_id(id) { id } else { "none" }, "unit")
            }
            Request::Direct(op) => Shape::of_op(op),
        };
        match status {
            KeyStatus::Replay { intent, outcome } => {
                return self.replay(journal, intent, outcome, tripped);
            }
            KeyStatus::InFlight { intent } => return in_flight(journal, intent, tripped),
            KeyStatus::Reused { .. } => {
                return refused(
                    shape_now,
                    tripped,
                    "idempotency_key_reused",
                    "this key is bound to a different request; use a new key",
                    false,
                );
            }
            KeyStatus::Free => {}
        }

        // The lane and the kinds this build has an effect for, before the
        // plan is used up.
        if let Some((_, lane, steps, g)) = &peeked {
            let id = plan_id.as_deref().unwrap_or("none");
            if let Some((code, tool)) = lane_refusal(*lane) {
                return refused(
                    Shape::of_plan(id, steps, *g),
                    tripped,
                    code,
                    &format!("this plan goes through {tool}"),
                    false,
                );
            }
            if steps.iter().any(|s| s.kind == Some(OpKind::TimemarkAdd)) {
                return refused(
                    Shape::of_plan(id, steps, *g),
                    tripped,
                    "not_in_this_phase",
                    "timemark.add has no effect built yet; leave it out",
                    false,
                );
            }
        }

        // The record to commit.
        let (record, fingerprint) = match request {
            Request::Plan(id) => {
                let taken = match planner.take(&id, &who, call.now_ms) {
                    Ok(r) => r,
                    Err(e) => {
                        let fix = match e {
                            TakeError::Expired => "the plan's 600 s passed; plan again",
                            _ => "no such plan: it is unknown, used, void after a restart or not yours; plan again",
                        };
                        return refused(shape_now, tripped, e.code(), fix, false);
                    }
                };
                match revalidate(
                    planner,
                    journal,
                    &self.holds,
                    &self.captures,
                    &who,
                    &taken,
                    call,
                ) {
                    Ok(()) => {}
                    Err((code, fix)) => {
                        // The plan was taken above: it is used up (#519).
                        let fix = format!("{fix} (the plan is used up: make a new plan)");
                        return refused(
                            Shape::of_plan(&taken.id(), &taken.steps, taken.guarantee),
                            tripped,
                            code,
                            &fix,
                            code == "version_conflict",
                        );
                    }
                }
                let fp = taken.digest;
                (taken, fp)
            }
            Request::Direct(op) => {
                let fp = direct_fingerprint(&op);
                let planned = match plan_one(
                    planner,
                    journal,
                    &self.holds,
                    &self.captures,
                    &who,
                    &op,
                    call,
                ) {
                    Ok(r) => r,
                    Err((code, fix)) => {
                        return refused(
                            Shape::of_op(&op),
                            tripped,
                            code,
                            fix,
                            code == "version_conflict",
                        );
                    }
                };
                if let Some((code, tool)) = lane_refusal(planned.lane) {
                    return refused(
                        Shape::of_op(&op),
                        tripped,
                        code,
                        &format!("this operation goes through {tool}"),
                        false,
                    );
                }
                if planned
                    .steps
                    .iter()
                    .any(|s| s.kind == Some(OpKind::TimemarkAdd))
                {
                    return refused(
                        Shape::of_op(&op),
                        tripped,
                        "not_in_this_phase",
                        "timemark.add has no effect built yet",
                        false,
                    );
                }
                (planned, fp)
            }
        };

        // The intent, synced, before the first effect.
        let mut steps = Vec::with_capacity(record.steps.len());
        for s in &record.steps {
            let (Some(kind), Some(target)) = (s.kind, s.target.clone()) else {
                return refused(
                    Shape::of_plan(&record.id(), &record.steps, record.guarantee),
                    tripped,
                    "invalid_arguments",
                    "a step is not well formed",
                    false,
                );
            };
            let Ok(op) = journal::OpKind::new(kind.name()) else {
                return refused(
                    Shape::of_plan(&record.id(), &record.steps, record.guarantee),
                    tripped,
                    "invalid_arguments",
                    "a step is not well formed",
                    false,
                );
            };
            steps.push(Step { op, target });
        }
        let SafeLane {
            holds,
            notes,
            jobs,
            captures,
            first,
        } = self;
        let mut ops = Ops {
            jobs,
            captures,
            ids,
            facts: call.facts,
            at: call.at,
        };
        let token = match journal.record_intent(
            Intent {
                key,
                principal: who.clone(),
                plan_digest: fingerprint,
                guarantee: record.guarantee,
                steps,
                latch,
            },
            call.at,
        ) {
            Ok(t) => t,
            Err(e) => {
                let (code, fix) = match e {
                    JournalError::KeyReused => (
                        "idempotency_key_reused",
                        "this key is bound to a different request; use a new key",
                    ),
                    _ => (
                        "journal_unavailable",
                        "the intent journal cannot be written, so the S.A.W. makes no change",
                    ),
                };
                return refused(
                    Shape::of_plan(&record.id(), &record.steps, record.guarantee),
                    tripped,
                    code,
                    fix,
                    false,
                );
            }
        };
        // The receipt names the intent entry, with the journal's own chain
        // hash of it (#500).
        let jref = receipt::Journal {
            entry: token.handle(),
            sha256: entry_sha(journal, token.seq()),
        };

        let (ex, seq) = execute(
            journal, holds, notes, &mut ops, &record, &who, tripped, token, call.at,
        );
        let notices = ex.notices.clone();

        let object = if direct {
            let id = ex
                .items
                .first()
                .and_then(|i| i.id.clone())
                .or_else(|| {
                    record
                        .steps
                        .first()
                        .and_then(|s| s.target.as_ref())
                        .map(|t| t.as_str().to_owned())
                })
                .unwrap_or_else(|| "none".to_owned());
            ObjectRef {
                kind: record
                    .steps
                    .first()
                    .and_then(|s| s.kind)
                    .map_or("operation", object_word)
                    .to_owned(),
                id,
                scope: "unit".to_owned(),
            }
        } else {
            ObjectRef {
                kind: "plan".to_owned(),
                id: record.id(),
                scope: "unit".to_owned(),
            }
        };
        let touched = matches!(ex.situation, Situation::Refused { .. });
        let input = ReceiptInput {
            operation: Operation::InvokeSafe,
            situation: ex.situation,
            object,
            changed: ex.changed,
            items: ex.items,
            guarantee: rguarantee(record.guarantee),
            lane: receipt::Lane::Safe,
            values: Vec::new(),
            proof: ex.proof,
            journal: (!touched).then_some(jref),
            latch: rlatch(tripped),
            touched_instrument: false,
        };
        if ex.sealed
            && matches!(
                input.situation,
                Situation::Applied | Situation::Partial | Situation::RolledBack
            )
        {
            first.insert(seq, input.clone());
        }
        match input.situation {
            Situation::Refused { code, .. } => settled_refusal(
                input.object,
                input.items,
                input.guarantee,
                code,
                ex.sealed,
                tripped,
            ),
            _ => {
                let mut r = build(input);
                // What the person is to be asked, written by the host. The
                // agent carries it to the S.A.W. in chat.
                for t in &notices {
                    r.line.push_str(" Ask the person at the S.A.W.: ");
                    r.line.push_str(t);
                }
                r
            }
        }
    }

    /// The first receipt again, `replayed: true`, with no new effect.
    fn replay(&self, journal: &Journal, intent: u64, outcome: u64, tripped: bool) -> Reply {
        let at = journal
            .get(outcome)
            .map_or_else(String::new, |e| e.at.to_rfc3339());
        let original = self
            .first
            .get(&intent)
            .cloned()
            .or_else(|| reconstruct(journal, intent, outcome, tripped));
        let Some(original) = original else {
            return in_flight(journal, intent, tripped);
        };
        let mut input = original.clone();
        input.situation = Situation::Replay {
            original_at: at.clone(),
            original: Box::new(original.situation.clone()),
        };
        let r = build(input);
        if r.receipt.is_some() {
            return r;
        }
        // The rebuilt receipt did not fit the table: say what the journal
        // knows, as unknown.
        match reconstruct_unknown(journal, intent, tripped) {
            Some(mut u) => {
                u.situation = Situation::Replay {
                    original_at: at,
                    original: Box::new(Situation::Unknown),
                };
                build(u)
            }
            None => r,
        }
    }
}

/// Plans one operation through the S.A.W.'s planner and takes the record at
/// once.
fn plan_one(
    planner: &mut Planner,
    journal: &Journal,
    holds: &HoldStore,
    captures: &CaptureLane,
    who: &Principal,
    op: &OpRequest,
    call: &Call<'_>,
) -> Result<PlanRecord, (&'static str, &'static str)> {
    let view = View::new(call.facts, holds, captures, journal);
    let r = planner
        .plan_transient(who, std::slice::from_ref(op), None, &view, call.now_ms)
        .map_err(|r| refusal_parts(&r))?;
    planner
        .take(&r.id(), who, call.now_ms)
        .map_err(|e| (e.code(), "plan again"))
}

/// Every step of a taken plan, checked again against the S.A.W. through the
/// planner's own validation: the plan is rebuilt from its steps and must come
/// out with the same digest, so each version and fact it relied on (and each
/// step's would-apply or no-op) still holds.
fn revalidate(
    planner: &mut Planner,
    journal: &Journal,
    holds: &HoldStore,
    captures: &CaptureLane,
    who: &Principal,
    record: &PlanRecord,
    call: &Call<'_>,
) -> Result<(), (&'static str, &'static str)> {
    let ops: Vec<OpRequest> = record
        .steps
        .iter()
        .map(|s| OpRequest {
            op: s.kind.map_or(String::new(), |k| k.name().to_owned()),
            target: s
                .target
                .as_ref()
                .map_or(String::new(), |t| t.as_str().to_owned()),
            args: s.args.clone(),
            if_version: s.if_version.clone(),
        })
        .collect();
    let view = View::new(call.facts, holds, captures, journal);
    let again = planner
        .plan_transient(who, &ops, Some(record.guarantee), &view, call.now_ms)
        .map_err(|r| refusal_parts(&r))?;
    let _ = planner.take(&again.id(), who, call.now_ms);
    if again.digest == record.digest {
        Ok(())
    } else {
        Err((
            "version_conflict",
            "what the plan relied on has changed: read the targets again",
        ))
    }
}

/// An intent with no outcome: `unknown`, `in_progress`, same key.
fn in_flight(journal: &Journal, intent: u64, tripped: bool) -> Reply {
    let Some(input) = in_flight_input(journal, intent, tripped) else {
        return refused(
            Shape::bare("none", "none", "unit"),
            tripped,
            "journal_unavailable",
            "the intent journal has no such intent",
            false,
        );
    };
    let mut r = build(input);
    if let Some(m) = r
        .receipt
        .as_mut()
        .and_then(|v| v.get_mut("mws"))
        .and_then(Value::as_object_mut)
    {
        m.insert("code".into(), json!("in_progress"));
    }
    r
}

fn build(input: ReceiptInput) -> Reply {
    match Receipt::new(input) {
        Ok(r) => Reply {
            line: r.first_line(),
            is_error: r.is_error(),
            receipt: Some(r.to_json()),
        },
        Err(_) => Reply {
            line: "The call ran, but its receipt could not be built; read the journal for what happened."
                .to_owned(),
            receipt: None,
            is_error: false,
        },
    }
}

fn intent_of(journal: &Journal, intent: u64) -> Option<(&Intent, &journal::Entry)> {
    let e = journal.get(intent)?;
    match &e.body {
        Body::Intent(i) => Some((i, e)),
        _ => None,
    }
}

fn kind_items(i: &Intent, outcome: ItemOutcome) -> Vec<Item> {
    i.steps
        .iter()
        .enumerate()
        .map(|(index, s)| Item {
            index,
            step: s.op.as_str().to_owned(),
            id: None,
            version: None,
            outcome,
        })
        .collect()
}

fn base_input(
    journal: &Journal,
    i: &Intent,
    e: &journal::Entry,
    situation: Situation,
    items: Vec<Item>,
    tripped: bool,
) -> ReceiptInput {
    ReceiptInput {
        operation: Operation::InvokeSafe,
        situation,
        object: ObjectRef {
            kind: "intent".to_owned(),
            id: e.handle(),
            scope: "unit".to_owned(),
        },
        changed: Vec::new(),
        items,
        guarantee: rguarantee(i.guarantee),
        lane: receipt::Lane::Safe,
        values: Vec::new(),
        proof: Vec::new(),
        journal: Some(receipt::Journal {
            entry: e.handle(),
            sha256: entry_sha(journal, e.seq),
        }),
        latch: rlatch(tripped),
        touched_instrument: false,
    }
}

fn in_flight_input(journal: &Journal, intent: u64, tripped: bool) -> Option<ReceiptInput> {
    let (i, e) = intent_of(journal, intent)?;
    Some(base_input(
        journal,
        i,
        e,
        Situation::InProgress,
        kind_items(i, ItemOutcome::Unknown),
        tripped,
    ))
}

fn reconstruct_unknown(journal: &Journal, intent: u64, tripped: bool) -> Option<ReceiptInput> {
    let (i, e) = intent_of(journal, intent)?;
    Some(base_input(
        journal,
        i,
        e,
        Situation::Unknown,
        kind_items(i, ItemOutcome::Unknown),
        tripped,
    ))
}

/// Rebuilds a settled intent's receipt from the journal alone (after a
/// restart the ids a step made, such as `hd-4`, are not in it).
fn reconstruct(
    journal: &Journal,
    intent: u64,
    outcome: u64,
    tripped: bool,
) -> Option<ReceiptInput> {
    let (i, e) = intent_of(journal, intent)?;
    let Body::Outcome {
        outcome: word,
        code,
        ..
    } = &journal.get(outcome)?.body
    else {
        return None;
    };
    let mut landed = vec![false; i.steps.len()];
    let mut undone = vec![false; i.steps.len()];
    for x in journal.entries() {
        if let Body::Effect {
            intent: n,
            step,
            effect,
        } = &x.body
        {
            if *n != intent {
                continue;
            }
            let s = *step as usize;
            match effect {
                Effect::Proof { .. } if s < landed.len() => landed[s] = true,
                Effect::Undone if s < undone.len() => undone[s] = true,
                _ => {}
            }
        }
    }
    let mut items = kind_items(i, ItemOutcome::NotAttempted);
    let situation = match word {
        JOutcome::Applied => {
            for it in &mut items {
                it.outcome = ItemOutcome::Applied;
            }
            Situation::Applied
        }
        JOutcome::NotApplied if code.as_ref().is_some_and(|c| c.as_str() == "rolled_back") => {
            for (n, it) in items.iter_mut().enumerate() {
                if undone[n] {
                    it.outcome = ItemOutcome::RolledBack;
                }
            }
            Situation::RolledBack
        }
        JOutcome::Partial => {
            for (n, it) in items.iter_mut().enumerate() {
                if landed[n] {
                    it.outcome = ItemOutcome::Applied;
                }
            }
            Situation::Partial
        }
        _ => return reconstruct_unknown(journal, intent, tripped),
    };
    let proof = items
        .iter()
        .filter(|it| it.outcome == ItemOutcome::Applied)
        .map(|it| Proof {
            step: it.index,
            verdict: ProofVerdict::VerifiedSelfReported,
            source: "unit".to_owned(),
            age_ms: None,
        })
        .collect();
    let mut input = base_input(journal, i, e, situation, items, tripped);
    input.proof = proof;
    Some(input)
}

#[cfg(test)]
mod tests;
