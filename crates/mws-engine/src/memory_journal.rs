//! An in-memory [`Journal`] that runs in either mode (#538).
//!
//! It is a test double and a reference, not a store: nothing survives a
//! restart and nothing is hash-chained. [`MemoryJournal::ordered`] behaves
//! like the file journal (intent, then outcome; unsettled intents listed).
//! [`MemoryJournal::atomic`] is the reference for a host whose writes are
//! the journal (FlynnOS's ledger): [`Journal::commit_atomic`] checks the
//! fences and the versions and appends intent, effects and receipt as one
//! unit, or changes nothing.
//!
//! The atomic mode keeps what a real atomic store keeps, in memory:
//!
//! - a **current version per target** ([`MemoryJournal::set_version`] seeds
//!   one; every commit mints a new one for each target it writes), checked
//!   against [`Expect::versions`](crate::journal::Expect::versions);
//! - the **holds** ([`MemoryJournal::holds_mut`], a [`MemoryHolds`]), checked
//!   against [`Expect::fences`](crate::journal::Expect::fences) by the rule documented on [`Expect`](crate::journal::Expect).
//!
//! The targets a batch writes are those named in [`Expect::fences`](crate::journal::Expect::fences); each
//! gets a minted version in [`AtomicResult::versions`]. The effect records
//! themselves are opaque to this journal and kept as given.

use crate::hold::{HoldStore, MemoryHolds};
use crate::idempotency::{IdempotencyIndex, KeyStatus};
use crate::journal::{
    AtomicBatch, AtomicResult, Intent, Journal, JournalError, Mode, Outcome, Record, Seq,
};
use crate::version::Version;
use std::collections::{BTreeMap, BTreeSet};

/// The longest hold, in milliseconds, of the default [`MemoryHolds`].
const DEFAULT_MAX_TTL_MS: u64 = 3_600_000;
/// The most holds one principal may take in the default [`MemoryHolds`].
const DEFAULT_MAX_HOLDS: usize = 64;

/// An in-memory journal in one mode, picked by the constructor.
#[derive(Debug, Clone)]
pub struct MemoryJournal {
    mode: Mode,
    records: Vec<Record>,
    effects: Vec<(Seq, Vec<Vec<serde_json::Value>>)>,
    open: BTreeSet<Seq>,
    index: IdempotencyIndex,
    versions: BTreeMap<String, Version>,
    minted: BTreeMap<String, u64>,
    holds: MemoryHolds,
}

impl MemoryJournal {
    /// A journal in `mode`.
    #[must_use]
    pub fn new(mode: Mode) -> Self {
        Self {
            mode,
            records: Vec::new(),
            effects: Vec::new(),
            open: BTreeSet::new(),
            index: IdempotencyIndex::new(),
            versions: BTreeMap::new(),
            minted: BTreeMap::new(),
            holds: MemoryHolds::new(DEFAULT_MAX_TTL_MS, DEFAULT_MAX_HOLDS),
        }
    }

    /// A journal in [`Mode::Ordered`].
    #[must_use]
    pub fn ordered() -> Self {
        Self::new(Mode::Ordered)
    }

    /// A journal in [`Mode::Atomic`].
    #[must_use]
    pub fn atomic() -> Self {
        Self::new(Mode::Atomic)
    }

    /// Replaces the holds with `holds` (to choose its limits).
    #[must_use]
    pub fn with_holds(mut self, holds: MemoryHolds) -> Self {
        self.holds = holds;
        self
    }

    /// The holds the atomic commit checks fences against.
    #[must_use]
    pub fn holds(&self) -> &MemoryHolds {
        &self.holds
    }

    /// The holds, to acquire and release.
    pub fn holds_mut(&mut self) -> &mut MemoryHolds {
        &mut self.holds
    }

    /// Sets a target's current version, as if something outside the journal
    /// wrote it.
    pub fn set_version(&mut self, target: &str, version: Version) {
        self.versions.insert(target.to_owned(), version);
    }

    /// A target's current version.
    #[must_use]
    pub fn version(&self, target: &str) -> Option<&Version> {
        self.versions.get(target)
    }

    /// The idempotency index, kept current by every append.
    #[must_use]
    pub fn idempotency(&self) -> &IdempotencyIndex {
        &self.index
    }

    /// The effect records of the atomic batch at `seq`, step by step.
    #[must_use]
    pub fn effects_of(&self, seq: Seq) -> Option<&[Vec<serde_json::Value>]> {
        self.effects
            .iter()
            .find(|(s, _)| *s == seq)
            .map(|(_, e)| e.as_slice())
    }

    fn next_seq(&self) -> Seq {
        self.records.len() as u64 + 1
    }

