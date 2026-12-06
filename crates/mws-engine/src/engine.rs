//! The plan-then-commit engine (#538).
//!
//! [`Engine`] drives the traits: a [`Domain`] (what the steps mean), a
//! [`Journal`] (intent before effect, ordered or atomic) and a [`HoldStore`]
//! (fences). It owns the plan table, the idempotency index, the order of
//! things and the write-result/0.1 receipts, and nothing hardware- or
//! host-specific (no latch, lanes, approvals or instruments: those plug in
//! through [`HostHook`] and the domain).
//!
//! ## Plan
//!
//! [`Engine::plan`] checks a list with no effect. It refuses an empty list,
//! one longer than [`EngineConfig::max_steps`], a `for_each` (`not_supported`),
//! a malformed or twice-defined `as` handle (`bad_handle`), a handle used
//! before it is defined (`no_such_handle`, at the field), anything the domain
//! refuses, and a list the domain's batch check refuses. Every refusal is a
//! [`PlanRefusal`] with one [`Problem`] per failing step and no plan id. A
//! valid list gets a single-use id `pl-<n>` (a random start per run), an
//! expiry, a digest over the steps, the versions read, the vocabulary, the
//! guarantee and the **agent**, and the exact `next_call`.
//!
//! The plan id belongs to the pair (agent, session). The digest uses the
//! agent alone, because it is the idempotency fingerprint and keys are scoped
//! to the agent.
//!
//! ## Commit
//!
//! [`Engine::commit`] always returns a [`Receipt`], refusals included. The
//! order is fixed:
//!
//! 1. the **idempotency key first**: a replay returns the first receipt
//!    (`replayed: true`), the same key with a different request is
//!    `idempotency_key_reused`, an unsettled intent is `in_progress`. A plan
//!    that is no longer live (used, or made in another session of the same
//!    agent) does not stop a replay;
//! 2. the plan is taken (single use; `plan_expired`, `no_such_plan`, which is
//!    also what another principal's id answers);
//! 3. every version read is checked again; a changed one is a conflict
//!    receipt carrying the current version, never an overwrite;
//! 4. holds are checked for every written target with the step's fences; a
//!    step [`Domain::only_tightens`] is never blocked;
//! 5. effects, by the journal's mode.
//!
//! A refusal before any effect writes nothing to the journal, so it leaves
//! the key free. In an **ordered** journal the engine appends the intent,
//! applies each step in order (handles resolved to the real ids from
//! [`Applied::target`]) and appends the outcome. Under `ordered_stop` a
//! failure stops the list and what landed stays (`partial`); under
//! `all_or_nothing` every check that can be made before an effect is made
//! before the first one. A failure after an effect is put back: the engine
//! asks [`Domain::inverse`] for every landed step, and only if all have one
//! applies them through [`Domain::apply`], newest first (the hook's
//! `after_step` runs for each, `before_step` does not, so a gate cannot block
//! a put-back). All put back is `rolled_back` (the landed items are
//! `not_applied` with code `rolled_back`, the key stays bound); a missing
//! or failing inverse is honestly `unknown`, and `engine.refusal.put_back` names the
//! step that could not be put back. In an
//! **atomic** journal the engine prepares every step in order (no-ops
//! included), builds one [`AtomicBatch`] and hands it over. An
//! [`JournalError::IdTaken`] prepares the batch once more and tries again
//! once; [`JournalError::Unknown`] is never retried.
//!
//! ## Receipt extension
//!
//! Receipt codes are a closed enum, but a refusal's typed code is open
//! vocabulary, so every receipt carries an `engine` section beside `mws`:
//! `{"at_ms", "plan_id", "refusal"?: {"code", "message", "fix", "step", "at",
//! ...}}`. A conflict adds `target`, `current` and `changed_by`; a lock adds
//! `held_by`.

use crate::config::EngineConfig;
use crate::domain::{
    Applied, Check, Ctx, Domain, HostHook, NoHook, Prepared, Problem, Resolved, Staged, StagedMap,
};
use crate::hold::{Fence, HoldRefusal, HoldStore};
use crate::idempotency::{IdempotencyIndex, KeyStatus, RebuildError, Replay};
use crate::journal::{
    AtomicBatch, Expect, FenceExpect, Intent, Journal, JournalError, Mode, Outcome, Record, Seq,
};
use crate::principal::Principal;
use crate::receipt::{
    Code, Guarantee, Item, ItemOutcome, Journal as ReceiptJournal, ObjectRef, Receipt,
    ReceiptInput, Situation, ValueChange,
};
use crate::step::{is_handle, Step};
use crate::version::{hex, Version};
use serde_json::{json, Map, Value};
use sha2::{Digest as _, Sha256};
use std::collections::hash_map::RandomState;
use std::collections::{BTreeMap, BTreeSet};
use std::hash::{BuildHasher as _, Hasher as _};

/// The most plans one run of the engine makes. Ids of a run start above
/// every id an earlier run could have made.
pub const MAX_PLANS_PER_RUN: u64 = 999_999;
/// How many random starts there are (about 40 bits).
pub const RANDOM_START_SLOTS: u64 = 999_999_999_999;
/// The domain tag hashed in front of a plan's canonical form.
const DIGEST_TAG: &str = "mws-plan/1";

/// A step that landed in an ordered commit, kept for a put-back.
struct LandedStep {
    index: usize,
    /// The resolved step, `target` set to the id it made if it had none.
    step: Step,
    after: Option<Version>,
}

/// How a put-back ended.
enum PutBack {
    /// Every landed step was put back (their indexes, newest first).
    Done(Vec<usize>),
    /// A landed step has no inverse; nothing was put back.
    NoInverse(usize),
    /// An inverse failed; the steps put back before it (newest first).
    Failed {
        at: usize,
        done: Vec<usize>,
        problem: Problem,
    },
}

/// One step of a plan, as it was checked.
#[derive(Debug, Clone, PartialEq)]
pub struct PlannedStep {
    /// Its index in the caller's list, from 0.
    pub index: usize,
    /// The step as the caller sent it (handles still handles).
    pub step: Step,
    /// What it relies on: each target and the version read, checked again
    /// at commit.
    pub reads: Vec<(String, Version)>,
    /// Whether the domain said it would change nothing.
    pub no_op: bool,
    /// Host-written warnings for this step.
    pub warnings: Vec<String>,
}

/// A plan the engine can commit once.
#[derive(Debug, Clone, PartialEq)]
pub struct PlanRecord {
    /// The plan's number: its id is `pl-<n>`.
    pub n: u64,
    /// Whose plan it is (scope: agent and session).
    pub principal: Principal,
    /// The steps, in the order they run.
    pub steps: Vec<PlannedStep>,
    /// The guarantee it runs under.
    pub guarantee: Guarantee,
    /// The digest over the steps, reads, vocabulary, guarantee and agent
    /// (the request's fingerprint for idempotency), hex.
    pub digest: String,
    /// Host milliseconds when it stops being valid.
    pub expires_ms: u64,
    /// The key the engine suggests for the commit.
    pub suggested_key: String,
    /// Warnings that belong to the whole list.
    pub warnings: Vec<String>,
    /// The exact commit: `{"tool", "arguments": {"plan_id", "idempotency_key"}}`.
    pub next_call: Value,
}

impl PlanRecord {
    /// The plan's id, `pl-<n>`.
    #[must_use]
    pub fn id(&self) -> String {
        format!("pl-{}", self.n)
    }

    /// Every version the plan read, each pair once.
    #[must_use]
    pub fn reads(&self) -> Vec<(String, Version)> {
        let mut seen = BTreeSet::new();
        let mut out = Vec::new();
        for r in self.steps.iter().flat_map(|s| s.reads.iter()) {
            if seen.insert(r.clone()) {
                out.push(r.clone());
            }
        }
        out
    }
}

