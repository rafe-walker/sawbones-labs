//! The S.A.W.'s write path on [`mws_engine`] (switch stage 5, #538).
//!
//! `plan`, `invoke_safe` and `session_query {idempotency_key}` run here: the
//! plan table, the digest, the idempotency key, the commit, the put-back and
//! the receipt are the engine's, over its `FileJournal`.
//!
//! - [`SawDomain`]: the kinds, over the engine's `Domain` trait, judged by
//!   `check::check_step` and run by the [`Lane`] (holds, notes, requests to
//!   the person, captures), with the put-back from the lane's own undo data.
//! - [`SawHook`] and [`saw_view`]: the latch and the lane carried through the
//!   journaled intent's `meta`, and the receipt's `saw` section.
//! - [`SawPrincipals`]: the connection's user id, never a stated name.
//! - [`saw_config`]: the engine's limits pinned to the S.A.W.'s.
//! - [`SawEngine`]: the wiring, with the one-step shim for a direct
//!   `invoke_safe {ops}` call that checks the key before it plans.
//! - [`startup`]: the legacy-journal fence, the engine's journal at start and
//!   the settlement of intents a restart left open.
//!
//! The differences from the old write path that the oracle tests pin are
//! listed in `tests/oracle_engine.rs` (`EXPECTED_DIFFERENCES`).

pub mod check;
mod domain;
mod facts;
mod holds;
mod hook;
pub mod lane;
mod principal;
pub mod startup;

use std::collections::{BTreeMap, BTreeSet};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex, PoisonError};

use mws_engine::config::EngineConfig;
use mws_engine::domain::{Ctx, Problem};
use mws_engine::engine::{Engine, PlanRecord, PlanRefusal};
use mws_engine::file_journal::FileJournal;
use mws_engine::idempotency::RebuildError;
use mws_engine::journal::{
    AtomicBatch, AtomicResult, Intent as EngineIntent, Journal, JournalError, Mode,
    Outcome as EngineOutcome, Record, Seq,
};
use mws_engine::memory_journal::MemoryJournal;
use mws_engine::principal::Principal as EnginePrincipal;
use mws_engine::receipt::{
    Code, Guarantee as EngineGuarantee, Item, ItemOutcome, ObjectRef, Receipt, ReceiptInput,
    Situation,
};
use mws_engine::step::Step;
use mws_engine::version::Version;
use sawbones_policy::ops::OpKind;
use serde::Deserialize;
use serde_json::{json, Map, Value};
use sha2::{Digest as _, Sha256};

pub use check::{
    first_after, guarantee_word, random_start, HoldInfo, LatchStamp, OpRequest, PlanRefused,
    PlannedStep, StepVerdict, MAX_LAPSED_IDS, MAX_LIVE_PLANS, MAX_NOTE_BYTES,
    MAX_PLANS_PER_PRINCIPAL, MAX_PLANS_PER_RUN, MAX_STEPS, PLAN_TTL_MS, VOCAB_VERSION,
};
pub use domain::{kind_is_served, latch_subject, latch_word, op_request, SawDomain, SawFacts};
pub use facts::{LiveFacts, MemoryFacts, World};
pub use holds::{SawHolds, MAX_HOLDS};
pub use hook::{saw_view, SawHook, SAW_KEY};
pub use lane::{Lane, Note, NoteLog, MAX_NOTES};
pub use principal::{connection_id, SawPrincipals, SESSION};

use crate::journal::{Digest32, Guarantee, IdemKey, Principal as SawPrincipal};

#[cfg(test)]
mod regression_tests;
#[cfg(test)]
mod tests;

/// The engine's limits, pinned to the S.A.W.'s own constants: 64 steps, 600 s
/// plans, 32 live plans per principal and 256 in all, 1024 lapsed ids
/// remembered, keys to 128 bytes, and the commit tool `invoke_safe`.
///
/// The two hold limits are the S.A.W.'s own: its holds have no time to live
/// (`u64::MAX` ms) and a principal may hold [`MAX_HOLDS`], which is also the
/// most in all (the store's total cap, set where the store is built).
#[must_use]
pub fn saw_config() -> EngineConfig {
    EngineConfig {
        max_steps: MAX_STEPS,
        plan_ttl_ms: PLAN_TTL_MS,
        max_plans_per_principal: MAX_PLANS_PER_PRINCIPAL,
        hold_max_ttl_ms: u64::MAX,
        max_holds_per_principal: MAX_HOLDS,
        max_key_len: 128,
        max_live_plans: MAX_LIVE_PLANS,
        max_lapsed_ids: MAX_LAPSED_IDS,
        commit_tool: "invoke_safe".to_owned(),
    }
}

