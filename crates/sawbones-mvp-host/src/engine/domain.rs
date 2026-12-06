//! [`SawDomain`]: S.A.W.'s kinds as an [`mws_engine::domain::Domain`].
//!
//! Nothing here classifies a step a second time. Each step is judged by the
//! planner's own [`crate::plan::check_step`] over a [`UnitView`] built from
//! [`SawFacts`] and the domain's own holds; the effect of the kinds that live
//! in memory is [`crate::invoke::run_unit_step`], the function the old path
//! runs. What the engine adds is mapped, not re-derived:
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
use mws_engine::step::Step;
use mws_engine::version::Version;
use sawbones_policy::ops::OpKind;
use serde_json::json;

use crate::invoke::{self, HoldStore, NoteLog};
use crate::journal::Principal as SawPrincipal;
use crate::plan::{self, HoldInfo, LatchStamp, OpRequest, StepVerdict, UnitView, VOCAB_VERSION};

/// What the engine path reads of the S.A.W. besides its own holds and notes.
///
/// The daemon implements it once, over the instruments, each principal's
/// latch and store, and the journal. Unlike [`crate::invoke::UnitFacts`] it is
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
}

/// The word the digest and the re-check use for a latch stamp.
#[must_use]
pub fn latch_word(s: LatchStamp) -> String {
    format!("latch:{}:{}:{}", u8::from(s.clear), s.by, s.turn)
}

/// The kinds the engine path has an effect for. The others are refused at
/// plan time with `not_in_this_phase` until their state (jobs, captures)
/// moves in.
#[must_use]
pub const fn kind_is_served(kind: OpKind) -> bool {
    matches!(
        kind,
        OpKind::NoteAdd | OpKind::HoldAcquire | OpKind::HoldRelease
    )
}

/// S.A.W.'s kinds over the engine's [`Domain`] trait.
pub struct SawDomain {
    facts: Arc<dyn SawFacts>,
    holds: HoldStore,
    notes: NoteLog,
}

impl std::fmt::Debug for SawDomain {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("SawDomain")
            .field("holds", &self.holds.list().len())
            .field("notes", &self.notes.notes().len())
            .finish_non_exhaustive()
    }
}

/// The planner's [`UnitView`] over the facts and the domain's holds.
struct View<'a> {
    facts: &'a dyn SawFacts,
    holds: &'a HoldStore,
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
        self.holds.on(instrument).cloned()
    }
    fn hold(&self, id: &str) -> Option<HoldInfo> {
        self.holds.get(id).cloned()
    }
    fn outcome_unknown(&self, target: &str) -> bool {
        self.facts.outcome_unknown(target)
    }
    fn last_settled(&self, _target: &str) -> u64 {
        // The engine suggests its own key, from the digest alone.
        0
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
    /// A domain with empty holds and notes over `facts`.
    #[must_use]
    pub fn new(facts: Arc<dyn SawFacts>) -> Self {
        Self {
            facts,
            holds: HoldStore::default(),
            notes: NoteLog::default(),
        }
    }

    /// The holds (`hd-N`).
    #[must_use]
    pub fn holds(&self) -> &HoldStore {
        &self.holds
    }

    /// The unit log (`nt-N`).
    #[must_use]
    pub fn notes(&self) -> &NoteLog {
        &self.notes
    }

    fn view(&self) -> View<'_> {
        View {
            facts: &*self.facts,
            holds: &self.holds,
        }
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
                let h = self.holds.get(id).filter(|h| h.principal == who)?;
                format!("hold:{}", h.id)
            }
            "hold" => match self.holds.on(id) {
                None => "hold:none".to_owned(),
                Some(h) if h.principal == who => "hold:self".to_owned(),
                Some(_) => "hold:other".to_owned(),
            },
            // Jobs and captures keep their state in the daemon, not here.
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
        // The S.A.W.'s steps have no handles and no engine fences: a hold is
        // the domain's own state, not an engine hold (until stage 6).
        if step.bind.is_some() || !step.fences.is_empty() {
            return refused(
                index,
                "invalid_arguments",
                "op, target, args and if_version, nothing else",
            );
        }
        let planned = plan::check_step(index, &op_request(step), &who, &self.view());
        if let StepVerdict::Refused { code, fix } = planned.verdict {
            return refused(index, code, fix);
        }
        if !planned.kind.is_some_and(kind_is_served) {
            return refused(
                index,
                "not_in_this_phase",
                "this kind has no effect on the engine path yet; leave it out",
            );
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
        if let Some((code, tool)) = lane.and_then(invoke::lane_refusal) {
            out.problems.push(problem(
                None,
                code,
                "the plan holds a step above the safe lane",
                &format!("this plan goes through {tool}"),
            ));
        }
        if let Err((code, fix)) = plan::strongest(&kinds) {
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
            for (i, s) in steps.iter().enumerate() {
                let instrument = match OpKind::parse(&s.kind) {
                    Some(OpKind::HoldAcquire) => s.target.clone(),
                    Some(OpKind::HoldRelease) => s
                        .target
                        .as_deref()
                        .and_then(|t| self.holds.get(t))
                        .filter(|h| h.principal == who)
                        .map(|h| h.instrument.clone()),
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
        let kind = OpKind::parse(&step.step.kind);
        let target = step.step.target.as_deref().unwrap_or("");
        let tripped = !self.facts.latch_stamp(&who).clear;
        let before = (kind == Some(OpKind::HoldRelease))
            .then(|| self.holds.get(target))
            .flatten()
            .map(|h| json!({ "id": h.id, "instrument": h.instrument }));
        match invoke::run_unit_step(
            &mut self.holds,
            &mut self.notes,
            kind.filter(|k| kind_is_served(*k)),
            target,
            &step.step.args,
            &who,
            tripped,
        ) {
            Some(Ok(landed)) => Ok(Applied {
                target: landed.id,
                before,
                version: None,
                summary: format!("{} landed", step.step.kind),
            }),
            Some(Err(code)) => Err(problem(
                Some(step.index),
                code,
                &format!("the step could not run ({code})"),
                "nothing was changed by this step",
            )),
            None => Err(problem(
                Some(step.index),
                "not_in_this_phase",
                "this kind has no effect on the engine path yet",
                "leave it out",
            )),
        }
    }
}
