//! [`SawDomain`]: S.A.W.'s kinds as an [`mws_engine::domain::Domain`].
//!
//! Nothing here classifies a step twice. Each step is judged by
//! [`super::check::check_step`] over a [`UnitView`] built from [`SawFacts`]
//! and the domain's own [`Lane`]; the effect of every kind is
//! [`Lane::run`]. What the engine adds is mapped, not re-derived:
//!
//! - what a step relies on (`relies_on`) becomes an engine *read*: a subject
//!   and a [`Version`]. The subject carries the principal and the kind of
//!   fact (`agent-1:rd:rd-3`, `agent-1:hold:T-1`), because
//!   [`Domain::current_version`] is asked with the subject alone;
//! - the principal's latch is a read of its own, `<principal>:latch:-`, whose
//!   version is the [`LatchStamp`]. A trip after the plan was made changes it,
//!   so the commit's re-check finds a conflict and the plan is used up, as
//!   `invoke_safe`'s revalidation does (`oracle_direct_stale_used_up_...`).

use std::sync::Arc;

use mws_engine::domain::{
    Applied, BatchCheck, Check, Ctx, Domain, Problem, Resolved, Staged, Vocabulary,
};
use mws_engine::engine::PlannedStep;
use mws_engine::hold::Hold;
use mws_engine::step::Step;
use mws_engine::version::Version;
use sawbones_policy::ops::OpKind;
use sawbones_reading::UtcNanos;
use serde_json::{json, Value};

use super::check::{self, HoldInfo, LatchStamp, OpRequest, StepVerdict, UnitView, VOCAB_VERSION};
use super::holds::SawHolds;
use super::lane::{Landed, Lane, NoteLog, Undo};
use crate::capture;
use crate::journal::Principal as SawPrincipal;
use crate::operator::{NodeInfo, Seen};

/// The kind of the step the engine's put-back applies to take back a landed
/// step ([`Domain::inverse`]). It is never planned or validated.
pub const UNDO_KIND: &str = "saw.undo";

/// What the engine path reads of the S.A.W. besides its own holds and notes.
///
/// The daemon implements it once, over the instruments, each principal's
/// latch and store, and the journal. It is
/// not made per call: the engine lives for the whole run and serves every
/// principal, so each question names the principal.
pub trait SawFacts: Send + Sync {
    /// The principal's latch now (state, what tripped it last, the turn).
    fn latch_stamp(&self, who: &SawPrincipal) -> LatchStamp;
    /// Whether an instrument with this id is enrolled.
    fn instrument_enrolled(&self, id: &str) -> bool;
    /// Whether the instrument was detached by a reload.
    fn instrument_detached(&self, _id: &str) -> bool {
        false
    }
    /// The content version of a stored reading (`rd-N`) the principal may see.
    fn handle_version(&self, who: &SawPrincipal, handle: &str) -> Option<String>;
    /// Whether the journal holds an intent of unknown outcome on `target`.
    fn outcome_unknown(&self, _target: &str) -> bool {
        false
    }
    /// What the host does after a step landed (the latch's trip after a step
    /// that brings outside content in). The default does nothing.
    fn after_step(&self, _who: &SawPrincipal, _kind: Option<OpKind>, _summary: &str) {}
    /// The node `name` for `operator.request`: the owner's signed statement
    /// and the meter's state now. `None`: there is no such node.
    fn node(&self, _name: &str) -> Option<NodeInfo> {
        None
    }
    /// One look at `source` now, the baseline a request is judged from.
    fn seen(&self, _source: &str) -> Option<Seen> {
        None
    }
    /// Reads `capture.start`'s arguments for instrument `target` against the
    /// S.A.W.
    ///
    /// # Errors
    ///
    /// The refusal, when the S.A.W. keeps no captures or the arguments fail.
    fn capture_spec(
        &self,
        _target: &str,
        _args: &serde_json::Map<String, Value>,
    ) -> Result<capture::Spec, capture::Refusal> {
        Err(capture::Refusal {
            code: "not_in_this_phase",
            reason: "this S.A.W. keeps no captures here",
        })
    }
    /// The host's time.
    fn now(&self) -> UtcNanos {
        UtcNanos::from_unix_nanos(0)
    }
}

/// The word the digest and the re-check use for a latch stamp.
#[must_use]
pub fn latch_word(s: LatchStamp) -> String {
    format!("latch:{}:{}:{}", u8::from(s.clear), s.by, s.turn)
}

