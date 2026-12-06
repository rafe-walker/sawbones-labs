//! [`SawHook`]: the S.A.W.'s latch and lane through the engine's
//! [`HostHook`], and the S.A.W.'s own section of the receipt.
//!
//! The engine knows nothing of a latch, a lane or a proof. The hook carries
//! them:
//!
//! - [`HostHook::before_step`] refuses a step whose kind needs a clear latch
//!   when the principal's latch is tripped now (`replan_after_clear`). The
//!   plan-time check and the digest-time latch read are in
//!   [`crate::engine::SawDomain`].
//! - [`HostHook::after_step`] tells the host what landed
//!   ([`SawFacts::after_step`]), where the daemon trips the latch.
//! - [`HostHook::intent_meta`] writes the latch state, its origin word, the
//!   lane and whether the call was direct into the journaled intent
//!   ([`Intent::meta`](mws_engine::journal::Intent)), so a replay or a
//!   `session_query` after a restart can still say what the latch was when the
//!   intent was written.
//!
//! The engine's receipt has one extension key (`engine`). The S.A.W.'s wire
//! has a `saw` section beside `mws`; [`saw_view`] builds that view from the
//! engine's receipt JSON and the journaled meta. The stored receipt stays the
//! engine's; the view is made again on every answer.

use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex, PoisonError};

use mws_engine::domain::{Ctx, HostHook, Problem, Resolved};
use mws_engine::engine::PlanRecord;
use sawbones_policy::ops::{Lane, LatchNeed, OpKind};
use serde_json::{json, Map, Value};

use super::domain::{SawFacts, UNDO_KIND};
use crate::journal::Principal as SawPrincipal;

/// The key of the S.A.W.'s section, in the intent's meta and in the receipt.
pub const SAW_KEY: &str = "saw";

/// The hook. Cheap to build; holds the facts and a flag the direct path sets.
pub struct SawHook {
    facts: Arc<dyn SawFacts>,
    direct: Arc<AtomicBool>,
    notices: Arc<Mutex<Vec<String>>>,
}

impl std::fmt::Debug for SawHook {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("SawHook").finish_non_exhaustive()
    }
}

impl SawHook {
    /// A hook over `facts`. `direct` is set by the one-step shim while it
    /// commits, so the journaled intent says the call was direct. `notices`
    /// collects what the person at the S.A.W. is to be asked (the text a
    /// landed `operator.request` carries), for the reply.
    #[must_use]
    pub fn new(
        facts: Arc<dyn SawFacts>,
        direct: Arc<AtomicBool>,
        notices: Arc<Mutex<Vec<String>>>,
    ) -> Self {
        Self {
            facts,
            direct,
            notices,
        }
    }
}

fn lane_word(plan: &PlanRecord) -> &'static str {
    plan.steps
        .iter()
        .filter_map(|s| OpKind::parse(&s.step.kind))
        .map(|k| k.declaration().lane)
        .max()
        .unwrap_or(Lane::Safe)
        .word()
}

impl HostHook for SawHook {
    fn before_step(&mut self, ctx: &Ctx<'_>, step: &Resolved) -> Result<(), Problem> {
        let Some(kind) = OpKind::parse(&step.step.kind) else {
            return Ok(());
        };
        if kind.declaration().latch != LatchNeed::Clear {
            return Ok(());
        }
        let Ok(who) = SawPrincipal::new(&ctx.principal.agent) else {
            return Ok(());
        };
        if self.facts.latch_stamp(&who).clear {
            return Ok(());
        }
        Err(Problem {
            step: Some(step.index),
            at: String::new(),
            code: "replan_after_clear".to_owned(),
            message: "the latch is tripped".to_owned(),
            fix: "clear the latch, then plan again".to_owned(),
        })
    }

    fn after_step(&mut self, ctx: &Ctx<'_>, step: &Resolved, summary: &str) {
        if OpKind::parse(&step.step.kind) == Some(OpKind::OperatorRequest) {
            self.notices
                .lock()
                .unwrap_or_else(PoisonError::into_inner)
                .push(summary.to_owned());
        }
        // A request that was put back is a cancelled job: the person is not
        // asked about it (#551). The put-back runs newest first, so the
        // notice to drop is the last one.
        if step.step.kind == UNDO_KIND
            && step.step.args.get("how").and_then(Value::as_str) == Some("cancel_job")
        {
            self.notices
                .lock()
                .unwrap_or_else(PoisonError::into_inner)
                .pop();
        }
        if let Ok(who) = SawPrincipal::new(&ctx.principal.agent) {
            self.facts
                .after_step(&who, OpKind::parse(&step.step.kind), summary);
        }
    }