    fn check_key(&self, intent: &Intent) -> Result<(), JournalError> {
        match self.index.lookup(
            &intent.principal,
            &intent.idempotency_key,
            &intent.request_digest,
        ) {
            KeyStatus::Free => Ok(()),
            _ => Err(JournalError::Invalid(
                "the idempotency key is not free".to_owned(),
            )),
        }
    }

    /// The fence rule documented on [`crate::journal::Expect`].
    fn check_fences(&self, batch: &AtomicBatch) -> Result<(), JournalError> {
        let e = &batch.expect;
        for f in &e.fences {
            if f.tightens {
                continue;
            }
            let fenced = |held_by: Option<String>| JournalError::Fenced {
                target: f.target.clone(),
                held_by,
            };
            match self.holds.on(&f.target, e.now_ms) {
                None => {
                    if f.presented.is_some() {
                        // The caller's lease lapsed.
                        return Err(fenced(None));
                    }
                }
                Some(h) => {
                    if h.holder.plan_scope() != e.principal.plan_scope() {
                        return Err(fenced(Some(h.holder.agent)));
                    }
                    if f.presented.is_some_and(|p| p != h.fence) {
                        return Err(fenced(Some(h.holder.agent)));
                    }
                }
            }
        }
        Ok(())
    }

    fn check_versions(&self, batch: &AtomicBatch) -> Result<(), JournalError> {
        for (target, want) in &batch.expect.versions {
            let current = self.versions.get(target);
            if current != Some(want) {
                return Err(JournalError::Conflict {
                    target: target.clone(),
                    current: current.cloned(),
                    changed_by: None,
                });
            }
        }
        Ok(())
    }
}

impl Journal for MemoryJournal {
    fn mode(&self) -> Mode {
        self.mode
    }

    fn append_intent(&mut self, intent: &Intent) -> Result<Seq, JournalError> {
        if self.mode != Mode::Ordered {
            return Err(JournalError::WrongMode);
        }
        self.check_key(intent)?;
        let seq = self.next_seq();
        let record = Record::Intent(seq, intent.clone());
        self.index.apply(&record);
        self.records.push(record);
        self.open.insert(seq);
        Ok(seq)
    }

    fn append_outcome(&mut self, outcome: &Outcome) -> Result<Seq, JournalError> {
        if self.mode != Mode::Ordered {
            return Err(JournalError::WrongMode);
        }
        match outcome.intent {
            Some(s) if self.open.contains(&s) => {}
            _ => {
                return Err(JournalError::Invalid(
                    "there is no unsettled intent at that sequence".to_owned(),
                ))
            }
        }
        let seq = self.next_seq();
        let record = Record::Outcome(seq, outcome.clone());
        self.index.apply(&record);
        self.records.push(record);
        if let Some(s) = outcome.intent {
            self.open.remove(&s);
        }
        Ok(seq)
    }

    fn commit_atomic(&mut self, batch: &AtomicBatch) -> Result<AtomicResult, JournalError> {
        if self.mode != Mode::Atomic {
            return Err(JournalError::WrongMode);
        }
        // Every check first; nothing below the checks can fail, so the
        // append is all or nothing.
        if batch.expect.principal != batch.intent.principal {
            return Err(JournalError::Invalid(
                "the fences were checked for a different principal than the intent's".into(),
            ));
        }
        self.check_key(&batch.intent)?;
        self.check_fences(batch)?;
        self.check_versions(batch)?;

        let seq = self.next_seq();
        let mut minted = Vec::new();
        for f in &batch.expect.fences {
            let n = self.minted.entry(f.target.clone()).or_insert(0);
            *n += 1;
            let v = Version(format!("mj:{n}"));
            self.versions.insert(f.target.clone(), v.clone());
            minted.push((f.target.clone(), v));
        }
        let record = Record::Atomic(
            seq,
            batch.intent.clone(),
            batch.outcome.clone(),
            minted.clone(),
        );
        self.index.apply(&record);
        self.records.push(record);
        self.effects.push((seq, batch.effects.clone()));
        Ok(AtomicResult {
            seq,
            versions: minted,
        })
    }

    fn unsettled(&self) -> Result<Vec<(Seq, Intent)>, JournalError> {
        Ok(self
            .open
            .iter()
            .filter_map(|s| match self.records.get(usize::try_from(s - 1).ok()?) {
                Some(Record::Intent(seq, i)) => Some((*seq, i.clone())),
                _ => None,
            })
            .collect())
    }

    fn records(&self, from: Seq, limit: usize) -> Result<Vec<Record>, JournalError> {
        let start = usize::try_from(from.max(1) - 1).unwrap_or(usize::MAX);
        Ok(self
            .records
            .iter()
            .skip(start)
            .take(limit)
            .cloned()
            .collect())
    }
}

#[cfg(test)]
mod tests;
