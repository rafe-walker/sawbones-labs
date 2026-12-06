//! The S.A.W.'s write path on [`mws_engine`], built beside the old path and
//! not used by it (stage 3 of the switch plan, #538).
//!
//! Nothing outside this module and its tests calls it: `plan`, `invoke_safe`
//! and `session_query` still run on [`crate::plan`], [`crate::invoke`] and
//! [`crate::journal`]. This stage proves, by running the oracle's cases
//! through both (`tests/oracle_engine.rs`), that the engine can carry them.
//!
//! - [`SawDomain`]: the kinds, over the engine's `Domain` trait, reusing the
//!   planner's own step check and the lane's own effect.
//! - [`SawHook`] and [`saw_view`]: the latch and the lane carried through the
//!   journaled intent's `meta`, and the receipt's `saw` section.
//! - [`SawPrincipals`]: the connection's user id, never a stated name.
//! - [`saw_config`]: the engine's limits pinned to the S.A.W.'s.
//! - [`SawEngine`]: the wiring, with the one-step shim for a direct
//!   `invoke_safe {ops}` call that checks the key before it plans.
//!
//! ## Where the engine cannot carry the old behaviour yet
//!
//! See the list in `tests/oracle_engine.rs` (`EXPECTED_DIFFERENCES`). The ones
//! that need an engine change before the switch (PR 5):
//!
//! - the engine runs no put-back: a failure after a step landed is `unknown`
//!   where the S.A.W. says `rolled_back`;
//! - the receipt has one extension key, so the `saw` section is added to the
//!   JSON after the engine builds it ([`saw_view`]) and not by the engine.

mod domain;
mod facts;
mod hook;
mod principal;
pub mod startup;

use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Arc;

use mws_engine::config::EngineConfig;
use mws_engine::domain::{Ctx, Problem};
use mws_engine::engine::{Engine, PlanRecord, PlanRefusal};
use mws_engine::hold::MemoryHolds;
use mws_engine::idempotency::RebuildError;
use mws_engine::journal::{Journal, Mode, Record};
use mws_engine::principal::Principal as EnginePrincipal;
use mws_engine::receipt::{
    Code, Guarantee as EngineGuarantee, Item, ItemOutcome, ObjectRef, Receipt, ReceiptInput,
    Situation,
};
use mws_engine::step::Step;
use mws_engine::version::Version;
use sawbones_policy::ops::OpKind;
use serde_json::{json, Value};

pub use domain::{kind_is_served, latch_subject, latch_word, op_request, SawDomain, SawFacts};
pub use facts::MemoryFacts;
pub use hook::{saw_view, SawHook, SAW_KEY};
pub use principal::{connection_id, SawPrincipals, SESSION};

use crate::invoke::{direct_fingerprint, Reply};
use crate::journal::{Guarantee, IdemKey, Principal as SawPrincipal};
use crate::plan::{self, OpRequest};

#[cfg(test)]
mod tests;