/// Why an engine could not be built.
#[derive(Debug, thiserror::Error)]
pub enum SetupError {
    /// The journal runs in atomic mode; the S.A.W. effects are ordered.
    #[error("the S.A.W. runs on an ordered journal")]
    NotOrdered,
    /// The idempotency index could not be rebuilt from the journal.
    #[error("the journal could not be read back: {0:?}")]
    Rebuild(RebuildError),
}

/// What `session_query {idempotency_key}` says, from the engine's journal.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct KeyView {
    /// Whether the key is bound (and not released).
    pub bound: bool,
    /// Whether its intent has an outcome.
    pub settled: bool,
    /// The intent's entry, `jr-N`.
    pub intent: Option<String>,
    /// The outcome, once settled.
    pub outcome: Option<KeyOutcome>,
}

/// The outcome half of a [`KeyView`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct KeyOutcome {
    /// The MWS outcome word.
    pub word: String,
    /// The receipt's code, if it has one.
    pub code: Option<String>,
    /// The outcome's entry, `jr-N`.
    pub handle: Option<String>,
    /// Whether a restart settled it (`unknown`, never retried).
    pub at_restart: bool,
}

/// What `invoke_safe` answers: the first line, the receipt, whether the call
/// is a tool error.
#[derive(Debug, Clone, PartialEq)]
pub struct Reply {
    /// The first line of the text: what happened, in a sentence.
    pub line: String,
    /// The receipt (`mws`, `saw` and `engine`), when one could be built.
    pub receipt: Option<Value>,
    /// `isError`: true exactly for a refusal before any effect.
    pub is_error: bool,
}

/// The journal the tools write through: the engine's file journal in the
/// daemon, or an in-memory one on a connection that has none (stdio and
/// simulated modes), which plans but never writes ([`WriteJournal::writes_on`]).
pub enum WriteJournal {
    /// The daemon's journal, in the state directory.
    File(Box<FileJournal>),
    /// No journal on this connection: plans only, every commit is refused.
    Memory(Box<MemoryJournal>),
}

impl WriteJournal {
    /// A journal that plans and writes nothing.
    #[must_use]
    pub fn none() -> Self {
        WriteJournal::Memory(Box::new(MemoryJournal::ordered()))
    }

    /// Whether commits may write: a file journal that has not failed a write.
    #[must_use]
    pub fn writes_on(&self) -> bool {
        match self {
            WriteJournal::File(j) => !j.is_poisoned(),
            WriteJournal::Memory(_) => false,
        }
    }

    /// The file journal, if this is one.
    #[must_use]
    pub fn file(&self) -> Option<&FileJournal> {
        match self {
            WriteJournal::File(j) => Some(j.as_ref()),
            WriteJournal::Memory(_) => None,
        }
    }
}

impl std::fmt::Debug for WriteJournal {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            WriteJournal::File(_) => f.write_str("WriteJournal::File"),
            WriteJournal::Memory(_) => f.write_str("WriteJournal::Memory"),
        }
    }
}

impl Journal for WriteJournal {
    fn mode(&self) -> Mode {
        Mode::Ordered
    }
    fn append_intent(&mut self, intent: &EngineIntent) -> Result<Seq, JournalError> {
        match self {
            WriteJournal::File(j) => j.append_intent(intent),
            WriteJournal::Memory(j) => j.append_intent(intent),
        }
    }
    fn append_outcome(&mut self, outcome: &EngineOutcome) -> Result<Seq, JournalError> {
        match self {
            WriteJournal::File(j) => j.append_outcome(outcome),
            WriteJournal::Memory(j) => j.append_outcome(outcome),
        }
    }
    fn commit_atomic(&mut self, batch: &AtomicBatch) -> Result<AtomicResult, JournalError> {
        match self {
            WriteJournal::File(j) => j.commit_atomic(batch),
            WriteJournal::Memory(j) => j.commit_atomic(batch),
        }
    }
    fn unsettled(&self) -> Result<Vec<(Seq, EngineIntent)>, JournalError> {
        match self {
            WriteJournal::File(j) => j.unsettled(),
            WriteJournal::Memory(j) => j.unsettled(),
        }
    }
    fn records(&self, from: Seq, limit: usize) -> Result<Vec<Record>, JournalError> {
        match self {
            WriteJournal::File(j) => j.records(from, limit),
            WriteJournal::Memory(j) => j.records(from, limit),
        }
    }
    fn entry_hash_hex(&self, seq: Seq) -> Option<String> {
        match self {
            WriteJournal::File(j) => j.entry_hash_hex(seq),
            WriteJournal::Memory(j) => j.entry_hash_hex(seq),
        }
    }
}