/// Why a list got no plan id: one [`Problem`] per failing step (or one for
/// the list as a whole, with `step: None`). Never empty.
#[derive(Debug, Clone, PartialEq)]
pub struct PlanRefusal {
    /// The problems, in step order.
    pub problems: Vec<Problem>,
}

impl PlanRefusal {
    /// The first problem's typed code.
    #[must_use]
    pub fn code(&self) -> &str {
        self.problems
            .first()
            .map_or("invalid_arguments", |p| &p.code)
    }

    fn one(code: &str, message: &str, fix: &str) -> Self {
        Self {
            problems: vec![problem(None, "", code, message, fix)],
        }
    }
}

fn problem(step: Option<usize>, at: &str, code: &str, message: &str, fix: &str) -> Problem {
    Problem {
        step,
        at: at.to_owned(),
        code: code.to_owned(),
        message: message.to_owned(),
        fix: fix.to_owned(),
    }
}

/// A refusal at commit, before it becomes a receipt.
struct Refusal {
    code: String,
    message: String,
    fix: String,
    step: Option<usize>,
    at: String,
    extra: Vec<(&'static str, Value)>,
    conflict: bool,
    receipt_code: Option<Code>,
}

impl Refusal {
    fn new(code: &str, message: &str, fix: &str) -> Self {
        Self {
            code: code.to_owned(),
            message: message.to_owned(),
            fix: fix.to_owned(),
            step: None,
            at: String::new(),
            extra: Vec::new(),
            conflict: false,
            receipt_code: None,
        }
    }

    fn from_problem(p: &Problem) -> Self {
        Self {
            code: p.code.clone(),
            message: p.message.clone(),
            fix: p.fix.clone(),
            step: p.step,
            at: p.at.clone(),
            extra: Vec::new(),
            conflict: false,
            receipt_code: None,
        }
    }

    fn conflict(target: &str, current: Option<&Version>, changed_by: Option<&str>) -> Self {
        let mut r = Self::new(
            "version_conflict",
            &format!("{target} changed since the plan read it"),
            "read it again, then plan again; the key is free",
        );
        r.conflict = true;
        r.extra = vec![
            ("target", json!(target)),
            ("current", json!(current)),
            ("changed_by", json!(changed_by)),
        ];
        r
    }

    fn locked(target: &str, held_by: Option<&str>) -> Self {
        let mut r = Self::new(
            "locked",
            &format!("{target} is held by someone else, or your hold on it lapsed"),
            "wait for the hold to end, or take it again and plan again",
        );
        r.extra = vec![("target", json!(target)), ("held_by", json!(held_by))];
        r
    }

    /// A refusal from the re-check at commit: the plan was taken, so it
    /// cannot be committed again (as S.A.W.'s invoke_safe says, #519).
    fn used_up(mut self) -> Self {
        self.fix.push_str(" (the plan is used up: make a new plan)");
        self
    }

    fn journal_unavailable() -> Self {
        Self::new(
            "journal_unavailable",
            "the journal cannot be written, so nothing was changed",
            "try again later",
        )
    }
}

/// The engine: plan, then commit, over a domain, a journal and a hold store.
pub struct Engine<D: Domain, J: Journal, H: HoldStore> {
    config: EngineConfig,
    domain: D,
    journal: J,
    holds: H,
    hook: Box<dyn HostHook + Send>,
    index: IdempotencyIndex,
    start: u64,
    next: u64,
    plans: BTreeMap<u64, PlanRecord>,
    lapsed: BTreeMap<u64, (String, String)>,
}

impl<D: Domain, J: Journal, H: HoldStore> std::fmt::Debug for Engine<D, J, H> {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("Engine")
            .field("live_plans", &self.plans.len())
            .field("keys", &self.index.len())
            .finish_non_exhaustive()
    }
}

fn random_start() -> u64 {
    let r = RandomState::new().build_hasher().finish();
    // Slot 0 would start at `pl-1`: a start above zero.
    (r % RANDOM_START_SLOTS).max(1) * (MAX_PLANS_PER_RUN + 1)
}

fn plan_number(id: &str) -> Option<u64> {
    let digits = id.strip_prefix("pl-")?;
    if digits.is_empty() || digits.len() > 18 || !digits.bytes().all(|b| b.is_ascii_digit()) {
        return None;
    }
    digits.parse().ok()
}

fn key_ok(key: &str, max: usize) -> bool {
    !key.is_empty()
        && key.len() <= max
        && key
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'.' | b'_' | b':' | b'-'))
}

fn escape(s: &str) -> String {
    s.replace('~', "~0").replace('/', "~1")
}

/// Every string in `v` that is a handle, with its JSON pointer under `at`.
fn handles_in(v: &Value, at: &str, out: &mut Vec<(String, String)>) {
    match v {
        Value::String(s) if is_handle(s) => out.push((at.to_owned(), s.clone())),
        Value::Array(a) => {
            for (i, x) in a.iter().enumerate() {
                handles_in(x, &format!("{at}/{i}"), out);
            }
        }
        Value::Object(m) => {
            for (k, x) in m {
                handles_in(x, &format!("{at}/{}", escape(k)), out);
            }
        }
        _ => {}
    }
}

fn handle_uses(step: &Step) -> Vec<(String, String)> {
    let mut out = Vec::new();
    if let Some(t) = &step.target {
        if is_handle(t) {
            out.push(("/target".to_owned(), t.clone()));
        }
    }
    for (k, v) in &step.args {
        handles_in(v, &format!("/args/{}", escape(k)), &mut out);
    }
    out
}

fn substitute(v: &mut Value, map: &BTreeMap<String, String>) -> Result<(), String> {
    match v {
        Value::String(s) if is_handle(s) => match map.get(s.as_str()) {
            Some(real) => {
                *s = real.clone();
                Ok(())
            }
            None => Err(s.clone()),
        },
        Value::Array(a) => a.iter_mut().try_for_each(|x| substitute(x, map)),
        Value::Object(m) => m.values_mut().try_for_each(|x| substitute(x, map)),
        _ => Ok(()),
    }
}

/// The step with every handle replaced by the real id it became.
fn resolve(step: &Step, map: &BTreeMap<String, String>) -> Result<Step, String> {
    let mut out = step.clone();
    if let Some(t) = &mut out.target {
        if is_handle(t) {
            *t = map.get(t.as_str()).cloned().ok_or_else(|| t.clone())?;
        }
    }
    for v in out.args.values_mut() {
        substitute(v, map)?;
    }
    Ok(out)
}

fn unresolved(index: usize, handle: &str) -> Problem {
    problem(
        Some(index),
        "",
        "no_such_handle",
        &format!("{handle} was never bound to an id by an earlier step"),
        "bind it with `as` on an earlier step that makes something",
    )
}

fn sha_hex(bytes: &[u8]) -> String {
    let d: [u8; 32] = Sha256::digest(bytes).into();
    hex(&d)
}

fn guarantee_of(word: &str) -> Option<Guarantee> {
    match word {
        "all_or_nothing" => Some(Guarantee::AllOrNothing),
        "ordered_stop" => Some(Guarantee::OrderedStop),
        "compensated" => Some(Guarantee::Compensated),
        _ => None,
    }
}

fn item_outcome_of(word: &str) -> Option<ItemOutcome> {
    match word {
        "applied" => Some(ItemOutcome::Applied),
        "not_applied" => Some(ItemOutcome::NotApplied),
        "not_attempted" => Some(ItemOutcome::NotAttempted),
        "unknown" => Some(ItemOutcome::Unknown),
        _ => None,
    }
}