    fn intent_meta(&mut self, ctx: &Ctx<'_>, plan: &PlanRecord) -> Option<Value> {
        let who = SawPrincipal::new(&ctx.principal.agent).ok()?;
        let stamp = self.facts.latch_stamp(&who);
        Some(json!({
            SAW_KEY: {
                "lane": lane_word(plan),
                "latch": if stamp.clear { "clear" } else { "tripped" },
                "latch_by": stamp.by,
                "latch_turn": stamp.turn,
                "direct": self.direct.load(Ordering::SeqCst),
            }
        }))
    }
}

/// The pointer of S.A.W.'s state a landed step changed.
fn pointer(step: &str, id: &str) -> String {
    match OpKind::parse(step) {
        Some(OpKind::NoteAdd) => format!("/notes/{id}"),
        Some(OpKind::HoldAcquire | OpKind::HoldRelease) => format!("/holds/{id}"),
        Some(
            OpKind::OperatorRequest
            | OpKind::CaptureStart
            | OpKind::CaptureStop
            | OpKind::JobCancel,
        ) => format!("/jobs/{id}"),
        _ => format!("/{id}"),
    }
}

/// The S.A.W.'s wire view of an engine receipt: the engine's JSON with
///
/// - `saw`: `guarantee`, `lane`, `values`, `proof`, `journal` (when the call
///   got as far as an intent) and `latch`, from the receipt and the intent's
///   `meta` (`latch_now` is the word to use when there is no intent);
/// - `mws.changed` as S.A.W.'s pointers (`/notes/nt-1`, `/holds/hd-1`);
/// - `mws.code`, written for every typed refusal as the S.A.W.'s receipts do.
///
/// Everything else of the engine's receipt stays, so the view is a superset
/// of the S.A.W.'s receipt keys (see the differences in the tests).
#[must_use]
pub fn saw_view(mut receipt: Value, meta: Option<&Value>, latch_now: &str) -> Value {
    let section = meta.and_then(|m| m.get(SAW_KEY));
    let mws = receipt.get("mws").cloned().unwrap_or(Value::Null);
    let items = mws
        .get("items")
        .and_then(Value::as_array)
        .cloned()
        .unwrap_or_default();
    let landed = |it: &Value| it.get("outcome").and_then(Value::as_str) == Some("applied");
    let proof: Vec<Value> = items
        .iter()
        .filter(|it| landed(it))
        .map(|it| {
            json!({
                "step": it["index"],
                "verdict": "verified_self_reported",
                "source": "unit",
                "age_ms": 0,
            })
        })
        .collect();
    let changed: Vec<Value> = items
        .iter()
        .filter(|it| landed(it))
        .filter_map(|it| {
            let id = it.get("id")?.as_str()?;
            let step = it.get("step")?.as_str()?;
            Some(json!(pointer(step, id)))
        })
        .collect();
    let mut saw = Map::new();
    saw.insert("guarantee".into(), mws["guarantee"].clone());
    saw.insert(
        "lane".into(),
        section
            .and_then(|s| s.get("lane"))
            .cloned()
            .unwrap_or_else(|| json!(Lane::Safe.word())),
    );
    saw.insert(
        "values".into(),
        mws.get("values").cloned().unwrap_or_else(|| json!([])),
    );
    saw.insert("proof".into(), Value::Array(proof));
    if let Some(j) = mws.get("journal") {
        saw.insert("journal".into(), j.clone());
    }
    saw.insert(
        "latch".into(),
        section
            .and_then(|s| s.get("latch"))
            .cloned()
            .unwrap_or_else(|| json!(latch_now)),
    );
    let refusal_code = receipt
        .get("engine")
        .and_then(|e| e.get("refusal"))
        .and_then(|r| r.get("code"))
        .cloned();
    if let Some(m) = receipt.get_mut("mws").and_then(Value::as_object_mut) {
        m.insert("changed".into(), Value::Array(changed));
        if let (false, Some(code)) = (m.contains_key("code"), refusal_code) {
            m.insert("code".into(), code);
        }
    }
    if let Some(o) = receipt.as_object_mut() {
        o.insert(SAW_KEY.into(), Value::Object(saw));
    }
    receipt
}
