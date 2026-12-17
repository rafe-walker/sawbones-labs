//! The engine's file journal at daemon start (switch stages 4 and 5, #538).
//!
//! [`start`] is what the daemon runs at every start:
//!
//! 1. the legacy fence ([`crate::journal::legacy::fence`]) looks at the old
//!    journal in the state directory. A settled one is set aside; one with
//!    unsettled intents, damage or a missing mirror refuses the whole start of
//!    the engine journal, and nothing is opened. The old journal and the
//!    engine's are never both open.
//! 2. the engine's `FileJournal` is opened (made fresh when there is none);
//! 3. intents it holds with no outcome are settled ([`settle_unsettled`]);
//! 4. the engine is built over it, which reads the idempotency index back.
//!
//! The engine is the bench's write path: `plan`, `invoke_safe` and
//! `session_query {idempotency_key}` run on it. A refused start keeps writes
//! refused, and `orient` says why.

use std::path::Path;
use std::time::{SystemTime, UNIX_EPOCH};

use mws_engine::file_journal::FileJournal;
use mws_engine::journal::{Journal as _, Outcome};
use mws_engine::receipt::Journal as ReceiptJournal;
use mws_engine::receipt::{
    Guarantee, Item, ItemOutcome, ObjectRef, Receipt, ReceiptInput, Situation,
};
use sawbones_telemetry::Level;
use serde_json::{json, Value};

use super::{SawEngine, WriteJournal};
use crate::journal::legacy::{self, Fence};

/// How many unsettled legacy handles `orient` names.
const NAMED: usize = 8;

/// What became of the legacy journal.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Legacy {
    /// There was none.
    None,
    /// It was settled and set aside; it held this many entries.
    SetAside(u64),
}

/// The engine journal, ready.
pub struct Ready {
    /// The engine over the file journal: the bench's write path.
    pub engine: SawEngine<WriteJournal>,
    /// What became of the legacy journal.
    pub legacy: Legacy,
    /// Entries the engine journal held at start.
    pub entries: u64,
    /// Intents with no outcome that were settled at this start.
    pub settled_at_restart: usize,
}

/// Why the engine journal was not started. Writes stay refused.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Refused {
    /// The closed word.
    pub why: &'static str,
    /// What it means and what the owner does.
    pub sentence: &'static str,
    /// The legacy handles of unsettled intents (`jr-N`), for the owner.
    pub unsettled: Vec<u64>,
}

/// The state of the engine journal on a daemon.
pub enum EngineJournal {
    /// Started and checked.
    Ready(Box<Ready>),
    /// Not started.
    Refused(Refused),
}

impl std::fmt::Debug for EngineJournal {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            EngineJournal::Ready(_) => f.write_str("EngineJournal::Ready"),
            EngineJournal::Refused(r) => write!(f, "EngineJournal::Refused({})", r.why),
        }
    }
}

fn refuse(why: &'static str, sentence: &'static str) -> EngineJournal {
    EngineJournal::Refused(Refused {
        why,
        sentence,
        unsettled: Vec::new(),
    })
}

impl EngineJournal {
    /// Whether the engine journal is open and checked.
    #[must_use]
    pub const fn is_ready(&self) -> bool {
        matches!(self, EngineJournal::Ready(_))
    }

    /// The line `orient` prints: the journal is ready (with what became of an
    /// old one and of intents a restart left open), or why it did not start.
    /// Host-written; no file content.
    #[must_use]
    pub fn orient_line(&self) -> Option<String> {
        match self {
            EngineJournal::Ready(r) => Some(format!(
                "engine journal: ready ({} entries; settled at restart: {}; old journal: {})",
                r.entries,
                r.settled_at_restart,
                match r.legacy {
                    Legacy::None => "none".to_owned(),
                    Legacy::SetAside(n) => format!("set aside, {n} entries"),
                }
            )),
            EngineJournal::Refused(r) => {
                let named: Vec<String> = r
                    .unsettled
                    .iter()
                    .take(NAMED)
                    .map(|s| format!("jr-{s}"))
                    .collect();
                let more = r.unsettled.len().saturating_sub(NAMED);
                let list = if named.is_empty() {
                    String::new()
                } else {
                    format!(
                        " [{}{}]",
                        named.join(", "),
                        if more > 0 {
                            format!(" (+{more} more)")
                        } else {
                            String::new()
                        }
                    )
                };
                Some(format!(
                    "engine journal: refused, {}{list}: {} | writes: read-only",
                    r.why, r.sentence
                ))
            }
        }
    }

    /// The `jr-N` handles `orient` names in [`EngineJournal::orient_line`].
    #[must_use]
    pub fn named_handles(&self) -> Vec<u64> {
        match self {
            EngineJournal::Ready(_) => Vec::new(),
            EngineJournal::Refused(r) => r.unsettled.iter().take(NAMED).copied().collect(),
        }
    }
}

fn now_ms() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map_or(0, |d| u64::try_from(d.as_millis()).unwrap_or(u64::MAX))
}