/// Rebuilds the input of a stored receipt, so a replay can go through
/// [`Receipt::new`] again.
fn input_from_json(v: &Value, versions: &[(String, Version)]) -> Option<(ReceiptInput, Situation)> {
    let mws = v.get("mws")?;
    let s = |x: &Value, k: &str| x.get(k).and_then(Value::as_str).map(str::to_owned);
    let guarantee = guarantee_of(mws.get("guarantee")?.as_str()?)?;
    let mut items = Vec::new();
    for it in mws.get("items")?.as_array()? {
        let mut item = Item {
            index: usize::try_from(it.get("index")?.as_u64()?).ok()?,
            step: s(it, "step")?,
            id: s(it, "id"),
            version: s(it, "version"),
            outcome: item_outcome_of(it.get("outcome")?.as_str()?)?,
            code: (it.get("code").and_then(Value::as_str) == Some("rolled_back"))
                .then_some(Code::RolledBack),
            before: it.get("before").cloned(),
        };
        if item.version.is_none() {
            if let Some(id) = &item.id {
                item.version = versions
                    .iter()
                    .find(|(t, _)| t == id)
                    .map(|(_, ver)| ver.0.clone());
            }
        }
        items.push(item);
    }
    let original = match mws.get("outcome")?.as_str()? {
        "applied" => Situation::Applied,
        "unknown" => Situation::Unknown,
        "partial" if guarantee == Guarantee::OrderedStop => Situation::Partial,
        "partial" => Situation::PutBackFailed,
        "not_applied" if items.iter().any(|i| i.code == Some(Code::RolledBack)) => {
            Situation::RolledBack
        }
        _ => return None,
    };
    let object = mws.get("object")?;
    let values = mws
        .get("values")
        .and_then(Value::as_array)
        .map(|a| {
            a.iter()
                .filter_map(|x| {
                    Some(ValueChange {
                        pointer: s(x, "pointer")?,
                        from: x.get("from")?.clone(),
                        to: x.get("to")?.clone(),
                    })
                })
                .collect()
        })
        .unwrap_or_default();
    let handles = mws
        .get("handles")
        .and_then(Value::as_object)
        .map(|m| {
            m.iter()
                .filter_map(|(k, x)| Some((k.clone(), x.as_str()?.to_owned())))
                .collect()
        })
        .unwrap_or_default();
    let input = ReceiptInput {
        operation: s(mws, "operation")?,
        situation: original.clone(),
        object: ObjectRef {
            kind: s(object, "type")?,
            id: s(object, "id")?,
            scope: s(object, "scope")?,
        },
        changed: mws
            .get("changed")?
            .as_array()?
            .iter()
            .filter_map(|x| x.as_str().map(str::to_owned))
            .collect(),
        items,
        guarantee,
        values,
        journal: mws.get("journal").and_then(|j| {
            Some(ReceiptJournal {
                entry: s(j, "entry")?,
                sha256: s(j, "sha256")?,
            })
        }),
        handles,
        principal: serde_json::from_value(mws.get("principal")?.clone()).ok()?,
        ext: v.get("engine").map(|e| ("engine".to_owned(), e.clone())),
    };
    Some((input, original))
}

impl<D: Domain, J: Journal, H: HoldStore> Engine<D, J, H> {
    /// An engine with no hook. The idempotency index is rebuilt from
    /// `journal`, so keys bound before a restart still answer.
    ///
    /// # Errors
    ///
    /// [`RebuildError`] if the journal cannot be read or is inconsistent.
    pub fn new(
        config: EngineConfig,
        domain: D,
        journal: J,
        holds: H,
    ) -> Result<Self, RebuildError> {
        let index = IdempotencyIndex::rebuild(&journal)?;
        let start = random_start();
        Ok(Self {
            config,
            domain,
            journal,
            holds,
            hook: Box::new(NoHook),
            index,
            start,
            next: start,
            plans: BTreeMap::new(),
            lapsed: BTreeMap::new(),
        })
    }

    /// Sets the host's hook, run before and after each step. The hook is
    /// `Send` so that the engine can sit behind a lock in a server.
    #[must_use]
    pub fn with_hook(mut self, hook: impl HostHook + Send + 'static) -> Self {
        self.hook = Box::new(hook);
        self
    }

    /// Makes plan ids start after `first_after` (ids are `pl-(first_after+1)`
    /// and up), for a host that keeps its own boot counter.
    #[must_use]
    pub fn with_plan_start(mut self, first_after: u64) -> Self {
        self.start = first_after;
        self.next = first_after;
        self
    }

    /// The limits in force.
    #[must_use]
    pub fn config(&self) -> &EngineConfig {
        &self.config
    }

    /// The domain.
    #[must_use]
    pub fn domain(&self) -> &D {
        &self.domain
    }

    /// The domain, mutably (for a host that changes its state outside the
    /// engine).
    pub fn domain_mut(&mut self) -> &mut D {
        &mut self.domain
    }

    /// The journal.
    #[must_use]
    pub fn journal(&self) -> &J {
        &self.journal
    }

    /// The journal, mutably.
    pub fn journal_mut(&mut self) -> &mut J {
        &mut self.journal
    }

    /// The hold store.
    #[must_use]
    pub fn holds(&self) -> &H {
        &self.holds
    }

    /// The hold store, mutably (to acquire and release).
    pub fn holds_mut(&mut self) -> &mut H {
        &mut self.holds
    }

    /// How many plans are live.
    #[must_use]
    pub fn live_plans(&self) -> usize {
        self.plans.len()
    }

    fn prune(&mut self, now_ms: u64) {
        let expired: Vec<u64> = self
            .plans
            .iter()
            .filter(|(_, p)| p.expires_ms <= now_ms)
            .map(|(n, _)| *n)
            .collect();
        for n in expired {
            if let Some(p) = self.plans.remove(&n) {
                self.lapsed
                    .insert(n, (p.principal.agent, p.principal.session));
            }
        }
        while self.lapsed.len() > self.config.max_lapsed_ids {
            self.lapsed.pop_first();
        }
    }

    // ---------------------------------------------------------------- plan

    /// Checks `steps` with no effect and, if every one would apply, makes a
    /// single-use plan.
    ///
    /// # Errors
    ///
    /// A [`PlanRefusal`] with one [`Problem`] per failing step; no plan id
    /// exists for the list then.
    pub fn plan(
        &mut self,
        ctx: &Ctx<'_>,
        steps: Vec<Step>,
        guarantee: Guarantee,
    ) -> Result<PlanRecord, PlanRefusal> {
        self.prune(ctx.now_ms);
        self.shape_check(&steps, guarantee)?;
        let mine = ctx.principal.plan_scope();
        if self
            .plans
            .values()
            .filter(|p| p.principal.plan_scope() == mine)
            .count()
            >= self.config.max_plans_per_principal
            || self.plans.len() >= self.config.max_live_plans
            || self.next - self.start >= MAX_PLANS_PER_RUN
        {
            return Err(PlanRefusal::one(
                "too_many_plans",
                "too many live plans",
                "commit or let earlier plans expire, then plan again",
            ));
        }
        let record = self.build_plan(ctx, steps, guarantee)?;
        self.plans.insert(record.n, record.clone());
        Ok(record)
    }

    fn shape_check(&self, steps: &[Step], guarantee: Guarantee) -> Result<(), PlanRefusal> {
        if steps.is_empty() || steps.len() > self.config.max_steps {
            return Err(PlanRefusal::one(
                "invalid_arguments",
                &format!("a plan holds 1 to {} steps", self.config.max_steps),
                "send between one and the most steps",
            ));
        }
        if guarantee == Guarantee::Compensated {
            return Err(PlanRefusal::one(
                "guarantee_unavailable",
                "compensated is not built",
                "ask for all_or_nothing or ordered_stop",
            ));
        }
        Ok(())
    }