/// The kinds the engine path has an effect for: every kind but
/// `timemark.add`, which is planned and has no effect built yet (a commit
/// that holds one is refused before any effect, `not_in_this_phase`).
#[must_use]
pub const fn kind_is_served(kind: OpKind) -> bool {
    !matches!(kind, OpKind::TimemarkAdd)
}

/// S.A.W.'s kinds over the engine's [`Domain`] trait.
pub struct SawDomain {
    facts: Arc<dyn SawFacts>,
    lane: Lane,
    /// The holds a release took in the last commits, to put back if the list
    /// is rolled back. A list has at most 64 steps, so 64 are kept.
    released: Vec<Hold>,
}

impl std::fmt::Debug for SawDomain {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("SawDomain")
            .field("lane", &self.lane)
            .finish_non_exhaustive()
    }
}

/// The planner's [`UnitView`] over the facts and the domain's holds.
struct View<'a> {
    facts: &'a dyn SawFacts,
    lane: &'a Lane,
}

impl UnitView for View<'_> {
    fn latch_clear(&self, who: &SawPrincipal) -> bool {
        self.facts.latch_stamp(who).clear
    }
    fn latch_stamp(&self, who: &SawPrincipal) -> LatchStamp {
        self.facts.latch_stamp(who)
    }
    fn instrument_enrolled(&self, id: &str) -> bool {
        self.facts.instrument_enrolled(id)
    }
    fn instrument_detached(&self, id: &str) -> bool {
        self.facts.instrument_detached(id)
    }
    fn handle_version(&self, who: &SawPrincipal, handle: &str) -> Option<String> {
        self.facts.handle_version(who, handle)
    }
    fn hold_on(&self, instrument: &str) -> Option<HoldInfo> {
        self.lane.holds.on(instrument)
    }
    fn hold(&self, id: &str) -> Option<HoldInfo> {
        self.lane.holds.get(id)
    }
    fn outcome_unknown(&self, target: &str) -> bool {
        self.facts.outcome_unknown(target)
    }
    fn node(&self, name: &str) -> Option<NodeInfo> {
        self.facts.node(name)
    }
    fn capture_spec(
        &self,
        target: &str,
        args: &serde_json::Map<String, Value>,
    ) -> Result<capture::Spec, capture::Refusal> {
        self.facts.capture_spec(target, args)
    }
    fn capture_on(&self, instrument: &str) -> Option<capture::JobInfo> {
        self.lane.captures.on(instrument)
    }
    fn capture_job(&self, id: &str) -> Option<capture::JobInfo> {
        self.lane.captures.job(id)
    }
}

fn problem(index: Option<usize>, code: &str, message: &str, fix: &str) -> Problem {
    Problem {
        step: index,
        at: String::new(),
        code: code.to_owned(),
        message: message.to_owned(),
        fix: fix.to_owned(),
    }
}

fn refused(index: usize, code: &str, fix: &str) -> Check {
    Check::Refused(vec![problem(
        Some(index),
        code,
        &format!("the step would be refused ({code})"),
        fix,
    )])
}

/// The refusal for a plan whose highest step is not in the safe lane: the
/// code and the name of the tool that takes it (#449).
#[must_use]
pub(crate) fn lane_refusal(
    lane: sawbones_policy::ops::Lane,
) -> Option<(&'static str, &'static str)> {
    (lane != sawbones_policy::ops::Lane::Safe).then(|| ("wrong_tool", lane.tool()))
}

/// The planner's request for an engine step.
#[must_use]
pub fn op_request(step: &Step) -> OpRequest {
    OpRequest {
        op: step.kind.clone(),
        target: step.target.clone().unwrap_or_default(),
        args: step.args.clone(),
        if_version: step.if_version.as_ref().map(|v| v.0.clone()),
    }
}

/// What kind of fact a `relies_on` value is.
fn fact_kind(value: &str) -> &'static str {
    if value.starts_with("hold:") {
        "hold"
    } else if value.starts_with("capture:") {
        "capture"
    } else if value.starts_with("job:") {
        "job"
    } else {
        "rd"
    }
}

fn subject(who: &SawPrincipal, kind: &str, target: &str) -> String {
    format!("{}:{kind}:{target}", who.as_str())
}

/// The subject of a principal's latch read.
#[must_use]
pub fn latch_subject(who: &SawPrincipal) -> String {
    subject(who, "latch", "-")
}

impl SawDomain {
    /// A domain with an empty lane over `facts`; job handles start above
    /// `job_start`. `holds` is the engine's hold store (the same one the
    /// engine is built with).
    #[must_use]
    pub fn new(facts: Arc<dyn SawFacts>, job_start: u64, holds: SawHolds) -> Self {
        Self {
            facts,
            lane: Lane::new(job_start, holds),
            released: Vec::new(),
        }
    }