/// The receipt a restart gives an intent that has no outcome: `unknown`,
/// every step `unknown`, never `failed`, never retried, and the key stays
/// bound, so a retry with it gets this receipt and does no new effect.
fn restart_receipt(
    journal: &FileJournal,
    seq: u64,
    intent: &mws_engine::journal::Intent,
) -> Result<Value, String> {
    let items: Vec<Item> = intent
        .steps
        .iter()
        .enumerate()
        .map(|(index, step)| Item {
            index,
            step: step
                .get("kind")
                .and_then(Value::as_str)
                .unwrap_or("unknown")
                .to_owned(),
            id: None,
            version: None,
            outcome: ItemOutcome::Unknown,
            code: None,
            before: None,
        })
        .collect();
    let who = &intent.principal;
    let input = ReceiptInput {
        operation: "invoke_safe".to_owned(),
        situation: Situation::Unknown,
        object: ObjectRef {
            kind: "plan".to_owned(),
            id: intent.plan_id.clone().unwrap_or_else(|| "none".to_owned()),
            scope: format!("{}/{}", who.agent, who.session),
        },
        changed: Vec::new(),
        items,
        // Nothing was or can be undone from a restart: the weakest word.
        guarantee: Guarantee::OrderedStop,
        values: Vec::new(),
        journal: Some(ReceiptJournal {
            entry: format!("jr-{seq}"),
            sha256: journal.entry_hash_hex(seq).unwrap_or_default(),
        }),
        handles: std::collections::BTreeMap::new(),
        principal: who.clone(),
        ext: Some((
            "engine".to_owned(),
            json!({
                "at_ms": now_ms(),
                "plan_id": intent.plan_id,
                "refusal": {
                    "code": "outcome_unknown",
                    "message": "the daemon stopped before this call had an outcome; it settles as unknown, never as failed, and is not retried",
                    "fix": "look the idempotency key up before doing anything else",
                    "step": null,
                    "at": "restart",
                },
            }),
        )),
    };
    Receipt::new(input)
        .map(|r| r.to_json())
        .map_err(|e| e.to_string())
}

/// Settles every intent of `journal` that has no outcome as `unknown`
/// (restart settlement, gap row 13), over `Journal::unsettled` and
/// `append_outcome`. Returns how many it settled.
///
/// What the S.A.W. does with an intent it finds unsettled is to say it is
/// unknown: never failed, never retried, never forgotten. The journaled
/// effects of this host's kinds live in memory and died with the process, so
/// there is no instrument to read back; the key stays bound to this receipt.
///
/// # Errors
///
/// The first journal or receipt failure, in words. Nothing past it is
/// settled.
pub fn settle_unsettled(journal: &mut FileJournal) -> Result<usize, String> {
    let open = journal.unsettled().map_err(|e| format!("{e:?}"))?;
    let mut n = 0;
    for (seq, intent) in open {
        let receipt = restart_receipt(journal, seq, &intent)?;
        let before = vec![None; intent.steps.len()];
        journal
            .append_outcome(&Outcome {
                intent: Some(seq),
                receipt,
                before,
            })
            .map_err(|e| format!("{e:?}"))?;
        n += 1;
    }
    Ok(n)
}

/// Fences the legacy journal, opens the engine's, settles what a restart
/// left open and builds the engine over it. `epoch` names a set-aside legacy
/// journal; `first_after` is the plan-id start ([`crate::engine::first_after`]).
#[must_use]
pub fn start(state_dir: &Path, me: u32, epoch: i64, first_after: u64) -> EngineJournal {
    let legacy = match legacy::fence(state_dir, me, epoch) {
        Fence::Clear => Legacy::None,
        Fence::MovedAside { entries, .. } => Legacy::SetAside(entries),
        Fence::Refused { why, unsettled } => {
            return EngineJournal::Refused(Refused {
                why: why.word(),
                sentence: why.sentence(),
                unsettled,
            })
        }
    };
    let mut journal = match FileJournal::open(state_dir, me) {
        Ok(j) => j,
        Err(e) => {
            crate::sawdlog::log(
                Level::Error,
                "engine.journal.open_failed",
                &format!("the engine journal could not be opened ({e})"),
            );
            return refuse(
                "engine_journal_unavailable",
                "the engine journal could not be opened; the daemon's log says why",
            );
        }
    };
    let entries = journal.len();
    let settled_at_restart = match settle_unsettled(&mut journal) {
        Ok(n) => n,
        Err(e) => {
            crate::sawdlog::log(
                Level::Error,
                "engine.journal.settle_failed",
                &format!("the engine journal could not settle a restart ({e})"),
            );
            return refuse(
                "engine_journal_settlement_failed",
                "intents with no outcome could not be settled at start; the daemon's log says why",
            );
        }
    };
    match SawEngine::live(WriteJournal::File(Box::new(journal)), first_after) {
        Ok(engine) => EngineJournal::Ready(Box::new(Ready {
            engine,
            legacy,
            entries,
            settled_at_restart,
        })),
        Err(e) => {
            crate::sawdlog::log(
                Level::Error,
                "engine.journal.build_failed",
                &format!("the engine could not be built over its journal ({e})"),
            );
            refuse(
                "engine_journal_unreadable",
                "the engine could not read its journal back; the daemon's log says why",
            )
        }
    }
}