    /// Checks every step and builds the record, taking the next plan number;
    /// it neither counts against a cap nor enters the live table.
    fn build_plan(
        &mut self,
        ctx: &Ctx<'_>,
        steps: Vec<Step>,
        guarantee: Guarantee,
    ) -> Result<PlanRecord, PlanRefusal> {
        let mut staged = StagedMap::default();
        let mut defined: BTreeSet<String> = BTreeSet::new();
        let mut problems: Vec<Problem> = Vec::new();
        let mut planned: Vec<PlannedStep> = Vec::new();
        for (i, step) in steps.iter().enumerate() {
            let mark = problems.len();
            if step.for_each.is_some() {
                problems.push(problem(
                    Some(i),
                    "/for_each",
                    "not_supported",
                    "for_each is reserved and not built",
                    "send one step per value",
                ));
            }
            if let Some(b) = &step.bind {
                if !is_handle(b) {
                    problems.push(problem(
                        Some(i),
                        "/as",
                        "bad_handle",
                        "a handle is `$`, a letter, then letters, digits or `_`",
                        "rename it, for example `$e1`",
                    ));
                } else if defined.contains(b) {
                    problems.push(problem(
                        Some(i),
                        "/as",
                        "bad_handle",
                        &format!("{b} is defined twice"),
                        "give each step its own handle",
                    ));
                }
            }
            for (at, h) in handle_uses(step) {
                if !defined.contains(&h) {
                    problems.push(problem(
                        Some(i),
                        &at,
                        "no_such_handle",
                        &format!("{h} is not defined by an earlier step"),
                        "define it with `as` on an earlier step",
                    ));
                }
            }
            let (mut reads, mut warnings, mut no_op) = (Vec::new(), Vec::new(), false);
            if problems.len() == mark {
                match self.domain.validate(ctx, i, step, &staged) {
                    Check::WouldApply {
                        reads: r,
                        after,
                        warnings: w,
                    } => {
                        reads = r;
                        warnings = w;
                        if let Some(t) = &step.target {
                            staged.record(t.clone(), after.clone());
                        }
                        if let Some(b) = &step.bind {
                            staged.record(b.clone(), after);
                        }
                    }
                    Check::NoOp => no_op = true,
                    Check::Refused(ps) => {
                        if ps.is_empty() {
                            problems.push(problem(
                                Some(i),
                                "",
                                "invalid_arguments",
                                "the domain refused the step",
                                "check the step",
                            ));
                        }
                        for mut p in ps {
                            p.step.get_or_insert(i);
                            problems.push(p);
                        }
                    }
                }
            }
            // A handle stays defined and known to the staged view even when
            // its step was refused or did nothing, so one refusal does not
            // cascade into "unknown handle" on every later step.
            if let Some(b) = step.bind.as_ref().filter(|b| is_handle(b)) {
                if !staged.has_handle(b) {
                    staged.record(b.clone(), Some(Value::Null));
                }
                defined.insert(b.clone());
            }
            planned.push(PlannedStep {
                index: i,
                step: step.clone(),
                reads,
                no_op,
                warnings,
            });
        }
        if !problems.is_empty() {
            return Err(PlanRefusal { problems });
        }
        let batch = self.domain.validate_batch(ctx, &steps, &staged);
        if !batch.problems.is_empty() {
            return Err(PlanRefusal {
                problems: batch.problems,
            });
        }

        let digest = self.digest_of(ctx.principal, guarantee, &planned);
        self.next += 1;
        let n = self.next;
        let suggested_key = format!("p-{}", &digest[..16]);
        let record = PlanRecord {
            n,
            principal: ctx.principal.clone(),
            steps: planned,
            guarantee,
            digest,
            expires_ms: ctx.now_ms.saturating_add(self.config.plan_ttl_ms),
            next_call: json!({
                "tool": self.config.commit_tool,
                "arguments": { "plan_id": format!("pl-{n}"), "idempotency_key": suggested_key },
            }),
            suggested_key,
            warnings: batch.warnings,
        };
        Ok(record)
    }

    fn digest_of(&self, who: &Principal, guarantee: Guarantee, steps: &[PlannedStep]) -> String {
        let vocab = self.domain.vocabulary();
        let steps: Vec<Value> = steps
            .iter()
            .map(|s| {
                json!({
                    "step": serde_json::to_value(&s.step).unwrap_or(Value::Null),
                    "no_op": s.no_op,
                    "reads": s.reads.iter().map(|(t, v)| json!([t, v])).collect::<Vec<_>>(),
                })
            })
            .collect();
        let canonical = json!({
            "vocabulary": vocab,
            "agent": who.agent,
            "guarantee": guarantee,
            "steps": steps,
        });
        let mut h = Sha256::new();
        h.update(DIGEST_TAG.as_bytes());
        h.update([0]);
        // Keys are sorted here, not by serde_json's map, which keeps insertion
        // order when any crate in the build turns on `preserve_order`.
        write_canonical(&mut h, &canonical);
        let d: [u8; 32] = h.finalize().into();
        hex(&d)
    }

    // -------------------------------------------------------------- commit

    /// Commits a plan under an idempotency key, and always answers with a
    /// write-result/0.1 [`Receipt`], refusals included. See the module
    /// documentation for the order of the checks.
    pub fn commit(&mut self, ctx: &Ctx<'_>, plan_id: &str, key: &str) -> Receipt {
        self.prune(ctx.now_ms);
        let who = ctx.principal;
        if !key_ok(key, self.config.max_key_len) {
            return self.refused(
                ctx,
                plan_id,
                None,
                Refusal::new(
                    "invalid_arguments",
                    "the idempotency key is empty, too long or has a character outside A-Z a-z 0-9 . _ : -",
                    "send a key such as the suggested one",
                ),
            );
        }
        // The key first, before the plan id.
        let live = plan_number(plan_id)
            .and_then(|n| self.plans.get(&n))
            .filter(|p| p.principal.plan_scope() == who.plan_scope() && p.expires_ms > ctx.now_ms)
            .cloned();
        let status = match &live {
            Some(p) => self.index.lookup(who, key, &p.digest),
            None => self.index.lookup_bound(who, key),
        };
        match status {
            KeyStatus::Replay(r) => return self.replay(ctx, plan_id, &r),
            KeyStatus::InFlight { intent } => return self.in_progress(ctx, plan_id, intent),
            KeyStatus::Reused { .. } => {
                let mut r = Refusal::new(
                    "idempotency_key_reused",
                    "this key is bound to a different request",
                    "use a new key",
                );
                r.receipt_code = Some(Code::IdempotencyKeyReused);
                return self.refused(ctx, plan_id, live.as_ref(), r);
            }
            KeyStatus::Free => {}
        }

        let plan = match self.take(plan_id, who, ctx.now_ms) {
            Ok(p) => p,
            Err(code) => {
                let fix = if code == "plan_expired" {
                    "the plan's time passed; plan again"
                } else {
                    "no such plan: unknown, used, void after a restart or not yours; plan again"
                };
                return self.refused(
                    ctx,
                    plan_id,
                    None,
                    Refusal::new(code, "the plan cannot be committed", fix),
                );
            }
        };
        if let Err(r) = self.precheck(ctx, &plan) {
            return self.refused(ctx, plan_id, Some(&plan), r.used_up());
        }
        match self.journal.mode() {
            Mode::Ordered => self.commit_ordered(ctx, &plan, key),
            Mode::Atomic => self.commit_atomic(ctx, &plan, key),
        }
    }