    /// The holds (`hd-N`).
    #[must_use]
    pub fn holds(&self) -> &SawHolds {
        &self.lane.holds
    }

    /// The unit log (`nt-N`).
    #[must_use]
    pub fn notes(&self) -> &NoteLog {
        &self.lane.notes
    }

    /// The holds, the notes, the requests and the captures.
    #[must_use]
    pub fn lane(&self) -> &Lane {
        &self.lane
    }

    /// The lane, to change it (the daemon's tick).
    pub fn lane_mut(&mut self) -> &mut Lane {
        &mut self.lane
    }

    /// Every step of `ops` judged as it is now (what `plan` reports for a
    /// refused list), in the caller's order.
    pub(crate) fn verdicts(
        &self,
        who: &SawPrincipal,
        ops: &[OpRequest],
    ) -> Vec<check::PlannedStep> {
        check::verdicts(ops, who, &self.view())
    }

    fn view(&self) -> View<'_> {
        View {
            facts: &*self.facts,
            lane: &self.lane,
        }
    }
}

/// What a landed step left, as the journaled `before` the put-back reads.
fn undo_json(undo: &Undo) -> Option<Value> {
    match undo {
        Undo::None => None,
        Undo::ReleaseHold(id) => Some(json!({ "undo": "release_hold", "id": id })),
        Undo::RestoreHold(h) => {
            Some(json!({ "undo": "restore_hold", "id": h.id, "instrument": h.instrument }))
        }
        Undo::RemoveNote(id) => Some(json!({ "undo": "remove_note", "id": id })),
        Undo::CancelJob(id) => Some(json!({ "undo": "cancel_job", "id": id })),
        Undo::CancelCapture(id) => Some(json!({ "undo": "cancel_capture", "id": id })),
    }
}

fn undo_step(how: &str, id: &str, instrument: Option<&str>) -> Step {
    let mut args = serde_json::Map::new();
    args.insert("how".into(), json!(how));
    if let Some(i) = instrument {
        args.insert("instrument".into(), json!(i));
    }
    Step {
        kind: UNDO_KIND.to_owned(),
        target: Some(id.to_owned()),
        args,
        if_version: None,
        bind: None,
        fences: std::collections::BTreeMap::new(),
        for_each: None,
    }
}

fn who_of(ctx: &Ctx<'_>) -> Result<SawPrincipal, Problem> {
    SawPrincipal::new(&ctx.principal.agent).map_err(|_| {
        problem(
            None,
            "not_permitted",
            "this connection has no principal",
            "connect as a principal of the owner's file",
        )
    })
}

impl Domain for SawDomain {
    fn vocabulary(&self) -> Vocabulary {
        let mut kinds: Vec<String> = OpKind::ALL.iter().map(|k| k.name().to_owned()).collect();
        kinds.sort();
        Vocabulary {
            id: VOCAB_VERSION.to_owned(),
            kinds,
        }
    }

    /// The subject is `<principal>:<kind>:<target>` (see the module docs).
    /// The versions are the strings the planner's `relies_on` holds, so the
    /// commit's re-check compares what `check_step` saw with what it sees now.
    fn current_version(&self, target: &str) -> Option<Version> {
        let (who, rest) = target.split_once(':')?;
        let (kind, id) = rest.split_once(':')?;
        let who = SawPrincipal::new(who).ok()?;
        let word = match kind {
            "latch" => latch_word(self.facts.latch_stamp(&who)),
            "rd" => self.facts.handle_version(&who, id)?,
            "hold" if id.starts_with("hd-") => {
                let h = self.lane.holds.get(id).filter(|h| h.principal == who)?;
                format!("hold:{}", h.id)
            }
            "hold" => match self.lane.holds.on(id) {
                None => "hold:none".to_owned(),
                Some(h) if h.principal == who => "hold:self".to_owned(),
                Some(_) => "hold:other".to_owned(),
            },
            "capture" => match self.lane.captures.on(id) {
                None => "capture:none".to_owned(),
                Some(_) => "capture:running".to_owned(),
            },
            "job" => {
                let j = self
                    .lane
                    .captures
                    .job(id)
                    .filter(|j| j.owner == who.as_str())?;
                format!(
                    "job:{}:{}",
                    j.id,
                    if j.running { "running" } else { "ended" }
                )
            }
            _ => return None,
        };
        Some(Version(word))
    }