/// The engine's limits, pinned to the S.A.W.'s own constants: 64 steps, 600 s
/// plans, 32 live plans per principal and 256 in all, 1024 lapsed ids
/// remembered, keys to 128 bytes, and the commit tool `invoke_safe`.
///
/// The two hold limits (900 s, 4) are the engine's defaults and are not yet
/// the S.A.W.'s: its holds have no time to live and are capped at
/// [`crate::invoke::MAX_HOLDS`] in all. They matter once holds move onto the
/// engine's hold store (stage 6); until then the domain's own store applies.
#[must_use]
pub fn saw_config() -> EngineConfig {
    EngineConfig {
        max_steps: plan::MAX_STEPS,
        plan_ttl_ms: plan::PLAN_TTL_MS,
        max_plans_per_principal: plan::MAX_PLANS_PER_PRINCIPAL,
        hold_max_ttl_ms: 900_000,
        max_holds_per_principal: 4,
        max_key_len: 128,
        max_live_plans: plan::MAX_LIVE_PLANS,
        max_lapsed_ids: plan::MAX_LAPSED_IDS,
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
}

/// The engine, its domain and its hook, wired the S.A.W.'s way.
pub struct SawEngine<J: Journal> {
    engine: Engine<SawDomain, J, MemoryHolds>,
    facts: Arc<dyn SawFacts>,
    direct: Arc<AtomicBool>,
}

impl<J: Journal> std::fmt::Debug for SawEngine<J> {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("SawEngine")
            .field("engine", &self.engine)
            .finish_non_exhaustive()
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

const KEY_FIX: &str = "idempotency_key: 8 to 128 of A-Z, a-z, 0-9, '.', '_', ':' and '-'";

impl<J: Journal> SawEngine<J> {
    /// An engine over an ordered `journal` and `facts`. Plan ids start above
    /// `first_after` (see [`plan::first_after`]).
    ///
    /// # Errors
    ///
    /// [`SetupError`].
    pub fn new(journal: J, facts: Arc<dyn SawFacts>, first_after: u64) -> Result<Self, SetupError> {
        if journal.mode() != Mode::Ordered {
            return Err(SetupError::NotOrdered);
        }
        let config = saw_config();
        let holds = MemoryHolds::from_config(&config);
        let direct = Arc::new(AtomicBool::new(false));
        let engine = Engine::new(config, SawDomain::new(facts.clone()), journal, holds)
            .map_err(SetupError::Rebuild)?
            .with_hook(SawHook::new(facts.clone(), direct.clone()))
            .with_plan_start(first_after);
        Ok(Self {
            engine,
            facts,
            direct,
        })
    }

    /// The engine, for reads.
    #[must_use]
    pub fn engine(&self) -> &Engine<SawDomain, J, MemoryHolds> {
        &self.engine
    }

    /// The engine, for the journal's owner (restart settlement).
    pub fn engine_mut(&mut self) -> &mut Engine<SawDomain, J, MemoryHolds> {
        &mut self.engine
    }

    /// How many holds and notes the domain keeps.
    #[must_use]
    pub fn world(&self) -> (usize, usize) {
        let d = self.engine.domain();
        (d.holds().list().len(), d.notes().notes().len())
    }

    fn latch_word_of(&self, who: &EnginePrincipal) -> &'static str {
        match SawPrincipal::new(&who.agent) {
            Ok(w) if !self.facts.latch_stamp(&w).clear => "tripped",
            _ => "clear",
        }
    }

    /// Plans `ops` for `who` with an optional guarantee floor. The guarantee
    /// is the strongest the kinds allow (`plan::strongest`); a floor above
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
        let kinds: Vec<OpKind> = ops.iter().filter_map(|o| OpKind::parse(&o.op)).collect();
        // An irreversible step out of place is refused by the domain's batch
        // check; the guarantee asked of the engine is then beside the point.
        let best = plan::strongest(&kinds).unwrap_or(Guarantee::AllOrNothing);
        let guarantee = match floor {
            None => best,
            Some(f) if f != Guarantee::Compensated && plan::strength(best) >= plan::strength(f) => {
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
                        plan::guarantee_word(best)
                    ),
                        fix: "ask for all_or_nothing or ordered_stop, or leave the floor out"
                            .to_owned(),
                    }],
                })
            }
        };
        let mut steps: Vec<Step> = ops.iter().map(step_of).collect();
        if guarantee == Guarantee::AllOrNothing {
            steps.sort_by_key(|s| {
                OpKind::parse(&s.kind).is_some_and(|k| k.declaration().staged_record)
            });
        }
        let ctx = Ctx {
            principal: who,
            now_ms,
        };
        self.engine.plan(&ctx, steps, engine_guarantee(guarantee))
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
        let record = match self.plan(who, now_ms, std::slice::from_ref(op), None) {
            Ok(r) => r,
            Err(r) => {
                let (code, fix) = r
                    .problems
                    .first()
                    .map_or(("invalid_arguments", String::new()), |p| {
                        (p.code.as_str(), p.fix.clone())
                    });
                let code = code.to_owned();
                return self.refusal(who, now_ms, "none", &items, &code, &fix);
            }
        };
        self.direct.store(true, Ordering::SeqCst);
        let receipt = self.engine.commit(&ctx, &record.id(), key);
        self.direct.store(false, Ordering::SeqCst);
        self.reply(who, &receipt)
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
            code: mws["code"].as_str().map(str::to_owned),
            handle: intent
                .as_deref()
                .and_then(seq_of)
                .and_then(|s| self.outcome_entry(s)),
        });
        KeyView {
            bound: true,
            settled,
            intent,
            outcome,
        }
    }

    // ---------------------------------------------------------------- reads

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
        Reply {
            line: receipt.first_line(),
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