    /// Plans `steps` and commits them in one call, without taking a slot in
    /// the live-plan table: the plan is built (and every step checked) as
    /// [`Engine::plan`] does, but it is never stored, so it counts against
    /// neither `max_live_plans` nor `max_plans_per_principal` and cannot be
    /// committed a second time. Its number is still taken from the run's
    /// sequence, so the receipt names a plan id (`pl-<n>`) no other plan has.
    ///
    /// The order is [`Engine::commit`]'s, with the key first: a malformed key
    /// is refused; a key already bound answers with the stored receipt (or
    /// `in_progress`) **before** the steps are looked at, whatever they are.
    /// The engine cannot tell whether the repeated request is the same one,
    /// since no plan digest exists yet: a host that must refuse a reused key
    /// compares the requests itself first, as S.A.W.'s direct path does. Then
    /// the plan is built, checked again under the same lock
    /// ([`Domain::recheck`] included), the intent journaled first, and the
    /// receipt made as for a committed plan.
    ///
    /// # Errors
    ///
    /// A [`PlanRefusal`] when the steps would not make a plan; no key is
    /// bound and nothing is written then.
    pub fn plan_and_commit(
        &mut self,
        ctx: &Ctx<'_>,
        steps: Vec<Step>,
        guarantee: Guarantee,
        key: &str,
    ) -> Result<Receipt, PlanRefusal> {
        self.prune(ctx.now_ms);
        let who = ctx.principal;
        if !key_ok(key, self.config.max_key_len) {
            return Ok(self.refused(
                ctx,
                "none",
                None,
                Refusal::new(
                    "invalid_arguments",
                    "the idempotency key is empty, too long or has a character outside A-Z a-z 0-9 . _ : -",
                    "send a key such as the suggested one",
                ),
            ));
        }
        match self.index.lookup_bound(who, key) {
            KeyStatus::Replay(r) => return Ok(self.replay(ctx, "none", &r)),
            KeyStatus::InFlight { intent } => return Ok(self.in_progress(ctx, "none", intent)),
            _ => {}
        }
        self.shape_check(&steps, guarantee)?;
        if self.next - self.start >= MAX_PLANS_PER_RUN {
            return Err(PlanRefusal::one(
                "too_many_plans",
                "too many plans this run",
                "restart the host to continue",
            ));
        }
        let plan = self.build_plan(ctx, steps, guarantee)?;
        if let Err(r) = self.precheck(ctx, &plan) {
            return Ok(self.refused(ctx, &plan.id(), Some(&plan), r.used_up()));
        }
        Ok(match self.journal.mode() {
            Mode::Ordered => self.commit_ordered(ctx, &plan, key),
            Mode::Atomic => self.commit_atomic(ctx, &plan, key),
        })
    }

    /// What `key` did for this agent, if anything: the stored receipt (with
    /// any version the store minted added), or an `in_progress` receipt for
    /// an intent with no outcome. `None` for a key never bound, or released
    /// by a refusal before any effect.
    #[must_use]
    pub fn session_query(&self, principal: &Principal, key: &str) -> Option<Value> {
        match self.index.lookup_bound(principal, key) {
            KeyStatus::Replay(r) => {
                let mut v = r.receipt.clone();
                if let Some(items) = v
                    .get_mut("mws")
                    .and_then(|m| m.get_mut("items"))
                    .and_then(Value::as_array_mut)
                {
                    for it in items {
                        let id = it.get("id").and_then(Value::as_str).map(str::to_owned);
                        if let (Some(id), Some(obj)) = (id, it.as_object_mut()) {
                            if !obj.contains_key("version") {
                                if let Some((_, ver)) = r.versions.iter().find(|(t, _)| *t == id) {
                                    obj.insert("version".into(), json!(ver));
                                }
                            }
                        }
                    }
                }
                Some(v)
            }
            KeyStatus::InFlight { intent } => {
                let ctx = Ctx {
                    principal,
                    now_ms: 0,
                };
                Some(self.in_progress(&ctx, "", intent).to_json())
            }
            _ => None,
        }
    }