    fn validate(&self, ctx: &Ctx<'_>, index: usize, step: &Step, _staged: &dyn Staged) -> Check {
        let who = match who_of(ctx) {
            Ok(w) => w,
            Err(p) => {
                return Check::Refused(vec![Problem {
                    step: Some(index),
                    ..p
                }])
            }
        };
        // The S.A.W.'s steps have no handles. A fence is the host's own: the
        // fence of the caller's hold on the step's target, put there when the
        // plan was made (never another target's, never a client's).
        let own_fence_only = step
            .fences
            .keys()
            .all(|t| step.target.as_deref() == Some(t.as_str()));
        if step.bind.is_some() || !own_fence_only {
            return refused(
                index,
                "invalid_arguments",
                "op, target, args and if_version, nothing else",
            );
        }
        let planned = check::check_step(index, &op_request(step), &who, &self.view());
        if let StepVerdict::Refused { code, fix } = planned.verdict {
            return refused(index, code, fix);
        }
        if planned.verdict == StepVerdict::NoOp {
            return Check::NoOp;
        }
        let mut reads = Vec::new();
        if let Some((target, value)) = &planned.relies_on {
            reads.push((
                subject(&who, fact_kind(value), target),
                Version(value.clone()),
            ));
        }
        reads.push((
            latch_subject(&who),
            Version(latch_word(self.facts.latch_stamp(&who))),
        ));
        Check::WouldApply {
            reads,
            after: Some(json!({ "kind": step.kind })),
            warnings: Vec::new(),
        }
    }

    fn validate_batch(&self, ctx: &Ctx<'_>, steps: &[Step], _staged: &dyn Staged) -> BatchCheck {
        let mut out = BatchCheck::default();
        let kinds: Vec<OpKind> = steps
            .iter()
            .filter_map(|s| OpKind::parse(&s.kind))
            .collect();
        // A plan above the safe lane goes through another tool; this engine's
        // commit tool is invoke_safe. (No kind is above safe today.)
        let lane = kinds.iter().map(|k| k.declaration().lane).max();
        if let Some((code, tool)) = lane.and_then(lane_refusal) {
            out.problems.push(problem(
                None,
                code,
                "the plan holds a step above the safe lane",
                &format!("this plan goes through {tool}"),
            ));
        }
        if let Err((code, fix)) = check::strongest(&kinds) {
            out.problems.push(problem(
                None,
                code,
                "an irreversible step is not the last, or there are two",
                fix,
            ));
        }
        // One hold step per instrument per plan: each step is judged against
        // the S.A.W. as it is now, not as the earlier step leaves it.
        if let Ok(who) = who_of(ctx) {
            let mut seen: Vec<String> = Vec::new();
            let mut capturing: Vec<String> = Vec::new();
            for (i, s) in steps.iter().enumerate() {
                if OpKind::parse(&s.kind) == Some(OpKind::CaptureStart) {
                    let t = s.target.clone().unwrap_or_default();
                    if capturing.contains(&t) {
                        out.problems.push(problem(
                            Some(i),
                            "conflicting_steps",
                            "two capture.start steps on one instrument in one plan",
                            "one capture.start per instrument in a plan; plan the next after this one commits",
                        ));
                    } else {
                        capturing.push(t);
                    }
                    continue;
                }
                let instrument = match OpKind::parse(&s.kind) {
                    Some(OpKind::HoldAcquire) => s.target.clone(),
                    Some(OpKind::HoldRelease) => s
                        .target
                        .as_deref()
                        .and_then(|t| self.lane.holds.get(t))
                        .filter(|h| h.principal == who)
                        .map(|h| h.instrument),
                    _ => None,
                };
                if let Some(instrument) = instrument {
                    if seen.contains(&instrument) {
                        out.problems.push(problem(
                            Some(i),
                            "conflicting_steps",
                            "two hold steps on one instrument in one plan",
                            "one hold step per instrument in a plan; plan the next after this one commits",
                        ));
                    } else {
                        seen.push(instrument);
                    }
                }
            }
        }
        out
    }

    /// The commit's judgement of every step again, by the same `check_step`
    /// that planned it, over the facts as they are now. `relies_on` covers
    /// what a step named (a reading's version, a hold, a running capture, the
    /// latch); this covers the rest, which `invoke_safe`'s revalidation
    /// always re-ran: the `operator.request` stimulus-function and node
    /// rules, an intent of unknown outcome on the target, an instrument
    /// enrolled and then detached. A step that planned fine and is now
    /// refused, or that planned as a no-op and would now apply, refuses the
    /// commit before any effect.
    fn recheck(&self, ctx: &Ctx<'_>, planned: &PlannedStep) -> Result<(), Problem> {
        let who = who_of(ctx).map_err(|p| Problem {
            step: Some(planned.index),
            ..p
        })?;
        let now = check::check_step(
            planned.index,
            &op_request(&planned.step),
            &who,
            &self.view(),
        );
        match now.verdict {
            StepVerdict::Refused { code, fix } => Err(problem(
                Some(planned.index),
                code,
                &format!("the step is now refused ({code})"),
                fix,
            )),
            StepVerdict::WouldApply if planned.no_op => Err(problem(
                Some(planned.index),
                "version_conflict",
                "the step planned as a no-op and would now change something",
                "read it again, then plan again; the key is free",
            )),
            _ => Ok(()),
        }
    }

