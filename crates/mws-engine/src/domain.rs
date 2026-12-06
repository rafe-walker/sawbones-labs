//! The domain plug-in (#538).
//!
//! The host implements [`Domain`] once. For each step kind it supplies the
//! validation, the current version of what the step touches, the effect, any
//! warnings, whether the step only tightens, and (optionally) its inverse.
//! The engine owns the order, the digest, idempotency, holds, the journal and
//! the receipts. [`HostHook`] runs host-side checks (S.A.W.'s taint latch)
//! before and after each step.
//!
//! ## The staged view
//!
//! Validation sees the batch as it builds: each step is checked against a
//! [`Staged`] view that already holds the effects of the earlier steps in the
//! same plan, so a child can name a parent created two steps before. After
//! every step passes, [`Domain::validate_batch`] sees the whole list once
//! (cycle checks and the like).

use crate::engine::{PlanRecord, PlannedStep};
use crate::principal::Principal;
use crate::step::Step;
use crate::version::Version;
use serde::{Deserialize, Serialize};
use serde_json::Value;
use std::collections::BTreeMap;

/// One problem with a step or with the list, and where it is.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Problem {
    /// The step's index, from 0, or `None` for the list as a whole.
    pub step: Option<usize>,
    /// A JSON pointer into the step, such as `/args/parent`; empty for the
    /// whole step.
    pub at: String,
    /// The typed refusal code from the closed vocabulary.
    pub code: String,
    /// What is wrong, host-written ("T-2 is at v:3 but you sent v:1").
    pub message: String,
    /// What would fix it, host-written.
    pub fix: String,
}

/// What a staged target looks like after the earlier steps of the batch.
#[derive(Debug, Clone, PartialEq)]
#[non_exhaustive]
pub enum StagedState {
    /// No earlier step touched it: read the domain's own store.
    Untouched,
    /// An earlier step created it (under a batch-local handle) or changed it;
    /// this is its state afterwards, as the domain described it.
    Present(Value),
    /// An earlier step removed or closed it.
    Gone,
}

/// The batch so far: the effects of the steps already validated.
pub trait Staged {
    /// The state of `target` (a real id or a batch-local handle) after the
    /// earlier steps.
    fn state(&self, target: &str) -> StagedState;
    /// Whether a batch-local handle was bound by an earlier step.
    fn has_handle(&self, handle: &str) -> bool;
    /// Every target (real id or handle) an earlier step touched, so a domain
    /// can enumerate them (for example to find the ids earlier creates took)
    /// instead of probing.
    fn targets(&self) -> Vec<String>;
}

/// A simple [`Staged`] the engine keeps while it walks a plan.
#[derive(Debug, Clone, Default, PartialEq)]
pub struct StagedMap {
    states: BTreeMap<String, Option<Value>>,
}

impl StagedMap {
    /// Records what a step left `target` as (`None` for gone).
    pub fn record(&mut self, target: impl Into<String>, after: Option<Value>) {
        self.states.insert(target.into(), after);
    }
}

impl Staged for StagedMap {
    fn state(&self, target: &str) -> StagedState {
        match self.states.get(target) {
            None => StagedState::Untouched,
            Some(Some(v)) => StagedState::Present(v.clone()),
            Some(None) => StagedState::Gone,
        }
    }

    fn has_handle(&self, handle: &str) -> bool {
        crate::step::is_handle(handle) && self.states.contains_key(handle)
    }

    fn targets(&self) -> Vec<String> {
        self.states.keys().cloned().collect()
    }
}

/// The domain's verdict on one step at plan time.
#[derive(Debug, Clone, PartialEq)]
#[non_exhaustive]
pub enum Check {
    /// It would apply.
    WouldApply {
        /// What it relies on: each target it reads and the version read. The
        /// engine binds these into the plan digest and checks them again at
        /// commit.
        reads: Vec<(String, Version)>,
        /// The target's state afterwards, for the staged view (`None` if it
        /// would be gone). Ignored when the step has no target or binding.
        after: Option<Value>,
        /// Host-written warnings shown with the plan.
        warnings: Vec<String>,
    },
    /// It would change nothing.
    NoOp,
    /// It would be refused.
    Refused(Vec<Problem>),
}

/// A step with its batch-local handles replaced by real ids.
#[derive(Debug, Clone, PartialEq)]
pub struct Resolved {
    /// The step's index in the plan.
    pub index: usize,
    /// The step, every handle replaced.
    pub step: Step,
}