    fn take(&mut self, id: &str, who: &Principal, now_ms: u64) -> Result<PlanRecord, &'static str> {
        let n = plan_number(id).ok_or("no_such_plan")?;
        let scope = (who.agent.clone(), who.session.clone());
        if self.lapsed.get(&n) == Some(&scope) {
            self.lapsed.remove(&n);
            return Err("plan_expired");
        }
        let p = self.plans.get(&n).ok_or("no_such_plan")?;
        if p.principal.plan_scope() != who.plan_scope() {
            return Err("no_such_plan");
        }
        let p = self.plans.remove(&n).ok_or("no_such_plan")?;
        if p.expires_ms <= now_ms {
            return Err("plan_expired");
        }
        Ok(p)
    }

    /// The targets a step writes that a hold can cover: its own target (if
    /// real) and every target it presents a fence for.
    fn written(step: &Step) -> BTreeSet<String> {
        let mut t: BTreeSet<String> = step.fences.keys().cloned().collect();
        t.extend(step.target.iter().filter(|t| !is_handle(t)).cloned());
        t
    }

    /// Every check that can be made before an effect: versions, the domain's
    /// own re-judging of each step ([`Domain::recheck`]), then holds.
    // Refusal is large, but it is built once per refused commit and never
    // crosses the crate boundary.
    #[allow(clippy::result_large_err)]
    fn precheck(&self, ctx: &Ctx<'_>, plan: &PlanRecord) -> Result<(), Refusal> {
        for (target, want) in plan.reads() {
            let current = self.domain.current_version(&target);
            if current.as_ref() != Some(&want) {
                return Err(Refusal::conflict(&target, current.as_ref(), None));
            }
        }
        for s in &plan.steps {
            if let Err(p) = self.domain.recheck(ctx, s) {
                let mut r = Refusal::from_problem(&p);
                r.step = r.step.or(Some(s.index));
                r.conflict = p.code == "version_conflict";
                return Err(r);
            }
        }
        for s in plan.steps.iter().filter(|s| !s.no_op) {
            if self.domain.only_tightens(&s.step) {
                continue;
            }
            for t in Self::written(&s.step) {
                let fence = s.step.fences.get(&t).copied();
                match self.holds.check(ctx.principal, &t, fence, ctx.now_ms) {
                    Ok(()) => {}
                    Err(HoldRefusal::Locked { held_by }) => {
                        let mut r = Refusal::locked(&t, held_by.as_deref());
                        r.step = Some(s.index);
                        return Err(r);
                    }
                    Err(_) => return Err(Refusal::journal_unavailable()),
                }
            }
        }
        Ok(())
    }

    // ------------------------------------------------------------ receipts

    fn ext(&self, ctx: &Ctx<'_>, plan_id: &str, refusal: Option<Value>) -> Option<(String, Value)> {
        let mut m = Map::new();
        m.insert("at_ms".into(), json!(ctx.now_ms));
        m.insert("plan_id".into(), json!(plan_id));
        if let Some(r) = refusal {
            m.insert("refusal".into(), r);
        }
        Some(("engine".to_owned(), Value::Object(m)))
    }

    fn base_input(
        &self,
        ctx: &Ctx<'_>,
        plan_id: &str,
        plan: Option<&PlanRecord>,
        situation: Situation,
        items: Vec<Item>,
    ) -> ReceiptInput {
        ReceiptInput {
            operation: self.config.commit_tool.clone(),
            situation,
            object: ObjectRef {
                kind: "plan".to_owned(),
                id: plan_id.to_owned(),
                scope: format!("{}/{}", ctx.principal.agent, ctx.principal.session),
            },
            changed: Vec::new(),
            items,
            guarantee: plan.map_or(Guarantee::AllOrNothing, |p| p.guarantee),
            values: Vec::new(),
            journal: None,
            handles: BTreeMap::new(),
            principal: ctx.principal.clone(),
            ext: self.ext(ctx, plan_id, None),
        }
    }

    fn items_of(plan: &PlanRecord, outcome: ItemOutcome) -> Vec<Item> {
        plan.steps
            .iter()
            .map(|s| Item {
                index: s.index,
                step: s.step.kind.clone(),
                id: None,
                version: None,
                outcome,
                code: None,
                before: None,
            })
            .collect()
    }

    /// A receipt for a refusal before any effect. Never fails: if the table
    /// rejects the input, the minimal refusal is built instead.
    fn refused(
        &self,
        ctx: &Ctx<'_>,
        plan_id: &str,
        plan: Option<&PlanRecord>,
        r: Refusal,
    ) -> Receipt {
        let mut detail = Map::new();
        detail.insert("code".into(), json!(r.code));
        detail.insert("message".into(), json!(r.message));
        detail.insert("fix".into(), json!(r.fix));
        detail.insert("step".into(), json!(r.step));
        detail.insert("at".into(), json!(r.at));
        for (k, v) in r.extra {
            detail.insert(k.into(), v);
        }
        let items = plan.map_or_else(Vec::new, |p| Self::items_of(p, ItemOutcome::NotApplied));
        let mut input = self.base_input(
            ctx,
            plan_id,
            plan,
            Situation::Refused {
                conflict: r.conflict,
                code: r.receipt_code,
            },
            items,
        );
        input.ext = self.ext(ctx, plan_id, Some(Value::Object(detail)));
        Receipt::new(input.clone()).unwrap_or_else(|_| {
            input.items.clear();
            input.guarantee = Guarantee::AllOrNothing;
            input.ext = self.ext(ctx, plan_id, Some(json!({"code": "internal"})));
            // The minimal refusal always fits the table.
            Receipt::new(input).unwrap_or_else(|e| unreachable_receipt(&e))
        })
    }

    fn replay(&self, ctx: &Ctx<'_>, plan_id: &str, r: &Replay) -> Receipt {
        let Some((mut input, original)) = input_from_json(&r.receipt, &r.versions) else {
            return self.refused(
                ctx,
                plan_id,
                None,
                Refusal::new(
                    "replay_unavailable",
                    "the first receipt of this key cannot be shown again",
                    "ask session_query for the key",
                ),
            );
        };
        let at = input
            .ext
            .as_ref()
            .and_then(|(_, e)| e.get("at_ms"))
            .and_then(Value::as_u64)
            .map_or_else(|| "an earlier call".to_owned(), |ms| format!("{ms} ms"));
        input.situation = Situation::Replay {
            original_at: at,
            original: Box::new(original),
        };
        match Receipt::new(input) {
            Ok(rc) => rc,
            Err(_) => self.refused(
                ctx,
                plan_id,
                None,
                Refusal::new(
                    "replay_unavailable",
                    "the first receipt of this key cannot be shown again",
                    "ask session_query for the key",
                ),
            ),
        }
    }

    fn in_progress(&self, ctx: &Ctx<'_>, plan_id: &str, intent: u64) -> Receipt {
        let mut input = self.base_input(ctx, plan_id, None, Situation::InProgress, Vec::new());
        input.journal = Some(ReceiptJournal {
            entry: format!("jr-{intent}"),
            sha256: String::new(),
        });
        Receipt::new(input).unwrap_or_else(|_| {
            self.refused(
                ctx,
                plan_id,
                None,
                Refusal::new(
                    "in_progress",
                    "the key's steps are running",
                    "retry with the same key",
                ),
            )
        })
    }

    // ------------------------------------------------------- ordered mode

    fn intent_for(
        &mut self,
        ctx: &Ctx<'_>,
        plan: &PlanRecord,
        key: &str,
        steps: Vec<Value>,
    ) -> Intent {
        let meta = self.hook.intent_meta(ctx, plan);
        Intent {
            principal: ctx.principal.clone(),
            idempotency_key: key.to_owned(),
            request_digest: plan.digest.clone(),
            plan_id: Some(plan.id()),
            steps,
            at_ms: ctx.now_ms,
            meta,
        }
    }

    fn commit_ordered(&mut self, ctx: &Ctx<'_>, plan: &PlanRecord, key: &str) -> Receipt {
        let pid = plan.id();
        let steps_json: Vec<Value> = plan
            .steps
            .iter()
            .map(|s| serde_json::to_value(&s.step).unwrap_or(Value::Null))
            .collect();
        let intent = self.intent_for(ctx, plan, key, steps_json);
        let seq = match self.journal.append_intent(&intent) {
            Ok(seq) => seq,
            Err(_) => return self.refused(ctx, &pid, Some(plan), Refusal::journal_unavailable()),
        };
        self.index.apply(&Record::Intent(seq, intent.clone()));
        let entry = ReceiptJournal {
            entry: format!("jr-{seq}"),
            sha256: self
                .journal
                .entry_hash_hex(seq)
                .unwrap_or_else(|| sha_hex(&serde_json::to_vec(&intent).unwrap_or_default())),
        };

        let mut items = Self::items_of(plan, ItemOutcome::NotAttempted);
        let mut before: Vec<Option<Value>> = vec![None; plan.steps.len()];
        let mut handles: BTreeMap<String, String> = BTreeMap::new();
        let mut changed: Vec<String> = Vec::new();
        let mut failure: Option<(usize, Problem)> = None;
        let mut landed_steps: Vec<LandedStep> = Vec::new();
        for ps in &plan.steps {
            let i = ps.index;
            if ps.no_op {
                items[i].outcome = ItemOutcome::Applied;
                continue;
            }
            let resolved = match resolve(&ps.step, &handles) {
                Ok(step) => Resolved { index: i, step },
                Err(h) => {
                    failure = Some((i, unresolved(i, &h)));
                    break;
                }
            };
            if let Err(p) = self.hook.before_step(ctx, &resolved) {
                failure = Some((i, p));
                break;
            }
            match self.domain.apply(ctx, &resolved) {
                Ok(a) => {
                    self.land(
                        ctx,
                        &resolved,
                        &a,
                        &mut items[i],
                        &mut handles,
                        &mut changed,
                    );
                    let mut step = resolved.step.clone();
                    if step.target.is_none() {
                        step.target.clone_from(&a.target);
                    }
                    landed_steps.push(LandedStep {
                        index: i,
                        step,
                        after: a.version.clone(),
                    });
                    before[i] = a.before;
                }
                Err(p) => {
                    failure = Some((i, p));
                    break;
                }
            }
        }

        let landed = items
            .iter()
            .zip(&plan.steps)
            .filter(|(it, ps)| it.outcome == ItemOutcome::Applied && !ps.no_op)
            .count();
        let mut detail: Option<Value> = None;
        let mut situation = Situation::Applied;
        if let Some((f, p)) = &failure {
            detail = Some(json!({
                "code": p.code, "message": p.message, "fix": p.fix, "step": f, "at": p.at,
            }));
            if landed == 0 {
                // Nothing took effect: every step is not_applied or not
                // attempted, and the key is released by the outcome.
                for (it, ps) in items.iter_mut().zip(&plan.steps) {
                    if ps.no_op {
                        it.outcome = ItemOutcome::NotApplied;
                    }
                }
                items[*f].outcome = ItemOutcome::NotApplied;
                changed.clear();
                situation = Situation::Refused {
                    conflict: false,
                    code: None,
                };
            } else if plan.guarantee == Guarantee::OrderedStop {
                items[*f].outcome = ItemOutcome::NotApplied;
                if !items
                    .iter()
                    .any(|it| it.outcome == ItemOutcome::NotAttempted)
                {
                    // The failing step was the last: the receipt needs a
                    // step not attempted to say the list stopped.
                    items[*f].outcome = ItemOutcome::NotAttempted;
                }
                situation = Situation::Partial;
            } else {
                // all_or_nothing, and an effect landed before the failure:
                // put the landed steps back, newest first, as S.A.W. does.
                items[*f].outcome = ItemOutcome::NotApplied;
                let result = self.put_back(ctx, &landed_steps, &before);
                let (done, culprit) = match &result {
                    PutBack::Done(d) => (d.clone(), None),
                    PutBack::NoInverse(at) => (Vec::new(), Some((*at, "no_inverse", None))),
                    PutBack::Failed { at, done, problem } => {
                        (done.clone(), Some((*at, "inverse_failed", Some(problem))))
                    }
                };
                for i in &done {
                    items[*i].outcome = ItemOutcome::NotApplied;
                    items[*i].code = Some(Code::RolledBack);
                }
                if culprit.is_none() {
                    for (it, ps) in items.iter_mut().zip(&plan.steps) {
                        if ps.no_op {
                            it.outcome = ItemOutcome::NotApplied;
                        }
                    }
                    changed.clear();
                    situation = Situation::RolledBack;
                    if let Some(Value::Object(m)) = &mut detail {
                        m.insert(
                            "put_back".into(),
                            json!({"result": "rolled_back", "steps": done}),
                        );
                    }
                } else {
                    for it in &mut items {
                        if it.outcome == ItemOutcome::Applied {
                            it.outcome = ItemOutcome::Unknown;
                        }
                    }
                    changed = items
                        .iter()
                        .filter(|it| it.outcome == ItemOutcome::Unknown)
                        .filter_map(|it| it.id.as_ref())
                        .map(|id| format!("/{}", escape(id)))
                        .collect();
                    situation = Situation::Unknown;
                    if let (Some((at, why, problem)), Some(Value::Object(m))) =
                        (culprit, &mut detail)
                    {
                        let mut pb = json!({
                            "result": "unknown", "step": at, "reason": why, "steps": done,
                        });
                        if let Some(p) = problem {
                            pb["code"] = json!(p.code);
                            pb["message"] = json!(p.message);
                        }
                        m.insert("put_back".into(), pb);
                    }
                }
            }
        }

        let mut input = self.base_input(ctx, &pid, Some(plan), situation, items);
        input.changed = changed;
        input.handles = handles;
        input.journal = Some(entry);
        input.ext = self.ext(ctx, &pid, detail);
        let receipt = Receipt::new(input.clone());
        let receipt = match receipt {
            Ok(r) => r,
            Err(_) => return self.unknown_unsealed(ctx, plan, input),
        };
        let outcome = Outcome {
            intent: Some(seq),
            receipt: receipt.to_json(),
            before,
        };
        match self.journal.append_outcome(&outcome) {
            Ok(oseq) => {
                self.index.apply(&Record::Outcome(oseq, outcome));
                receipt
            }
            // The journal does not say how it ended, so it is not a clean
            // outcome: Applied or Partial becomes unknown.
            Err(_) => self.unknown_unsealed(ctx, plan, input),
        }
    }

    /// Puts the landed steps back, newest first. Every inverse is asked for
    /// before the first is applied, so a step with none leaves everything as
    /// it is. An inverse that fails stops the put-back: what is not put back
    /// is not known to be, and the caller reports it as `unknown`.
    fn put_back(
        &mut self,
        ctx: &Ctx<'_>,
        landed: &[LandedStep],
        before: &[Option<Value>],
    ) -> PutBack {
        let mut inverses: Vec<Step> = Vec::new();
        for l in landed.iter().rev() {
            let b = before.get(l.index).and_then(Option::as_ref);
            match self.domain.inverse(&l.step, b, l.after.as_ref()) {
                Some(inv) => inverses.push(inv),
                None => return PutBack::NoInverse(l.index),
            }
        }
        let mut done: Vec<usize> = Vec::new();
        for (l, inv) in landed.iter().rev().zip(inverses) {
            let resolved = Resolved {
                index: l.index,
                step: inv,
            };
            match self.domain.apply(ctx, &resolved) {
                Ok(a) => {
                    self.hook.after_step(ctx, &resolved, &a.summary);
                    done.push(l.index);
                }
                Err(problem) => {
                    return PutBack::Failed {
                        at: l.index,
                        done,
                        problem,
                    }
                }
            }
        }
        PutBack::Done(done)
    }

    /// Builds the unknown receipt for an ordered commit whose outcome could
    /// not be sealed (or whose receipt did not fit the table).
    fn unknown_unsealed(
        &self,
        ctx: &Ctx<'_>,
        plan: &PlanRecord,
        mut input: ReceiptInput,
    ) -> Receipt {
        if matches!(input.situation, Situation::Refused { .. }) {
            return self.refused(ctx, &plan.id(), Some(plan), Refusal::journal_unavailable());
        }
        for it in &mut input.items {
            // A put-back the journal cannot back is no more known than the
            // steps it undid.
            if it.outcome == ItemOutcome::Applied || it.code == Some(Code::RolledBack) {
                it.outcome = ItemOutcome::Unknown;
                it.code = None;
            }
        }
        if !input
            .items
            .iter()
            .any(|it| it.outcome == ItemOutcome::Unknown)
        {
            if let Some(it) = input
                .items
                .iter_mut()
                .find(|it| it.outcome != ItemOutcome::NotAttempted)
            {
                it.outcome = ItemOutcome::Unknown;
            }
        }
        input.situation = Situation::Unknown;
        Receipt::new(input).unwrap_or_else(|_| {
            self.refused(ctx, &plan.id(), Some(plan), Refusal::journal_unavailable())
        })
    }

    /// Records one applied step in its item, the handles and `changed`.
    fn land(
        &mut self,
        ctx: &Ctx<'_>,
        resolved: &Resolved,
        a: &Applied,
        item: &mut Item,
        handles: &mut BTreeMap<String, String>,
        changed: &mut Vec<String>,
    ) {
        item.outcome = ItemOutcome::Applied;
        item.id = a.target.clone();
        item.version = a.version.as_ref().map(|v| v.0.clone());
        item.before = a.before.clone();
        if let Some(t) = &a.target {
            changed.push(format!("/{}", escape(t)));
            if let Some(b) = &resolved.step.bind {
                handles.insert(b.clone(), t.clone());
            }
        }
        self.hook.after_step(ctx, resolved, &a.summary);
    }

    // -------------------------------------------------------- atomic mode

    /// Prepares every step, in order, no-ops included.
    fn prepare_all(&mut self, ctx: &Ctx<'_>, plan: &PlanRecord) -> Result<PreparedBatch, Problem> {
        let mut staged = StagedMap::default();
        let mut handles: BTreeMap<String, String> = BTreeMap::new();
        let mut prepared: Vec<Prepared> = Vec::new();
        let mut resolved_all: Vec<Resolved> = Vec::new();
        for ps in &plan.steps {
            let i = ps.index;
            let resolved = match resolve(&ps.step, &handles) {
                Ok(step) => Resolved { index: i, step },
                Err(h) => return Err(unresolved(i, &h)),
            };
            self.hook.before_step(ctx, &resolved)?;
            let p = self.domain.prepare(ctx, &resolved, &prepared, &staged)?;
            if let Some(t) = &p.target {
                staged.record(t.clone(), p.after.clone());
                if let Some(b) = &resolved.step.bind {
                    handles.insert(b.clone(), t.clone());
                }
            }
            if let Some(b) = &resolved.step.bind {
                staged.record(b.clone(), p.after.clone());
            }
            self.hook.after_step(ctx, &resolved, &p.summary);
            prepared.push(p);
            resolved_all.push(resolved);
        }
        Ok((prepared, resolved_all, handles))
    }

    #[allow(clippy::result_large_err)] // as for `precheck`
    fn batch_for(
        &mut self,
        ctx: &Ctx<'_>,
        plan: &PlanRecord,
        key: &str,
        prepared: &[Prepared],
        resolved: &[Resolved],
        handles: &BTreeMap<String, String>,
    ) -> Result<(AtomicBatch, ReceiptInput), Refusal> {
        let pid = plan.id();
        let steps_json: Vec<Value> = resolved
            .iter()
            .map(|r| serde_json::to_value(&r.step).unwrap_or(Value::Null))
            .collect();
        let intent = self.intent_for(ctx, plan, key, steps_json);
        let items: Vec<Item> = prepared
            .iter()
            .zip(&plan.steps)
            .map(|(p, ps)| Item {
                index: ps.index,
                step: ps.step.kind.clone(),
                id: p.target.clone(),
                version: p.version.as_ref().map(|v| v.0.clone()),
                outcome: ItemOutcome::Applied,
                code: None,
                before: p.before.clone(),
            })
            .collect();
        // Target -> (fence presented, every write to it only tightens).
        let mut fences: BTreeMap<String, (Option<Fence>, bool)> = BTreeMap::new();
        for ((p, r), ps) in prepared.iter().zip(resolved).zip(&plan.steps) {
            if ps.no_op {
                continue;
            }
            let tightens = self.domain.only_tightens(&r.step);
            let mut targets = Self::written(&r.step);
            targets.extend(p.target.iter().cloned());
            for t in targets {
                let presented = r.step.fences.get(&t).copied();
                let e = fences.entry(t).or_insert((None, true));
                if e.0.is_none() {
                    e.0 = presented;
                }
                e.1 &= tightens;
            }
        }
        let mut input = self.base_input(ctx, &pid, Some(plan), Situation::Applied, items);
        input.changed = prepared
            .iter()
            .filter_map(|p| p.target.as_ref())
            .map(|t| format!("/{}", escape(t)))
            .collect();
        input.handles = handles.clone();
        input.journal = Some(ReceiptJournal {
            entry: format!(
                "jr-{}",
                &sha_hex(&serde_json::to_vec(&intent).unwrap_or_default())[..16]
            ),
            sha256: sha_hex(&serde_json::to_vec(&intent).unwrap_or_default()),
        });
        // A receipt that cannot be built is refused before anything is
        // journaled, never stored as a null outcome.
        let receipt_json = Receipt::new(input.clone())
            .map_err(|_| Refusal::journal_unavailable())?
            .to_json();
        let batch = AtomicBatch {
            effects: prepared.iter().map(|p| p.records.clone()).collect(),
            outcome: Outcome {
                intent: None,
                receipt: receipt_json,
                before: prepared.iter().map(|p| p.before.clone()).collect(),
            },
            expect: Expect {
                principal: ctx.principal.clone(),
                now_ms: ctx.now_ms,
                versions: plan.reads(),
                fences: fences
                    .into_iter()
                    .map(|(target, (presented, tightens))| FenceExpect {
                        target,
                        presented,
                        tightens,
                    })
                    .collect(),
            },
            intent,
        };
        Ok((batch, input))
    }

    fn commit_atomic(&mut self, ctx: &Ctx<'_>, plan: &PlanRecord, key: &str) -> Receipt {
        let pid = plan.id();
        let mut attempt = 0;
        loop {
            attempt += 1;
            let (prepared, resolved, handles) = match self.prepare_all(ctx, plan) {
                Ok(x) => x,
                Err(p) => {
                    return self.refused(ctx, &pid, Some(plan), Refusal::from_problem(&p));
                }
            };
            let (batch, input) =
                match self.batch_for(ctx, plan, key, &prepared, &resolved, &handles) {
                    Ok(x) => x,
                    Err(r) => return self.refused(ctx, &pid, Some(plan), r),
                };
            match self.journal.commit_atomic(&batch) {
                Ok(res) => {
                    let applied = self.index.apply(&Record::Atomic(
                        res.seq,
                        batch.intent.clone(),
                        batch.outcome.clone(),
                        res.versions.clone(),
                    ));
                    if !applied {
                        self.bind_or_rebuild(&batch.intent);
                    }
                    let mut input = input;
                    for it in &mut input.items {
                        if let (None, Some(id)) = (&it.version, &it.id) {
                            it.version = res
                                .versions
                                .iter()
                                .find(|(t, _)| t == id)
                                .map(|(_, v)| v.0.clone());
                        }
                    }
                    // The batch has landed: never answer "nothing changed".
                    // The same input built a receipt before the append; only
                    // the minted versions were added since, so failing now
                    // falls back to the stored one, then to an unknown one.
                    return match Receipt::new(input.clone()) {
                        Ok(r) => r,
                        Err(e) => self.unknown_receipt(
                            ctx,
                            plan,
                            input,
                            &format!("the batch landed but its receipt was rejected: {e}"),
                        ),
                    };
                }
                Err(JournalError::IdTaken { target }) if attempt == 1 => {
                    let _ = target;
                }
                Err(JournalError::IdTaken { target }) => {
                    let mut r = Refusal::new(
                        "id_taken",
                        &format!("{target} was taken by another writer, twice"),
                        "plan again",
                    );
                    r.conflict = true;
                    r.extra = vec![("target", json!(target))];
                    return self.refused(ctx, &pid, Some(plan), r);
                }
                Err(JournalError::Conflict {
                    target,
                    current,
                    changed_by,
                }) => {
                    let r = Refusal::conflict(&target, current.as_ref(), changed_by.as_deref())
                        .used_up();
                    return self.refused(ctx, &pid, Some(plan), r);
                }
                Err(JournalError::Fenced { target, held_by }) => {
                    let r = Refusal::locked(&target, held_by.as_deref()).used_up();
                    return self.refused(ctx, &pid, Some(plan), r);
                }
                Err(JournalError::Refused {
                    target,
                    code,
                    message,
                }) => {
                    let mut r = Refusal::new(
                        &code,
                        &message,
                        "change the request; planning it again gives the same answer",
                    );
                    r.extra = vec![("target", json!(target))];
                    return self.refused(ctx, &pid, Some(plan), r);
                }
                Err(JournalError::Unknown(why)) => {
                    return self.unknown_atomic(ctx, plan, &batch.intent, input, &why);
                }
                Err(_) => {
                    return self.refused(ctx, &pid, Some(plan), Refusal::journal_unavailable());
                }
            }
        }
    }

    /// The store failed before saying whether the append is durable: never
    /// retried. The index is read again from the journal when it can be.
    fn unknown_atomic(
        &mut self,
        ctx: &Ctx<'_>,
        plan: &PlanRecord,
        intent: &Intent,
        input: ReceiptInput,
        why: &str,
    ) -> Receipt {
        self.bind_or_rebuild(intent);
        self.unknown_receipt(ctx, plan, input, why)
    }

    /// Reads the index again from the journal. If that fails, binds the
    /// intent's key as in flight, so a batch that may have landed is never
    /// answered as free (a retry gets `in_progress` until a rebuild works).
    fn bind_or_rebuild(&mut self, intent: &Intent) {
        match IdempotencyIndex::rebuild(&self.journal) {
            Ok(index) => self.index = index,
            Err(_) => {
                // No sequence was returned; the open entry is never settled
                // by an outcome, only replaced by a later rebuild.
                let _ = self.index.apply(&Record::Intent(Seq::MAX, intent.clone()));
            }
        }
    }

    /// The receipt for a commit whose outcome is not known: every item
    /// `unknown`.
    fn unknown_receipt(
        &self,
        ctx: &Ctx<'_>,
        plan: &PlanRecord,
        mut input: ReceiptInput,
        why: &str,
    ) -> Receipt {
        for it in &mut input.items {
            it.outcome = ItemOutcome::Unknown;
        }
        input.situation = Situation::Unknown;
        input.ext = self.ext(
            ctx,
            &plan.id(),
            Some(json!({
                "code": "outcome_unknown", "message": why,
                "fix": "look the idempotency key up before doing anything else",
                "step": null, "at": "",
            })),
        );
        Receipt::new(input).unwrap_or_else(|_| {
            self.refused(ctx, &plan.id(), Some(plan), Refusal::journal_unavailable())
        })
    }
}