/// The digest of a direct call (design 9.5): a hash over the canonical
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
    h.update(b"saw-direct/1");
    h.update([0]);
    // serde_json's map is ordered by key, so this encoding is canonical.
    h.update(serde_json::to_vec(&canonical).unwrap_or_default());
    Digest32(h.finalize().into())
}

/// A plan the engine made, with what each step would do as `plan` reports it.
#[derive(Debug, Clone)]
pub struct Planned {
    /// The engine's plan: its id, digest, suggested key and `next_call`.
    pub record: PlanRecord,
    /// Every step, in the order they will run.
    pub steps: Vec<PlannedStep>,
    /// The guarantee it runs under.
    pub guarantee: Guarantee,
    /// The lane of its highest step.
    pub lane: sawbones_policy::ops::Lane,
}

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

/// The engine, its domain and its hook, wired the S.A.W.'s way.
pub struct SawEngine<J: Journal> {
    engine: Engine<SawDomain, J, SawHolds>,
    facts: Arc<dyn SawFacts>,
    live: Option<Arc<LiveFacts>>,
    direct: Arc<AtomicBool>,
    notices: Arc<Mutex<Vec<String>>>,
    /// The operations of each live plan, by plan number, so a commit reads
    /// what its steps need of the S.A.W. before the engine runs them.
    plan_ops: BTreeMap<u64, Vec<OpRequest>>,
}

impl<J: Journal> std::fmt::Debug for SawEngine<J> {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("SawEngine")
            .field("engine", &self.engine)
            .finish_non_exhaustive()
    }
}

/// The engine's name for the principal a connection is.
#[must_use]
pub fn engine_principal(name: &str) -> EnginePrincipal {
    EnginePrincipal {
        agent: name.to_owned(),
        session: SESSION.to_owned(),
        assurance: mws_engine::principal::Assurance::Authenticated,
    }
}

fn engine_guarantee(g: Guarantee) -> EngineGuarantee {
    match g {
        Guarantee::AllOrNothing => EngineGuarantee::AllOrNothing,
        Guarantee::OrderedStop => EngineGuarantee::OrderedStop,
        Guarantee::Compensated => EngineGuarantee::Compensated,
    }
}

fn engine_code(code: &str) -> Option<Code> {
    [
        Code::WrongTool,
        Code::VersionRequired,
        Code::IdempotencyKeyReused,
        Code::ReplanAfterClear,
        Code::IrreversibleNotLast,
        Code::VersionFromPartialRead,
        Code::InProgress,
    ]
    .into_iter()
    .find(|c| c.as_str() == code)
}

fn step_of(op: &OpRequest) -> Step {
    Step {
        kind: op.op.clone(),
        target: Some(op.target.clone()),
        args: op.args.clone(),
        if_version: op.if_version.clone().map(Version),
        bind: None,
        fences: std::collections::BTreeMap::new(),
        for_each: None,
    }
}

/// The engine's steps for `ops` and the guarantee they run under: the
/// strongest the kinds allow (`check::strongest`); a floor above it, and any
/// `compensated` floor, is refused naming the strongest. Under
/// `all_or_nothing` the records are staged after every other step, keeping
/// each group's order.
fn steps_for(
    ops: &[OpRequest],
    floor: Option<Guarantee>,
) -> Result<(Vec<Step>, Guarantee), PlanRefusal> {
    let kinds: Vec<OpKind> = ops.iter().filter_map(|o| OpKind::parse(&o.op)).collect();
    // An irreversible step out of place is refused by the domain's batch
    // check; the guarantee asked of the engine is then beside the point.
    let best = check::strongest(&kinds).unwrap_or(Guarantee::AllOrNothing);
    let guarantee = match floor {
        None => best,
        Some(f) if f != Guarantee::Compensated && check::strength(best) >= check::strength(f) => {
            best
        }
        Some(_) => {
            return Err(PlanRefusal {
                problems: vec![Problem {
                    step: None,
                    at: String::new(),
                    code: "guarantee_unavailable".to_owned(),
                    message: format!(
                        "the S.A.W. cannot meet that guarantee; the strongest for this list is {}",
                        check::guarantee_word(best)
                    ),
                    fix: "ask for all_or_nothing or ordered_stop, or leave the floor out"
                        .to_owned(),
                }],
            })
        }
    };
    let mut steps: Vec<Step> = ops.iter().map(step_of).collect();
    if guarantee == Guarantee::AllOrNothing {
        steps
            .sort_by_key(|s| OpKind::parse(&s.kind).is_some_and(|k| k.declaration().staged_record));
    }
    Ok((steps, guarantee))
}

const KEY_FIX: &str = "idempotency_key: 8 to 128 of A-Z, a-z, 0-9, '.', '_', ':' and '-'";