/// What one applied step did (ordered mode).
#[derive(Debug, Clone, PartialEq)]
pub struct Applied {
    /// The target's real id, which is the new id for a step that created
    /// something; the engine binds it to the step's handle.
    pub target: Option<String>,
    /// The target's state before, kept in the journal and the receipt for
    /// undo.
    pub before: Option<Value>,
    /// The target's version afterwards.
    pub version: Option<Version>,
    /// A short, host-written description of the effect for the receipt.
    pub summary: String,
}

/// What one step will do, prepared but not applied (atomic mode). The
/// journal writes these records as the effect itself.
#[derive(Debug, Clone, PartialEq)]
pub struct Prepared {
    /// As in [`Applied`]; for a created item the domain chooses the id. If
    /// another writer takes that id before the append, the journal refuses
    /// the batch with [`crate::journal::JournalError::IdTaken`] and the
    /// engine prepares the whole batch again, once.
    pub target: Option<String>,
    /// The target's state before, after the earlier steps of the batch.
    pub before: Option<Value>,
    /// The target's state after this step (`None` if it is gone). The engine
    /// records it in the staged view under the target (and the step's
    /// handle), as it does for [`Check::WouldApply`]'s `after`, so later
    /// steps of the batch see it.
    pub after: Option<Value>,
    /// The version it will have once written, if the domain knows it now.
    /// `None` when the store mints it inside the append; the journal then
    /// returns it in [`crate::journal::AtomicResult`].
    pub version: Option<Version>,
    /// The domain's effect records, opaque to the engine.
    pub records: Vec<Value>,
    /// A short, host-written description for the receipt.
    pub summary: String,
}

/// The caller and the time, as the engine sees them.
#[derive(Debug, Clone, PartialEq)]
pub struct Ctx<'a> {
    /// Who is planning or committing.
    pub principal: &'a Principal,
    /// Milliseconds on the host's monotonic or ledger clock.
    pub now_ms: u64,
}

/// The vocabulary a domain serves, bound into every plan digest.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Vocabulary {
    /// A name and version, such as `sawbones-ops/3` or `flynnos-tickets/1`.
    pub id: String,
    /// The step kinds, sorted.
    pub kinds: Vec<String>,
}

/// What [`Domain::validate_batch`] found in the whole list.
#[derive(Debug, Clone, Default, PartialEq)]
pub struct BatchCheck {
    /// Problems that refuse the plan, with their step locations.
    pub problems: Vec<Problem>,
    /// Host-written warnings that only exist once the whole list is known
    /// (a likely duplicate between two creates, say).
    pub warnings: Vec<String>,
}

/// The host's side of the engine.
pub trait Domain {
    /// The vocabulary served.
    fn vocabulary(&self) -> Vocabulary;

    /// The current version of `target`, if it exists.
    fn current_version(&self, target: &str) -> Option<Version>;

