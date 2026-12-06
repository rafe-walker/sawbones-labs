//! The idempotency index (#538).
//!
//! A key is scoped to the **agent** ([`Principal::idempotency_scope`]), not
//! to (agent, session): a retry from an agent that restarted under a new
//! session label must still match its first attempt, or it could be applied
//! twice. The session stays on the journal record and the receipt; only the
//! dedupe scope is the agent.
//!
//! A key is bound to a request when its intent reaches the journal, and the
//! request's fingerprint is the intent's `request_digest`.
//! [`IdempotencyIndex::lookup`] answers one of four things ([`KeyStatus`]):
//! the key is free, the same request already settled (replay the stored
//! receipt, make no new effect), the same request is still in flight, or the
//! key was bound to a different request (refused).
//!
//! **A refusal before any effect releases the key** (see [`releases_key`]):
//! an outcome that is `not_applied` and changed nothing frees its key, so the
//! retry after a conflict may use the same key. Anything that had an effect
//! keeps its key for good, even when it was rolled back. An atomic batch is
//! never a refusal: it either landed or left no record.
//!
//! The index is never the source of truth. It is rebuilt from the journal
//! itself ([`IdempotencyIndex::rebuild`], paging [`Journal::records`]), so it
//! cannot disagree with it, and it works for an atomic journal, whose
//! records are [`Record::Atomic`].

use crate::journal::{Intent, Journal, JournalError, Outcome, Record, Seq};
use crate::principal::Principal;
use crate::version::Version;
use serde_json::Value;
use std::collections::{BTreeMap, HashMap};

/// How many records one page of [`IdempotencyIndex::rebuild`] asks for.
const PAGE: usize = 512;

/// The first receipt of a settled request, for a replay.
#[derive(Debug, Clone, PartialEq)]
pub struct Replay {
    /// Who made the first attempt (its session may differ from the retry's).
    pub principal: Principal,
    /// The intent's sequence number (the batch's, for an atomic commit).
    pub intent: Seq,
    /// The outcome's sequence number (the batch's, for an atomic commit).
    pub outcome: Seq,
    /// The receipt as first returned.
    pub receipt: Value,
    /// The versions the store minted in an atomic append, to add to the
    /// replayed receipt; empty for an ordered commit.
    pub versions: Vec<(String, Version)>,
}

/// What a key means for a new request.
#[derive(Debug, Clone, PartialEq)]
#[non_exhaustive]
pub enum KeyStatus {
    /// Never bound by this agent, or released by a refusal before any
    /// effect: the request may go ahead.
    Free,
    /// Bound to this same request, settled: return the first receipt with
    /// `replayed: true` and no new effect.
    Replay(Box<Replay>),
    /// Bound to this same request, not yet settled (`in_progress`, or
    /// `unknown` after a restart).
    InFlight {
        /// The intent's sequence number.
        intent: Seq,
    },
    /// Bound to a different request: refused as `idempotency_key_reused`,
    /// whatever the session.
    Reused {
        /// The intent's sequence number.
        intent: Seq,
    },
}

/// Why [`IdempotencyIndex::rebuild`] failed.
#[derive(Debug, Clone, PartialEq, Eq)]
#[non_exhaustive]
pub enum RebuildError {
    /// The journal could not be read.
    Journal(JournalError),
    /// A record does not fit what came before it (a key bound twice, an
    /// outcome with no open intent): the journal is damaged. The number is
    /// the record's sequence.
    Inconsistent(Seq),
}

#[derive(Debug, Clone)]
enum State {
    Open,
    Settled {
        outcome: Seq,
        receipt: Value,
        versions: Vec<(String, Version)>,
        released: bool,
    },
}

#[derive(Debug, Clone)]
struct Binding {
    digest: String,
    intent: Seq,
    principal: Principal,
    state: State,
}

type Id = (String, String);

/// Whether a settled receipt releases its key: `mws.outcome` is
/// `not_applied`, nothing changed (`mws.changed` is an empty list), and no
/// step or the receipt carries the code `rolled_back` (a rolled-back write
/// had an effect, so its key stays bound).
#[must_use]
pub fn releases_key(receipt: &Value) -> bool {
    let Some(mws) = receipt.get("mws") else {
        return false;
    };
    if mws.get("outcome").and_then(Value::as_str) != Some("not_applied") {
        return false;
    }
    if !mws
        .get("changed")
        .and_then(Value::as_array)
        .is_some_and(Vec::is_empty)
    {
        return false;
    }
    let rolled = |v: &Value| v.get("code").and_then(Value::as_str) == Some("rolled_back");
    if rolled(mws) {
        return false;
    }
    !mws.get("items")
        .and_then(Value::as_array)
        .is_some_and(|items| items.iter().any(rolled))
}