    fn only_tightens(&self, step: &Step) -> bool {
        // Ending a job or a capture is the one thing that only stops things.
        matches!(
            OpKind::parse(&step.kind),
            Some(OpKind::CaptureStop | OpKind::JobCancel)
        )
    }

    fn apply(&mut self, ctx: &Ctx<'_>, step: &Resolved) -> Result<Applied, Problem> {
        let who = who_of(ctx).map_err(|p| Problem {
            step: Some(step.index),
            ..p
        })?;
        let target = step.step.target.as_deref().unwrap_or("");
        if step.step.kind == UNDO_KIND {
            return self.undo(ctx, step, target);
        }
        let kind = OpKind::parse(&step.step.kind);
        let tripped = !self.facts.latch_stamp(&who).clear;
        let run = match kind {
            Some(OpKind::HoldAcquire) => {
                self.lane
                    .holds
                    .run_acquire(ctx.principal, target, ctx.now_ms)
            }
            Some(OpKind::HoldRelease) => self
                .lane
                .holds
                .run_release(ctx.principal, target, ctx.now_ms)
                .map(|(landed, hold)| {
                    self.released.retain(|h| h.id != hold.id);
                    self.released.push(hold);
                    if self.released.len() > 64 {
                        self.released.remove(0);
                    }
                    landed
                }),
            _ => self
                .lane
                .run(kind, target, &step.step.args, &who, tripped, &*self.facts),
        };
        let landed: Landed = run.map_err(|code| {
            problem(
                Some(step.index),
                code,
                &format!("the step could not run ({code})"),
                "nothing was changed by this step",
            )
        })?;
        let summary = landed
            .notice
            .clone()
            .unwrap_or_else(|| format!("{} landed", step.step.kind));
        Ok(Applied {
            target: landed.id,
            before: undo_json(&landed.undo),
            version: None,
            summary,
        })
    }

    /// Takes a landed step back from what `apply` journaled in `before`. Every
    /// kind has an inverse, so an `all_or_nothing` list that fails after a step
    /// landed is put back, as `invoke_safe` always did; a step that left
    /// nothing (a hold already held, a job already ended) has a step that
    /// keeps.
    fn inverse(
        &self,
        step: &Step,
        before: Option<&Value>,
        _after_version: Option<&Version>,
    ) -> Option<Step> {
        let b = before.and_then(Value::as_object);
        let word = b.and_then(|b| b.get("undo")).and_then(Value::as_str);
        let id = b
            .and_then(|b| b.get("id"))
            .and_then(Value::as_str)
            .unwrap_or("");
        let instrument = b.and_then(|b| b.get("instrument")).and_then(Value::as_str);
        let _ = step;
        Some(match word {
            Some(w) => undo_step(w, id, instrument),
            None => undo_step("keep", "-", None),
        })
    }
}

impl SawDomain {
    fn undo(&mut self, ctx: &Ctx<'_>, step: &Resolved, target: &str) -> Result<Applied, Problem> {
        let how = step
            .step
            .args
            .get("how")
            .and_then(Value::as_str)
            .unwrap_or("keep");
        let at = self.facts.now();
        let landed = match how {
            "release_hold" => {
                self.lane
                    .holds
                    .undo_acquire(ctx.principal, target, ctx.now_ms);
                Undo::None
            }
            "restore_hold" => {
                // The hold as the release took it (id, fence), kept in memory:
                // the journaled `before` has only the id and the instrument.
                if let Some(i) = self.released.iter().position(|h| h.id == target) {
                    let hold = self.released.remove(i);
                    self.lane.holds.undo_release(&hold, ctx.now_ms);
                }
                Undo::None
            }
            "remove_note" => Undo::RemoveNote(target.to_owned()),
            "cancel_job" => Undo::CancelJob(target.to_owned()),
            "cancel_capture" => Undo::CancelCapture(target.to_owned()),
            _ => Undo::None,
        };
        self.lane.undo(landed, at);
        Ok(Applied {
            target: None,
            before: None,
            version: None,
            summary: "put back".to_owned(),
        })
    }
}