    /// Checks one step against the batch so far. Handles in the step are
    /// still handles; `staged` knows which are bound.
    fn validate(&self, ctx: &Ctx<'_>, index: usize, step: &Step, staged: &dyn Staged) -> Check;

    /// Checks the whole list once every step passed. Default: nothing.
    fn validate_batch(&self, ctx: &Ctx<'_>, steps: &[Step], staged: &dyn Staged) -> BatchCheck {
        let _ = (ctx, steps, staged);
        BatchCheck::default()
    }

    /// Judges one planned step again, at commit, against the facts as they
    /// are now. The engine calls it for every step of the plan (a step that
    /// planned as a no-op included) under the commit's lock, after the plan's
    /// reads were compared and before the intent is journaled. An error
    /// refuses the commit before any effect, exactly as a stale read does:
    /// the plan is used up and the key stays free.
    ///
    /// This is for what a step checked at plan time without naming it in its
    /// `reads`: a rule that holds or not, with no version to compare. The
    /// step carries `no_op`, so a domain can also refuse a step that planned
    /// as a no-op and would now apply. Default: `Ok`, nothing re-judged.
    ///
    /// # Errors
    ///
    /// A [`Problem`] naming the step; the engine fills in the index if
    /// `step` is `None`. The code `version_conflict` is receipted as a
    /// conflict (`repeat: read_first`), as a stale read is.
    fn recheck(&self, ctx: &Ctx<'_>, planned: &PlannedStep) -> Result<(), Problem> {
        let _ = (ctx, planned);
        Ok(())
    }

    /// Whether the step only tightens (stop, off, cancel, restore). Such a
    /// step is never blocked by another principal's hold.
    fn only_tightens(&self, step: &Step) -> bool;

    /// Applies one step (ordered journal mode). Called after the intent is
    /// written and the step's reads and fence were checked again. Default:
    /// refused, for domains that only run with an atomic journal.
    fn apply(&mut self, ctx: &Ctx<'_>, step: &Resolved) -> Result<Applied, Problem> {
        let _ = ctx;
        Err(not_supported(
            step.index,
            "this domain runs with an atomic journal only",
        ))
    }

    /// Prepares one step's effect without applying it (atomic journal mode).
    ///
    /// The engine calls it for steps 0, 1, 2, ... of one batch, in order,
    /// once each, including steps that validated as a no-op (which return
    /// empty `records`). `earlier` is what it returned for the earlier steps of the
    /// same batch (`earlier.len() == step.index`), and `staged` holds their
    /// `after` states, so a batch that touches one item twice sees its own
    /// first write (and its `before` values are right for undo) with no
    /// hidden state in the domain. Default: refused, for domains that only
    /// run in ordered mode.
    fn prepare(
        &self,
        ctx: &Ctx<'_>,
        step: &Resolved,
        earlier: &[Prepared],
        staged: &dyn Staged,
    ) -> Result<Prepared, Problem> {
        let _ = (ctx, earlier, staged);
        Err(not_supported(
            step.index,
            "this domain runs with an ordered journal only",
        ))
    }

    /// The step that would undo `step`, given the target's state before it
    /// and the version `step` left behind (from the receipt, including a
    /// version the store minted in the append). The domain sets `if_version`
    /// on the reverse step from `after_version`. Default: none. The engine
    /// builds a reverse plan from these, which then goes through plan and
    /// commit like any other. In an ordered journal under `all_or_nothing`
    /// the engine itself calls this for every landed step when a later step
    /// fails, newest first, and applies the answers through [`Domain::apply`]
    /// (the hook's `after_step` runs for each, `before_step` does not). It
    /// asks for all of them before applying any: if one is `None` nothing is
    /// put back and the receipt is `unknown`. `step` is the step as applied,
    /// handles resolved, with `target` set to the id it made when it had
    /// none. An inverse that fails to apply also leaves the receipt
    /// `unknown`, naming the step.
    fn inverse(
        &self,
        step: &Step,
        before: Option<&Value>,
        after_version: Option<&Version>,
    ) -> Option<Step> {
        let _ = (step, before, after_version);
        None
    }
}

fn not_supported(index: usize, why: &str) -> Problem {
    Problem {
        step: Some(index),
        at: String::new(),
        code: "not_supported".into(),
        message: why.into(),
        fix: "use a journal in the mode this domain supports".into(),
    }
}

/// Host-side checks around each step (S.A.W.'s taint latch). Both default to
/// doing nothing.
pub trait HostHook {
    /// Runs before a step is applied or prepared; an error refuses it.
    fn before_step(&mut self, ctx: &Ctx<'_>, step: &Resolved) -> Result<(), Problem> {
        let _ = (ctx, step);
        Ok(())
    }

    /// Runs after a step was applied or prepared.
    fn after_step(&mut self, ctx: &Ctx<'_>, step: &Resolved, summary: &str) {
        let _ = (ctx, step, summary);
    }

    /// Opaque host data to journal with this commit's intent
    /// ([`crate::journal::Intent::meta`]), asked once per commit that gets
    /// as far as the journal. The engine never reads it. Default: `None`.
    fn intent_meta(&mut self, ctx: &Ctx<'_>, plan: &PlanRecord) -> Option<Value> {
        let _ = (ctx, plan);
        None
    }
}

/// A hook that does nothing.
#[derive(Debug, Clone, Copy, Default)]
pub struct NoHook;

impl HostHook for NoHook {}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn staged_map_reports_earlier_effects() {
        let mut s = StagedMap::default();
        assert_eq!(s.state("$e1"), StagedState::Untouched);
        s.record("$e1", Some(serde_json::json!({"title": "Epic"})));
        s.record("T-9", None);
        assert!(s.has_handle("$e1"));
        assert_eq!(s.targets(), vec!["$e1".to_string(), "T-9".to_string()]);
        assert!(!s.has_handle("T-9"));
        assert!(matches!(s.state("$e1"), StagedState::Present(_)));
        assert_eq!(s.state("T-9"), StagedState::Gone);
    }
}