impl<J: Journal> SawEngine<J> {
    /// An engine over an ordered `journal` and `facts` the caller sets by
    /// hand (the tests). Plan ids start above `first_after`
    /// ([`first_after`]).
    ///
    /// # Errors
    ///
    /// [`SetupError`].
    pub fn new(journal: J, facts: Arc<dyn SawFacts>, first_after: u64) -> Result<Self, SetupError> {
        Self::build(journal, facts, None, first_after)
    }

    /// An engine that reads the S.A.W. through each call's [`World`].
    ///
    /// # Errors
    ///
    /// [`SetupError`].
    pub fn live(journal: J, first_after: u64) -> Result<Self, SetupError> {
        let live = Arc::new(LiveFacts::default());
        Self::build(journal, live.clone(), Some(live), first_after)
    }

    fn build(
        journal: J,
        facts: Arc<dyn SawFacts>,
        live: Option<Arc<LiveFacts>>,
        first_after: u64,
    ) -> Result<Self, SetupError> {
        if journal.mode() != Mode::Ordered {
            return Err(SetupError::NotOrdered);
        }
        let config = saw_config();
        let holds = SawHolds::new(&config);
        let direct = Arc::new(AtomicBool::new(false));
        let notices = Arc::new(Mutex::new(Vec::new()));
        let engine = Engine::new(
            config,
            SawDomain::new(facts.clone(), random_start(), holds.clone()),
            journal,
            holds,
        )
        .map_err(SetupError::Rebuild)?
        .with_hook(SawHook::new(facts.clone(), direct.clone(), notices.clone()))
        .with_plan_start(first_after);
        Ok(Self {
            engine,
            facts,
            live,
            direct,
            notices,
            plan_ops: BTreeMap::new(),
        })
    }

    /// The engine, for reads.
    #[must_use]
    pub fn engine(&self) -> &Engine<SawDomain, J, SawHolds> {
        &self.engine
    }

    /// The engine, for the journal's owner (restart settlement).
    pub fn engine_mut(&mut self) -> &mut Engine<SawDomain, J, SawHolds> {
        &mut self.engine
    }

    /// How many holds and notes the domain keeps.
    #[must_use]
    pub fn world(&self) -> (usize, usize) {
        let d = self.engine.domain();
        (d.holds().list().len(), d.notes().notes().len())
    }

    /// The holds, notes, requests and captures.
    #[must_use]
    pub fn lane(&self) -> &Lane {
        self.engine.domain().lane()
    }

    /// The lane, to change it (the daemon's tick).
    pub fn lane_mut(&mut self) -> &mut Lane {
        self.engine.domain_mut().lane_mut()
    }

    /// The targets of intents that have no outcome. If the journal cannot be
    /// read, every target of `ops` counts as unknown, so a write waits (fail
    /// closed) rather than going ahead blind.
    fn unsettled_targets(&self, ops: &[OpRequest]) -> BTreeSet<String> {
        match self.engine.journal().unsettled() {
            Ok(open) => open
                .into_iter()
                .flat_map(|(_, i)| i.steps)
                .filter_map(|s| s.get("target").and_then(Value::as_str).map(str::to_owned))
                .collect(),
            Err(_) => ops.iter().map(|o| o.target.clone()).collect(),
        }
    }

    /// Reads from `world` what `ops` need, for the engine's next call.
    fn load(&self, world: &dyn World, name: &str, ops: &[OpRequest]) {
        if let Some(live) = &self.live {
            live.load(world, name, ops, self.unsettled_targets(ops));
        }
    }