/// The keys a journal has bound, per agent.
#[derive(Debug, Clone, Default)]
pub struct IdempotencyIndex {
    keys: HashMap<Id, Binding>,
    open: BTreeMap<Seq, Id>,
}

impl IdempotencyIndex {
    /// An empty index.
    #[must_use]
    pub fn new() -> Self {
        Self::default()
    }

    /// Builds the index from every record of `journal`, a page at a time.
    ///
    /// # Errors
    ///
    /// [`RebuildError::Journal`] if a page cannot be read;
    /// [`RebuildError::Inconsistent`] if a record does not fit.
    pub fn rebuild(journal: &dyn Journal) -> Result<Self, RebuildError> {
        let mut index = Self::new();
        let mut from: Seq = 1;
        loop {
            let page = journal.records(from, PAGE).map_err(RebuildError::Journal)?;
            let Some(last) = page.last() else {
                return Ok(index);
            };
            from = record_seq(last).saturating_add(1);
            for r in &page {
                if !index.apply(r) {
                    return Err(RebuildError::Inconsistent(record_seq(r)));
                }
            }
        }
    }

    /// What the agent's key means for a request with `digest`. Keys are per
    /// agent: another agent's use of the same text is not seen, and the
    /// session is not part of the scope.
    #[must_use]
    pub fn lookup(&self, who: &Principal, key: &str, digest: &str) -> KeyStatus {
        self.status(who, key, Some(digest))
    }

    /// What the agent's key means when the request's digest is not known
    /// (a commit whose plan is no longer live, or a query by key alone): the
    /// same answer as [`IdempotencyIndex::lookup`] for a request that matches,
    /// so it is never [`KeyStatus::Reused`].
    #[must_use]
    pub fn lookup_bound(&self, who: &Principal, key: &str) -> KeyStatus {
        self.status(who, key, None)
    }

    fn status(&self, who: &Principal, key: &str, digest: Option<&str>) -> KeyStatus {
        let Some(b) = self.keys.get(&id(who, key)) else {
            return KeyStatus::Free;
        };
        match &b.state {
            State::Settled { released: true, .. } => KeyStatus::Free,
            _ if digest.is_some_and(|d| b.digest != d) => KeyStatus::Reused { intent: b.intent },
            State::Open => KeyStatus::InFlight { intent: b.intent },
            State::Settled {
                outcome,
                receipt,
                versions,
                ..
            } => KeyStatus::Replay(Box::new(Replay {
                principal: b.principal.clone(),
                intent: b.intent,
                outcome: *outcome,
                receipt: receipt.clone(),
                versions: versions.clone(),
            })),
        }
    }

    /// Brings the index up to date with a record that has landed in the
    /// journal. `false` if the record does not fit what came before (a key
    /// bound again before it was released, an outcome with no open intent):
    /// damage when reading a journal, and never the case for an append whose
    /// key was checked with [`IdempotencyIndex::lookup`] first.
    pub fn apply(&mut self, record: &Record) -> bool {
        match record {
            Record::Intent(seq, intent) => self.bind(*seq, intent, State::Open),
            Record::Outcome(seq, outcome) => self.settle(*seq, outcome),
            Record::Atomic(seq, intent, outcome, versions) => self.bind(
                *seq,
                intent,
                State::Settled {
                    outcome: *seq,
                    receipt: outcome.receipt.clone(),
                    versions: versions.clone(),
                    // An atomic batch has landed in full: never released.
                    released: false,
                },
            ),
        }
    }

    fn bind(&mut self, seq: Seq, intent: &Intent, state: State) -> bool {
        let key = id(&intent.principal, &intent.idempotency_key);
        let free = match self.keys.get(&key) {
            None => true,
            Some(Binding {
                state: State::Settled { released, .. },
                ..
            }) => *released,
            Some(_) => false,
        };
        if !free {
            return false;
        }
        if matches!(state, State::Open) {
            self.open.insert(seq, key.clone());
        }
        self.keys.insert(
            key,
            Binding {
                digest: intent.request_digest.clone(),
                intent: seq,
                principal: intent.principal.clone(),
                state,
            },
        );
        true
    }

    fn settle(&mut self, seq: Seq, outcome: &Outcome) -> bool {
        let Some(open_seq) = outcome.intent else {
            return false;
        };
        let Some(key) = self.open.remove(&open_seq) else {
            return false;
        };
        match self.keys.get_mut(&key) {
            Some(b) if b.intent == open_seq => {
                b.state = State::Settled {
                    outcome: seq,
                    released: releases_key(&outcome.receipt),
                    receipt: outcome.receipt.clone(),
                    versions: Vec::new(),
                };
                true
            }
            _ => false,
        }
    }