/// Feeds `v` to the hash as JSON with every object's keys sorted, whatever
/// order the map keeps them in.
fn write_canonical(h: &mut Sha256, v: &Value) {
    match v {
        Value::Object(m) => {
            let mut keys: Vec<&String> = m.keys().collect();
            keys.sort();
            h.update(b"{");
            for (i, k) in keys.into_iter().enumerate() {
                if i > 0 {
                    h.update(b",");
                }
                h.update(serde_json::to_vec(k).unwrap_or_default());
                h.update(b":");
                write_canonical(h, &m[k.as_str()]);
            }
            h.update(b"}");
        }
        Value::Array(a) => {
            h.update(b"[");
            for (i, x) in a.iter().enumerate() {
                if i > 0 {
                    h.update(b",");
                }
                write_canonical(h, x);
            }
            h.update(b"]");
        }
        other => h.update(serde_json::to_vec(other).unwrap_or_default()),
    }
}

/// Each step prepared, each step resolved, and the batch's handles.
type PreparedBatch = (Vec<Prepared>, Vec<Resolved>, BTreeMap<String, String>);

fn unreachable_receipt(e: &crate::receipt::ReceiptError) -> ! {
    // The minimal refusal (no items, no changes, no journal) is a row of the
    // table by construction; reaching this is a bug in this module.
    panic!("the engine's minimal refusal receipt was rejected: {e}")
}

#[cfg(test)]
mod tests;