    fn latch_word_of(&self, who: &EnginePrincipal) -> &'static str {
        match SawPrincipal::new(&who.agent) {
            Ok(w) if !self.facts.latch_stamp(&w).clear => "tripped",
            _ => "clear",
        }
    }

    /// Presents, for each step, the fence of the caller's own hold on the
    /// step's target, so the engine's hold check at commit lets the holder
    /// through and refuses anyone else (and the holder, if the hold lapsed or
    /// was taken again). Hold steps name the hold itself and present none.
    fn fence(&self, who: &EnginePrincipal, steps: &mut [Step]) {
        for s in steps {
            if matches!(
                OpKind::parse(&s.kind),
                Some(OpKind::HoldAcquire | OpKind::HoldRelease) | None
            ) {
                continue;
            }
            if let Some(t) = s.target.clone() {
                if let Some(f) = self.engine.holds().fence_of(who, &t) {
                    s.fences.insert(t, f);
                }
            }
        }
    }

    /// Plans `ops` for `who` with an optional guarantee floor. The guarantee
    /// is the strongest the kinds allow (`check::strongest`); a floor above
    /// it, and any `compensated` floor, is refused naming the strongest.
    /// Under `all_or_nothing` the records are staged after every other step,
    /// keeping each group's order.
    ///
    /// # Errors
    ///
    /// A [`PlanRefusal`]; no plan id exists for the list then.
    pub fn plan(
        &mut self,
        who: &EnginePrincipal,
        now_ms: u64,
        ops: &[OpRequest],
        floor: Option<Guarantee>,
    ) -> Result<PlanRecord, PlanRefusal> {
        let (mut steps, guarantee) = steps_for(ops, floor)?;
        self.fence(who, &mut steps);
        let ctx = Ctx {
            principal: who,
            now_ms,
        };
        self.engine.plan(&ctx, steps, engine_guarantee(guarantee))
    }

    /// `plan {ops, guarantee?}` for the caller `name`: every step judged
    /// against the S.A.W. as it is now (read through `world`), and, when each
    /// would apply or be a no-op, one engine plan under a short id. The
    /// guarantee floor and the guarantee are as for [`SawEngine::plan`].
    ///
    /// # Errors
    ///
    /// A [`PlanRefused`]: no plan id exists for the list then.
    pub fn plan_for(
        &mut self,
        world: &dyn World,
        name: &str,
        now_ms: u64,
        ops: &[OpRequest],
        floor: Option<Guarantee>,
    ) -> Result<Planned, PlanRefused> {
        if ops.is_empty() || ops.len() > MAX_STEPS {
            return Err(PlanRefused::List {
                code: "invalid_arguments",
                fix: "ops: 1 to 64 operations",
            });
        }
        let Ok(saw) = SawPrincipal::new(name) else {
            return Err(PlanRefused::List {
                code: "invalid_arguments",
                fix: "this caller's name cannot be written into the journal",
            });
        };
        self.load(world, name, ops);
        let mut steps = self.engine.domain().verdicts(&saw, ops);
        if steps
            .iter()
            .any(|s| matches!(s.verdict, StepVerdict::Refused { .. }))
        {
            return Err(PlanRefused::Steps(steps));
        }
        let kinds: Vec<OpKind> = steps.iter().filter_map(|s| s.kind).collect();
        let best =
            check::strongest(&kinds).map_err(|(code, fix)| PlanRefused::List { code, fix })?;
        // `compensated` is on paper only (9.3): a floor of it is refused even
        // when the list would get `all_or_nothing`.
        let guarantee = match floor {
            None => best,
            Some(f)
                if f != Guarantee::Compensated && check::strength(best) >= check::strength(f) =>
            {
                best
            }
            Some(_) => {
                return Err(PlanRefused::Guarantee {
                    strongest: best,
                    steps,
                })
            }
        };
        // Records are staged after every other step under all_or_nothing,
        // keeping each group's own order.
        if guarantee == Guarantee::AllOrNothing {
            steps.sort_by_key(|s| s.staged);
        } else {
            for s in &mut steps {
                s.staged = false;
            }
        }
        let who = engine_principal(name);
        match self.plan(&who, now_ms, ops, floor) {
            Ok(record) => {
                self.plan_ops.insert(record.n, ops.to_vec());
                while self.plan_ops.len() > 2 * MAX_LIVE_PLANS {
                    self.plan_ops.pop_first();
                }
                let lane = kinds
                    .iter()
                    .map(|k| k.declaration().lane)
                    .max()
                    .unwrap_or(sawbones_policy::ops::Lane::Safe);
                Ok(Planned {
                    record,
                    steps,
                    guarantee,
                    lane,
                })
            }
            Err(r) => Err(match r.code() {
                "too_many_plans" => PlanRefused::List {
                    code: "too_many_plans",
                    fix: "commit or let earlier plans expire (600 s); a principal holds 32 live plans, the daemon 256, and after a million plans it needs a restart",
                },
                _ => PlanRefused::List {
                    code: "invalid_arguments",
                    fix: "check the list",
                },
            }),
        }
    }

    /// `invoke_safe` for the caller `name`: `arguments` as the tool got them.
    /// `writes_on` is false when the journal cannot be written (none on this
    /// connection, or poisoned): nothing is changed then.
    pub fn invoke(
        &mut self,
        world: &dyn World,
        name: &str,
        now_ms: u64,
        writes_on: bool,
        arguments: Value,
    ) -> Reply {
        let who = engine_principal(name);
        // The caller's latch first, so even a refusal says what it is now.
        self.load(world, name, &[]);
        let bare =
            |this: &Self, code: &str, fix: &str| this.refusal(&who, now_ms, "none", &[], code, fix);
        if SawPrincipal::new(name).is_err() {
            return bare(self, "not_permitted", "this connection has no principal");
        }
        // The raw array's length first: a list beyond the most `plan` takes
        // is refused before any of it is read as an operation (#489).
        if arguments
            .get("ops")
            .and_then(Value::as_array)
            .is_some_and(|ops| ops.len() > MAX_STEPS)
        {
            return bare(self, "invalid_arguments", "ops: exactly one operation");
        }
        let Ok(args) = serde_json::from_value::<InvokeArgs>(arguments) else {
            return bare(
                self,
                "invalid_arguments",
                "arguments: idempotency_key, and exactly one of plan_id and ops",
            );
        };
        if IdemKey::new(&args.idempotency_key).is_err() {
            return bare(self, "invalid_arguments", KEY_FIX);
        }
        let key = args.idempotency_key;
        let direct = match (&args.plan_id, args.ops) {
            (Some(_), None) => None,
            (None, Some(ops)) => match ops.len() {
                1 => match serde_json::from_value::<RawOp>(ops.into_iter().next().unwrap_or_default())
                {
                    Ok(o) => Some(OpRequest {
                        op: o.op,
                        target: o.target,
                        args: o.args,
                        if_version: o.if_version,
                    }),
                    Err(_) => {
                        return bare(
                            self,
                            "invalid_arguments",
                            "ops[0]: op, target, args and if_version, nothing else",
                        )
                    }
                },
                0 => return bare(self, "invalid_arguments", "ops: exactly one operation"),
                _ => {
                    return bare(
                        self,
                        "wrong_tool",
                        "a list of two or more operations goes through plan, then invoke_safe with its plan_id",
                    )
                }
            },
            _ => {
                return bare(
                    self,
                    "invalid_arguments",
                    "send exactly one of plan_id and ops",
                )
            }
        };
        if !writes_on {
            return bare(
                self,
                "journal_unavailable",
                "the intent journal cannot be written, so the S.A.W. makes no change",
            );
        }
        match (direct, args.plan_id) {
            (Some(op), _) => {
                self.load(world, name, std::slice::from_ref(&op));
                // A `timemark.add` whose `if_version` is not the handle's
                // version is refused by the engine's check, before any intent,
                // as it always was: only one that would apply is `not_in_this_phase`.
                let stale = op.if_version.as_deref().is_some_and(|sent| {
                    SawPrincipal::new(&who.agent)
                        .ok()
                        .and_then(|w| self.facts.handle_version(&w, &op.target))
                        .as_deref()
                        != Some(sent)
                });
                // The key first: a bound key answers before the kind is looked at.
                if self.engine.session_query(&who, &key).is_none()
                    && op.op == OpKind::TimemarkAdd.name()
                    && !stale
                {
                    return self.refusal(
                        &who,
                        now_ms,
                        "none",
                        &[OpKind::TimemarkAdd.name()],
                        "not_in_this_phase",
                        "timemark.add has no effect built yet",
                    );
                }
                self.invoke_direct(&who, now_ms, &op, &key)
            }
            (None, Some(id)) => {
                let ops = id
                    .strip_prefix("pl-")
                    .and_then(|n| n.parse::<u64>().ok())
                    .and_then(|n| self.plan_ops.get(&n).cloned())
                    .unwrap_or_default();
                // The key first: a bound key answers before the plan is looked at.
                if self.engine.session_query(&who, &key).is_none()
                    && ops.iter().any(|o| o.op == OpKind::TimemarkAdd.name())
                {
                    return self.refusal(
                        &who,
                        now_ms,
                        &id,
                        &[],
                        "not_in_this_phase",
                        "timemark.add has no effect built yet; leave it out",
                    );
                }
                self.load(world, name, &ops);
                self.commit_plan(&who, now_ms, &id, &key)
            }
            (None, None) => bare(
                self,
                "invalid_arguments",
                "send exactly one of plan_id and ops",
            ),
        }
    }

    /// `invoke_safe {plan_id, idempotency_key}`.
    pub fn commit_plan(
        &mut self,
        who: &EnginePrincipal,
        now_ms: u64,
        plan_id: &str,
        key: &str,
    ) -> Reply {
        if IdemKey::new(key).is_err() {
            return self.refusal(who, now_ms, plan_id, &[], "invalid_arguments", KEY_FIX);
        }
        let ctx = Ctx {
            principal: who,
            now_ms,
        };
        let receipt = self.engine.commit(&ctx, plan_id, key);
        self.reply(who, &receipt)
    }

    /// `invoke_safe {ops: [op], idempotency_key}`: one step, planned and
    /// committed in the same call. The key is looked at **before** the plan is
    /// made, so a replay or a reuse allocates no plan (and burns no slot), and
    /// the request's fingerprint is [`direct_fingerprint`], as on the old
    /// path: a latch trip between two identical direct calls does not turn the
    /// second into a reuse.
    pub fn invoke_direct(
        &mut self,
        who: &EnginePrincipal,
        now_ms: u64,
        op: &OpRequest,
        key: &str,
    ) -> Reply {
        let items = [op.op.as_str()];
        if IdemKey::new(key).is_err() {
            return self.refusal(who, now_ms, "none", &items, "invalid_arguments", KEY_FIX);
        }
        let ctx = Ctx {
            principal: who,
            now_ms,
        };
        if self.engine.session_query(who, key).is_some() {
            let same = self
                .direct_request_of(who, key)
                .is_some_and(|stored| direct_fingerprint(&stored) == direct_fingerprint(op));
            if !same {
                return self.refusal(
                    who,
                    now_ms,
                    "none",
                    &items,
                    "idempotency_key_reused",
                    "this key is bound to a different request; use a new key",
                );
            }
            // No plan id names it: the engine answers by the key alone.
            let receipt = self.engine.commit(&ctx, "none", key);
            return self.reply(who, &receipt);
        }
        // One step, planned and committed in one engine call that takes no
        // slot in the live-plan table (a direct write is never refused by
        // the caps, #489).
        let (mut steps, guarantee) = match steps_for(std::slice::from_ref(op), None) {
            Ok(x) => x,
            Err(r) => return self.plan_refusal(who, now_ms, &items, &r),
        };
        self.fence(who, &mut steps);
        self.direct.store(true, Ordering::SeqCst);
        let result = self
            .engine
            .plan_and_commit(&ctx, steps, engine_guarantee(guarantee), key);
        self.direct.store(false, Ordering::SeqCst);
        match result {
            Ok(receipt) => self.reply(who, &receipt),
            Err(r) => self.plan_refusal(who, now_ms, &items, &r),
        }
    }

    /// The refusal reply for a list that got no plan: the first problem's
    /// code and fix.
    fn plan_refusal(
        &self,
        who: &EnginePrincipal,
        now_ms: u64,
        items: &[&str],
        r: &PlanRefusal,
    ) -> Reply {
        let (code, fix) = r
            .problems
            .first()
            .map_or(("invalid_arguments", String::new()), |p| {
                (p.code.as_str(), p.fix.clone())
            });
        self.refusal(who, now_ms, "none", items, code, &fix)
    }

    /// `session_query {idempotency_key}`: what the key did for `who`.
    #[must_use]
    pub fn query_key(&self, who: &EnginePrincipal, key: &str) -> KeyView {
        let Some(receipt) = self.engine.session_query(who, key) else {
            return KeyView {
                bound: false,
                settled: false,
                intent: None,
                outcome: None,
            };
        };
        let mws = &receipt["mws"];
        let intent = mws["journal"]["entry"].as_str().map(str::to_owned);
        let settled = mws["code"].as_str() != Some("in_progress");
        let outcome = settled.then(|| KeyOutcome {
            word: mws["outcome"].as_str().unwrap_or("").to_owned(),
            // A restart's receipt carries its code only in the engine section.
            code: mws["code"]
                .as_str()
                .or_else(|| receipt["engine"]["refusal"]["code"].as_str())
                .map(str::to_owned),
            handle: intent
                .as_deref()
                .and_then(seq_of)
                .and_then(|s| self.outcome_entry(s)),
            at_restart: receipt["engine"]["refusal"]["at"].as_str() == Some("restart"),
        });
        KeyView {
            bound: true,
            settled,
            intent,
            outcome,
        }
    }

    // ---------------------------------------------------------------- reads

    /// The sequences of the intents with no outcome, oldest first.
    #[must_use]
    pub fn unsettled_seqs(&self) -> Vec<u64> {
        self.engine
            .journal()
            .unsettled()
            .unwrap_or_default()
            .into_iter()
            .map(|(seq, _)| seq)
            .collect()
    }

    /// The settled outcomes of `agent`'s intents, newest first: the
    /// outcome's entry sequence and its closed MWS word.
    #[must_use]
    pub fn outcomes_of(&self, agent: &str) -> Vec<(u64, String)> {
        let mut mine: BTreeSet<u64> = BTreeSet::new();
        let mut out = Vec::new();
        let mut from = 1;
        while let Ok(page) = self.engine.journal().records(from, 1024) {
            let Some(end) = page.last().map(record_seq) else {
                break;
            };
            for r in page {
                match r {
                    Record::Intent(seq, i) if i.principal.agent == agent => {
                        mine.insert(seq);
                    }
                    Record::Outcome(seq, o) if o.intent.is_some_and(|n| mine.contains(&n)) => {
                        let word = o.receipt["mws"]["outcome"].as_str().unwrap_or("unknown");
                        out.push((seq, word.to_owned()));
                    }
                    _ => {}
                }
            }
            from = end + 1;
        }
        out.reverse();
        out
    }

    fn records_from(&self, from: u64) -> Vec<Record> {
        self.engine
            .journal()
            .records(from, 4096)
            .unwrap_or_default()
    }

    /// The journaled meta of the intent a receipt names.
    fn meta_of(&self, receipt: &Value) -> Option<Value> {
        let seq = seq_of(receipt["mws"]["journal"]["entry"].as_str()?)?;
        self.records_from(seq).into_iter().find_map(|r| match r {
            Record::Intent(s, i) if s == seq => i.meta,
            _ => None,
        })
    }

    /// The entry of the outcome that settled intent `seq`.
    fn outcome_entry(&self, seq: u64) -> Option<String> {
        self.records_from(seq).into_iter().find_map(|r| match r {
            Record::Outcome(o, out) if out.intent == Some(seq) => Some(format!("jr-{o}")),
            _ => None,
        })
    }

    /// The operation the last direct intent under `key` carried, if the
    /// latest intent under that key was a direct call.
    fn direct_request_of(&self, who: &EnginePrincipal, key: &str) -> Option<OpRequest> {
        let mut from = 1;
        let mut last: Option<mws_engine::journal::Intent> = None;
        loop {
            let page = self.engine.journal().records(from, 1024).ok()?;
            let Some(end) = page.last().map(record_seq) else {
                break;
            };
            for r in page {
                match r {
                    Record::Intent(_, i) | Record::Atomic(_, i, _, _)
                        if i.principal.agent == who.agent && i.idempotency_key == key =>
                    {
                        last = Some(i);
                    }
                    _ => {}
                }
            }
            from = end + 1;
        }
        let intent = last?;
        let direct = intent.meta.as_ref()?[SAW_KEY]["direct"].as_bool()? && intent.steps.len() == 1;
        if !direct {
            return None;
        }
        let step: Step = serde_json::from_value(intent.steps.into_iter().next()?).ok()?;
        Some(op_request(&step))
    }

    // -------------------------------------------------------------- replies

    fn reply(&self, who: &EnginePrincipal, receipt: &Receipt) -> Reply {
        let json = receipt.to_json();
        let meta = self.meta_of(&json);
        let mut line = receipt.first_line();
        // What the person at the S.A.W. is to be asked, written by the host;
        // the agent carries it to the S.A.W. in chat.
        let notices: Vec<String> =
            std::mem::take(&mut *self.notices.lock().unwrap_or_else(PoisonError::into_inner));
        for t in notices {
            line.push_str(" Ask the person at the S.A.W.: ");
            line.push_str(&t);
        }
        Reply {
            line,
            receipt: Some(saw_view(json, meta.as_ref(), self.latch_word_of(who))),
            is_error: receipt.is_error(),
        }
    }

    /// A refusal the shim makes itself, before the engine is asked: nothing
    /// changed and the key stays free.
    fn refusal(
        &self,
        who: &EnginePrincipal,
        now_ms: u64,
        plan_id: &str,
        steps: &[&str],
        code: &str,
        fix: &str,
    ) -> Reply {
        let items: Vec<Item> = steps
            .iter()
            .enumerate()
            .map(|(index, step)| Item {
                index,
                step: (*step).to_owned(),
                id: None,
                version: None,
                outcome: ItemOutcome::NotApplied,
                code: None,
                before: None,
            })
            .collect();
        let input = ReceiptInput {
            operation: self.engine.config().commit_tool.clone(),
            situation: Situation::Refused {
                conflict: code == "version_conflict",
                code: engine_code(code),
            },
            object: ObjectRef {
                kind: "plan".to_owned(),
                id: plan_id.to_owned(),
                scope: format!("{}/{}", who.agent, who.session),
            },
            changed: Vec::new(),
            items,
            guarantee: EngineGuarantee::AllOrNothing,
            values: Vec::new(),
            journal: None,
            handles: std::collections::BTreeMap::new(),
            principal: who.clone(),
            ext: Some((
                "engine".to_owned(),
                json!({
                    "at_ms": now_ms,
                    "plan_id": plan_id,
                    "refusal": { "code": code, "message": fix, "fix": fix, "step": null, "at": "" },
                }),
            )),
        };
        match Receipt::new(input) {
            Ok(r) => self.reply(who, &r),
            Err(_) => Reply {
                line: format!(
                    "Nothing was changed: the call was refused before any step ran ({code}). {fix}"
                ),
                receipt: None,
                is_error: true,
            },
        }
    }
}

fn seq_of(entry: &str) -> Option<u64> {
    entry.strip_prefix("jr-")?.parse().ok()
}

fn record_seq(r: &Record) -> u64 {
    match r {
        Record::Intent(s, _) | Record::Outcome(s, _) | Record::Atomic(s, _, _, _) => *s,
        _ => 0,
    }
}