    /// How many keys are bound (released ones included).
    #[must_use]
    pub fn len(&self) -> usize {
        self.keys.len()
    }

    /// Whether no key was ever bound.
    #[must_use]
    pub fn is_empty(&self) -> bool {
        self.keys.is_empty()
    }
}

fn id(who: &Principal, key: &str) -> Id {
    (who.idempotency_scope().to_owned(), key.to_owned())
}

fn record_seq(r: &Record) -> Seq {
    match r {
        Record::Intent(s, _) | Record::Outcome(s, _) | Record::Atomic(s, ..) => *s,
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::journal::{AtomicBatch, AtomicResult, Expect, FenceExpect, Mode};
    use crate::memory_journal::MemoryJournal;
    use crate::principal::Assurance;
    use serde_json::json;

    fn who(agent: &str, session: &str) -> Principal {
        Principal {
            agent: agent.into(),
            session: session.into(),
            assurance: Assurance::SelfAsserted,
        }
    }

    fn intent(p: &Principal, key: &str, digest: &str) -> Intent {
        Intent {
            principal: p.clone(),
            idempotency_key: key.into(),
            request_digest: digest.into(),
            plan_id: Some("plan-1".into()),
            steps: vec![json!({"op": "set"})],
            at_ms: 1,
            meta: None,
        }
    }

    fn receipt(outcome: &str, changed: &[&str]) -> Value {
        json!({"mws": {"outcome": outcome, "changed": changed, "items": []}})
    }

    fn atomic(j: &mut MemoryJournal, p: &Principal, key: &str, digest: &str) -> AtomicResult {
        j.commit_atomic(&AtomicBatch {
            intent: intent(p, key, digest),
            effects: Vec::new(),
            outcome: Outcome {
                intent: None,
                receipt: receipt("applied", &["/x"]),
                before: Vec::new(),
            },
            expect: Expect {
                principal: p.clone(),
                now_ms: 0,
                versions: Vec::new(),
                fences: vec![FenceExpect {
                    target: "t1".into(),
                    presented: None,
                    tightens: false,
                }],
            },
        })
        .unwrap()
    }

    #[test]
    fn the_scope_is_the_agent_not_the_session() {
        let mut idx = IdempotencyIndex::new();
        let first = who("claude-main", "s1");
        let intent = intent(&first, "key-scope-001", "d1");
        assert!(idx.apply(&Record::Intent(1, intent)));
        // The agent restarts under a new session label and retries.
        let again = who("claude-main", "s2");
        assert_eq!(
            idx.lookup(&again, "key-scope-001", "d1"),
            KeyStatus::InFlight { intent: 1 }
        );
        let done = Outcome {
            intent: Some(1),
            receipt: receipt("applied", &["/x"]),
            before: Vec::new(),
        };
        assert!(idx.apply(&Record::Outcome(2, done)));
        let KeyStatus::Replay(r) = idx.lookup(&again, "key-scope-001", "d1") else {
            panic!("the retry must replay");
        };
        // The first attempt's session is kept.
        assert_eq!(r.principal.session, "s1");
        assert_eq!((r.intent, r.outcome), (1, 2));
        // A different request under the same key is refused, in any session.
        assert_eq!(
            idx.lookup(&again, "key-scope-001", "d2"),
            KeyStatus::Reused { intent: 1 }
        );
        assert_eq!(
            idx.lookup(&first, "key-scope-001", "d2"),
            KeyStatus::Reused { intent: 1 }
        );
        // Another agent has its own keys.
        assert_eq!(
            idx.lookup(&who("claude-build-1", "s1"), "key-scope-001", "d2"),
            KeyStatus::Free
        );
        assert_eq!(idx.len(), 1);
    }

    #[test]
    fn a_key_cannot_be_bound_twice_until_a_refusal_releases_it() {
        let p = who("a", "s");
        let mut idx = IdempotencyIndex::new();
        assert!(idx.apply(&Record::Intent(1, intent(&p, "key-rel-00001", "d1"))));
        assert!(!idx.apply(&Record::Intent(2, intent(&p, "key-rel-00001", "d1"))));
        let refused = Outcome {
            intent: Some(1),
            receipt: receipt("not_applied", &[]),
            before: Vec::new(),
        };
        assert!(idx.apply(&Record::Outcome(2, refused)));
        assert_eq!(idx.lookup(&p, "key-rel-00001", "d9"), KeyStatus::Free);
        assert!(idx.apply(&Record::Intent(3, intent(&p, "key-rel-00001", "d9"))));
        assert_eq!(
            idx.lookup(&p, "key-rel-00001", "d1"),
            KeyStatus::Reused { intent: 3 }
        );
        // An outcome with no open intent, or none named, does not fit.
        let stray = Outcome {
            intent: Some(77),
            receipt: Value::Null,
            before: Vec::new(),
        };
        assert!(!idx.apply(&Record::Outcome(4, stray.clone())));
        assert!(!idx.apply(&Record::Outcome(
            4,
            Outcome {
                intent: None,
                ..stray
            }
        )));
    }

    #[test]
    fn only_a_refusal_that_changed_nothing_releases_a_key() {
        assert!(releases_key(&receipt("not_applied", &[])));
        assert!(!releases_key(&receipt("applied", &[])));
        assert!(!releases_key(&receipt("not_applied", &["/x"])));
        assert!(!releases_key(&receipt("partial", &[])));
        assert!(!releases_key(&json!({})));
        assert!(!releases_key(&json!({"mws": {"outcome": "not_applied"}})));
        let rolled = json!({"mws": {"outcome": "not_applied", "changed": [],
            "items": [{"outcome": "not_applied", "code": "rolled_back"}]}});
        assert!(!releases_key(&rolled));
    }

    #[test]
    fn it_rebuilds_from_an_ordered_journal() {
        let p = who("a", "s1");
        let mut j = MemoryJournal::ordered();
        for n in 0..600 {
            let s = j
                .append_intent(&intent(&p, &format!("key-ord-{n:05}"), "d1"))
                .unwrap();
            j.append_outcome(&Outcome {
                intent: Some(s),
                receipt: receipt("applied", &["/x"]),
                before: Vec::new(),
            })
            .unwrap();
        }
        j.append_intent(&intent(&p, "key-ord-open1", "d1")).unwrap();
        let idx = IdempotencyIndex::rebuild(&j).unwrap();
        assert_eq!(idx.len(), 601);
        let q = who("a", "s2");
        assert!(matches!(
            idx.lookup(&q, "key-ord-00599", "d1"),
            KeyStatus::Replay(_)
        ));
        assert!(matches!(
            idx.lookup(&q, "key-ord-open1", "d1"),
            KeyStatus::InFlight { .. }
        ));
    }

    #[test]
    fn it_rebuilds_from_an_atomic_journal_with_the_minted_versions() {
        let p = who("a", "s1");
        let mut j = MemoryJournal::atomic();
        assert_eq!(j.mode(), Mode::Atomic);
        let r = atomic(&mut j, &p, "key-atom-0001", "d1");
        let idx = IdempotencyIndex::rebuild(&j).unwrap();
        let retry = who("a", "s2");
        let KeyStatus::Replay(rep) = idx.lookup(&retry, "key-atom-0001", "d1") else {
            panic!("an atomic batch replays");
        };
        assert_eq!(rep.versions, r.versions);
        assert_eq!(rep.intent, rep.outcome);
        assert_eq!(rep.principal.session, "s1");
        assert_eq!(
            idx.lookup(&retry, "key-atom-0001", "d2"),
            KeyStatus::Reused { intent: 1 }
        );
        // The journal's own live index agrees with the rebuilt one.
        assert_eq!(
            j.idempotency().lookup(&retry, "key-atom-0001", "d1"),
            idx.lookup(&retry, "key-atom-0001", "d1")
        );
    }

    struct Stub(Vec<Record>);

    impl Journal for Stub {
        fn mode(&self) -> Mode {
            Mode::Ordered
        }
        fn append_intent(&mut self, _: &Intent) -> Result<Seq, JournalError> {
            Err(JournalError::WrongMode)
        }
        fn append_outcome(&mut self, _: &Outcome) -> Result<Seq, JournalError> {
            Err(JournalError::WrongMode)
        }
        fn unsettled(&self) -> Result<Vec<(Seq, Intent)>, JournalError> {
            Ok(Vec::new())
        }
        fn records(&self, from: Seq, limit: usize) -> Result<Vec<Record>, JournalError> {
            Ok(self
                .0
                .iter()
                .filter(|r| record_seq(r) >= from)
                .take(limit)
                .cloned()
                .collect())
        }
    }

    #[test]
    fn a_journal_that_does_not_fit_fails_the_rebuild() {
        let p = who("a", "s");
        let twice = Stub(vec![
            Record::Intent(1, intent(&p, "key-bad-00001", "d1")),
            Record::Intent(2, intent(&p, "key-bad-00001", "d1")),
        ]);
        assert_eq!(
            IdempotencyIndex::rebuild(&twice).unwrap_err(),
            RebuildError::Inconsistent(2)
        );
        let stray = Stub(vec![Record::Outcome(
            1,
            Outcome {
                intent: Some(5),
                receipt: Value::Null,
                before: Vec::new(),
            },
        )]);
        assert_eq!(
            IdempotencyIndex::rebuild(&stray).unwrap_err(),
            RebuildError::Inconsistent(1)
        );
    }
}
